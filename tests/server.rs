//! Runs the binary on the fixtures, in both modes when PHP is thread safe, and checks what clients
//! get.

use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use reqwest::blocking::Client;

struct Server {
    child: Child,
    port: u16,
    log: Arc<Mutex<String>>,
}

impl Server {
    fn start(mode: &str, args: &[&str]) -> Self {
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/root");

        let mut child = Command::new(env!("CARGO_BIN_EXE_hyperphp"))
            .arg(&root)
            .args(["--listen", &format!("127.0.0.1:{port}"), "--mode", mode])
            // Without the php.ini of the host, unless the test gives one.
            .args(if args.contains(&"-c") { &[][..] } else { &["-n"][..] })
            .args(args)
            .stderr(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();

        let log = Arc::new(Mutex::new(String::new()));
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();

        for stream in [
            Box::new(child.stderr.take().unwrap()) as Box<dyn Read + Send>,
            Box::new(child.stdout.take().unwrap()),
        ] {
            let log = log.clone();
            let ready = ready_tx.clone();
            std::thread::spawn(move || {
                for line in BufReader::new(stream).lines().map_while(Result::ok) {
                    if line.contains("listening on") {
                        let _ = ready.send(());
                    }
                    log.lock().unwrap().push_str(&line);
                    log.lock().unwrap().push('\n');
                }
            });
        }

        ready_rx
            .recv_timeout(Duration::from_secs(10))
            .unwrap_or_else(|_| panic!("server did not start:\n{}", log.lock().unwrap()));

        // The listening socket is bound before the log line, the workers may still be starting.
        let deadline = Instant::now() + Duration::from_secs(5);
        while TcpStream::connect(("127.0.0.1", port)).is_err() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }

        Self { child, port, log }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    fn get(&self, path: &str) -> reqwest::blocking::Response {
        client().get(self.url(path)).send().unwrap()
    }

    fn json(&self, path: &str) -> serde_json::Value {
        self.get(path).json().unwrap()
    }

    fn signal(&self, signal: &str) {
        let status = Command::new("kill")
            .args([&format!("-{signal}"), &self.child.id().to_string()])
            .status()
            .unwrap();
        assert!(status.success());
    }

    fn log(&self) -> String {
        self.log.lock().unwrap().clone()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = Command::new("kill")
            .args(["-TERM", &self.child.id().to_string()])
            .stderr(Stdio::null())
            .status();
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
    }
}

fn client() -> Client {
    Client::builder().timeout(Duration::from_secs(30)).build().unwrap()
}

fn is_zts() -> bool {
    let server = Server::start("process", &["--workers", "1"]);
    server.json("/info.php")["zts"].as_bool().unwrap()
}

/// The modes the PHP the binary was built with can run.
fn modes() -> Vec<&'static str> {
    if is_zts() {
        vec!["threads", "process"]
    } else {
        vec!["process"]
    }
}

#[test]
fn server_variables() {
    for mode in modes() {
        let server = Server::start(mode, &["--workers", "2"]);
        let info: serde_json::Value = client()
            .get(server.url("/info.php/a/b?x=1&y[]=2"))
            .header("X-Custom", "hey")
            .header("Proxy", "http://evil")
            .header("Cookie", "c1=v1; c2=v2")
            .basic_auth("user", Some("secret"))
            .send()
            .unwrap()
            .json()
            .unwrap();

        assert_eq!(info["sapi"], "hyperphp", "{mode}");
        assert_eq!(info["method"], "GET");
        assert_eq!(info["uri"], "/info.php/a/b?x=1&y[]=2");
        assert_eq!(info["query"], "x=1&y[]=2");
        assert_eq!(info["script_name"], "/info.php");
        assert_eq!(info["php_self"], "/info.php/a/b");
        assert_eq!(info["path_info"], "/a/b");
        assert!(
            info["script_filename"]
                .as_str()
                .unwrap()
                .ends_with("/tests/fixtures/root/info.php")
        );
        assert_eq!(info["remote_addr"], "127.0.0.1");
        assert_eq!(info["server_port"], server.port.to_string());
        assert_eq!(info["server_name"], "127.0.0.1");
        assert_eq!(info["protocol"], "HTTP/1.1");
        assert_eq!(info["http_x_custom"], "hey");
        assert_eq!(info["http_proxy"], serde_json::Value::Null, "httpoxy");
        assert_eq!(info["get"], serde_json::json!({"x": "1", "y": ["2"]}));
        assert_eq!(info["cookie"], serde_json::json!({"c1": "v1", "c2": "v2"}));
        assert_eq!(info["auth_user"], "user");
        assert_eq!(info["auth_pw"], "secret");
    }
}

#[test]
fn routing() {
    let server = Server::start("process", &["--workers", "1"]);

    assert_eq!(server.json("/")["script"], "/index.php");
    assert_eq!(server.json("/some/route")["script"], "/index.php");
    assert_eq!(server.json("/some/route")["uri"], "/some/route");
    assert_eq!(server.get("/sub/").text().unwrap(), "sub index");

    let response = server.get("/static.txt");
    assert_eq!(response.headers()["content-type"], "text/plain");
    assert!(response.headers().contains_key("last-modified"));
    assert_eq!(response.text().unwrap(), "hello static\n");

    let mut stream = TcpStream::connect(("127.0.0.1", server.port)).unwrap();
    stream
        .write_all(b"GET /../../etc/passwd HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 403"), "{response}");

    let server = Server::start("process", &["--workers", "1", "--fallback", ""]);
    assert_eq!(server.get("/some/route").status(), 404);
}

#[test]
fn status_headers_and_cookies() {
    for mode in modes() {
        let server = Server::start(mode, &["--workers", "1"]);
        let response = server.get("/status.php?code=418");

        assert_eq!(response.status(), 418, "{mode}");
        let multi = response.headers().get_all("x-multi").iter().collect::<Vec<_>>();
        assert_eq!(multi, ["a", "b"]);
        let cookies = response.headers().get_all("set-cookie").iter().collect::<Vec<_>>();
        assert_eq!(cookies, ["first=1", "second=2"]);
        assert_eq!(response.headers()["content-length"], "6");
        assert_eq!(response.text().unwrap(), "status");

        let response = client().head(server.url("/status.php")).send().unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.text().unwrap(), "");
    }
}

#[test]
fn request_bodies() {
    for mode in modes() {
        // Small enough that the large bodies are streamed to PHP.
        let server = Server::start(mode, &["--workers", "2", "--body-buffer-size", "1000"]);

        let form: serde_json::Value = client()
            .post(server.url("/info.php"))
            .form(&[("p", "1"), ("q", "two")])
            .send()
            .unwrap()
            .json()
            .unwrap();
        assert_eq!(form["post"], serde_json::json!({"p": "1", "q": "two"}), "{mode}");
        assert_eq!(form["content_type"], "application/x-www-form-urlencoded");

        for len in [0, 10, 999, 1000, 1001, 8191, 8192, 8193, 3_000_000] {
            let body = (0..len).map(|i| (i % 251) as u8).collect::<Vec<_>>();
            let upload: serde_json::Value = client()
                .post(server.url("/upload.php"))
                .header("content-type", "application/octet-stream")
                .body(body.clone())
                .send()
                .unwrap()
                .json()
                .unwrap();

            assert_eq!(upload["length"], len, "{mode}, {len} bytes");
            assert_eq!(
                upload["md5"],
                format!("{:x}", md5::compute(&body)),
                "{mode}, {len} bytes"
            );
        }

        // A form larger than the buffer: PHP parses it while it streams in.
        let value = "v".repeat(100_000);
        let form: serde_json::Value = client()
            .post(server.url("/info.php"))
            .form(&[("big", value.as_str()), ("after", "yes")])
            .send()
            .unwrap()
            .json()
            .unwrap();
        assert_eq!(form["post"]["big"].as_str().map(str::len), Some(100_000), "{mode}");
        assert_eq!(form["post"]["after"], "yes");
    }
}

#[test]
fn responses() {
    for mode in modes() {
        let server = Server::start(mode, &["--workers", "1"]);

        for size in [0, 1, 65_535, 65_536, 65_537, 5_000_000] {
            let response = server.get(&format!("/large.php?size={size}"));
            let chunked = !response.headers().contains_key("content-length");
            let body = response.bytes().unwrap();
            assert_eq!(body.len(), size, "{mode}");
            assert!(body.iter().all(|&b| b == b'a'));
            // Up to the stream threshold, the response goes out whole.
            assert_eq!(chunked, size >= 65_536, "{mode}, {size} bytes");
        }

        // `flush()` starts the response before the script ends.
        let start = Instant::now();
        let mut stream = TcpStream::connect(("127.0.0.1", server.port)).unwrap();
        stream
            .write_all(b"GET /stream.php?sleep=1000000 HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        while line != "first\n" {
            line.clear();
            reader.read_line(&mut line).unwrap();
        }
        assert!(
            start.elapsed() < Duration::from_millis(800),
            "{mode}: {:?}",
            start.elapsed()
        );
        let mut rest = String::new();
        reader.read_to_string(&mut rest).unwrap();
        assert!(rest.contains("second"));
        assert!(start.elapsed() >= Duration::from_secs(1));

        assert_eq!(server.get("/nothing.php").headers()["content-length"], "0");
    }
}

#[test]
fn each_request_starts_from_a_clean_engine() {
    for mode in modes() {
        let server = Server::start(mode, &["--workers", "1"]);

        for _ in 0..3 {
            assert_eq!(server.get("/redeclare.php").text().unwrap(), "ok:1", "{mode}");
        }
    }
}

#[test]
fn errors_do_not_break_the_worker() {
    for mode in modes() {
        let server = Server::start(mode, &["--workers", "1"]);

        let fatal = server.get("/fatal.php").text().unwrap();
        assert!(fatal.starts_with("before"), "{mode}");
        assert!(fatal.contains("Call to undefined function undefined_function()"));
        // The fatal error left the request half way: the next request must not see its state.
        assert_eq!(server.get("/redeclare.php").text().unwrap(), "ok:1");

        let exit = server.get("/exit.php");
        assert_eq!(exit.headers()["x-exit"], "yes");
        assert_eq!(exit.text().unwrap(), "bye");

        assert!(
            server
                .get("/exception.php")
                .text()
                .unwrap()
                .contains("Uncaught RuntimeException: boom")
        );

        // The same worker serves on.
        assert_eq!(server.json("/info.php")["method"], "GET");
    }
}

#[test]
fn max_execution_time() {
    for mode in modes() {
        let server = Server::start(mode, &["--workers", "1", "--io-threads", "2"]);
        let start = Instant::now();
        let body = server.get("/timeout.php").text().unwrap();

        assert!(
            body.contains("Maximum execution time of 1 second exceeded"),
            "{mode}: {body}"
        );
        assert!(start.elapsed() < Duration::from_secs(5));
        assert_eq!(server.json("/info.php")["method"], "GET", "{mode}");
    }
}

#[test]
fn http2_prior_knowledge() {
    for mode in modes() {
        let server = Server::start(mode, &["--workers", "1"]);
        let client = Client::builder().http2_prior_knowledge().build().unwrap();
        let info: serde_json::Value = client.get(server.url("/info.php")).send().unwrap().json().unwrap();

        assert_eq!(info["protocol"], "HTTP/2.0", "{mode}");
        assert_eq!(info["server_name"], "127.0.0.1");
    }
}

fn parallel_sleeps(server: &Server, count: usize, micros: u64) -> Vec<(Duration, u32)> {
    let threads = (0..count)
        .map(|_| {
            let url = server.url(&format!("/sleep.php?us={micros}"));
            std::thread::spawn(move || {
                let start = Instant::now();
                let pid = client().get(url).send().unwrap().text().unwrap().parse().unwrap();
                (start.elapsed(), pid)
            })
        })
        .collect::<Vec<_>>();

    threads.into_iter().map(|t| t.join().unwrap()).collect()
}

#[test]
fn requests_run_in_parallel() {
    for mode in modes() {
        let server = Server::start(mode, &["--workers", "4"]);
        let start = Instant::now();
        let results = parallel_sleeps(&server, 4, 500_000);

        assert!(
            start.elapsed() < Duration::from_millis(900),
            "{mode}: {:?}",
            start.elapsed()
        );
        if mode == "process" {
            let mut pids = results.iter().map(|(_, pid)| *pid).collect::<Vec<_>>();
            pids.sort_unstable();
            pids.dedup();
            assert_eq!(pids.len(), 4, "a worker process runs one request at a time");
        }
    }
}

#[test]
fn process_workers_are_recycled_without_losing_requests() {
    let server = Server::start("process", &["--workers", "2", "--max-requests", "3"]);
    let mut pids = Vec::new();

    for _ in 0..30 {
        let response = server.get("/sleep.php?us=1000");
        assert_eq!(response.status(), 200, "{}", server.log());
        pids.push(response.text().unwrap().parse::<u32>().unwrap());
    }

    let mut counts = std::collections::HashMap::new();
    for pid in &pids {
        *counts.entry(pid).or_insert(0) += 1;
    }
    assert!(counts.values().all(|&count| count <= 3), "{counts:?}");
    assert!(counts.len() >= 10);
}

#[test]
fn process_workers_are_replaced() {
    let server = Server::start("process", &["--workers", "1"]);
    let pid: u32 = server.get("/sleep.php?us=1").text().unwrap().parse().unwrap();

    Command::new("kill").args(["-KILL", &pid.to_string()]).status().unwrap();
    std::thread::sleep(Duration::from_millis(1500));

    let response = server.get("/sleep.php?us=1");
    assert_eq!(response.status(), 200);
    assert_ne!(response.text().unwrap().parse::<u32>().unwrap(), pid);
    assert!(server.log().contains("exited with signal SIGKILL"));

    // `SIGHUP` replaces every worker.
    let before: u32 = server.get("/sleep.php?us=1").text().unwrap().parse().unwrap();
    server.signal("HUP");
    std::thread::sleep(Duration::from_millis(500));
    let after: u32 = server.get("/sleep.php?us=1").text().unwrap().parse().unwrap();
    assert_ne!(before, after);
}

#[test]
fn graceful_stop_finishes_the_requests_in_flight() {
    for mode in modes() {
        let mut server = Server::start(mode, &["--workers", "2"]);
        let url = server.url("/sleep.php?us=700000");
        let request = std::thread::spawn(move || client().get(url).send().map(|r| r.status()));

        std::thread::sleep(Duration::from_millis(200));
        server.signal("TERM");

        assert_eq!(request.join().unwrap().unwrap(), 200, "{mode}");
        let status = server.child.wait().unwrap();
        assert!(status.success(), "{mode}: {status}\n{}", server.log());
    }
}

#[test]
fn php_ini() {
    let ini = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/php.ini");
    let server = Server::start(
        "process",
        &["--workers", "1", "-c", ini.to_str().unwrap(), "-d", "memory_limit=96M"],
    );
    let ini: serde_json::Value = server.json("/ini.php");

    assert!(ini["loaded"].as_str().unwrap().ends_with("tests/fixtures/php.ini"));
    assert_eq!(ini["precision"], "7", "set by the php.ini");
    assert_eq!(ini["memory_limit"], "96M", "`-d` wins over the php.ini");

    let server = Server::start("process", &["--workers", "1"]);
    let ini: serde_json::Value = server.json("/ini.php");

    assert_eq!(ini["loaded"], false, "`-n` loads no php.ini");
    assert_eq!(ini["precision"], "14");
}
