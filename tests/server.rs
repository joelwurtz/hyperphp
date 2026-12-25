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
        Self::start_in(
            &PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/root"),
            mode,
            args,
        )
    }

    fn start_in(root: &std::path::Path, mode: &str, args: &[&str]) -> Self {
        Self::start_with_env(root, mode, args, &[])
    }

    fn start_with_env(root: &std::path::Path, mode: &str, args: &[&str], env: &[(&str, &str)]) -> Self {
        // A free port may be taken by another test before the server binds it: start again on
        // another one.
        for _ in 0..5 {
            if let Some(server) = Self::try_start(root, mode, args, env) {
                return server;
            }
        }
        panic!("server did not start: its ports were taken");
    }

    /// `None` when the server could not bind a port another test took meanwhile.
    fn try_start(root: &std::path::Path, mode: &str, args: &[&str], env: &[(&str, &str)]) -> Option<Self> {
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();

        let mut child = Command::new(env!("CARGO_BIN_EXE_hyperphp"))
            .envs(env.iter().copied())
            // No document root when it is empty: the configuration gives them.
            .args((!root.as_os_str().is_empty()).then_some(root))
            .args(["--listen", &format!("127.0.0.1:{port}"), "--mode", mode])
            // Without the php.ini of the host, unless the test gives one.
            .args(if args.contains(&"-c") || args.contains(&"--config") {
                &[][..]
            } else {
                &["-n"][..]
            })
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

        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match ready_rx.recv_timeout(Duration::from_millis(50)) {
                Ok(()) => break,
                Err(_) if Instant::now() > deadline => panic!("server did not start:\n{}", log.lock().unwrap()),
                Err(_) => {}
            }
            if let Ok(Some(_)) = child.try_wait() {
                // The rest of its output.
                std::thread::sleep(Duration::from_millis(50));
                let log = log.lock().unwrap();
                if log.contains("Address already in use") {
                    return None;
                }
                panic!("server did not start:\n{log}");
            }
        }

        // The listening socket is bound before the log line, the workers may still be starting.
        let deadline = Instant::now() + Duration::from_secs(5);
        while TcpStream::connect(("127.0.0.1", port)).is_err() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }

        Some(Self { child, port, log })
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
    let mut modes = process_modes();
    if is_zts() {
        modes.insert(0, "threads");
    }
    modes
}

/// The modes with worker processes.
fn process_modes() -> Vec<&'static str> {
    vec!["process"]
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

/// The status line of an HTTP/1.1 response to a GET of `path`.
#[test]
fn trusted_proxies_give_the_client() {
    let config = temp_file("trusted.yaml");
    std::fs::write(
        &config,
        "trusted_proxies:\n  ips: [127.0.0.1]\n  x_forwarded_host: true\n",
    )
    .unwrap();

    for mode in modes() {
        let server = Server::start(mode, &["--workers", "1", "-n", "--config", config.to_str().unwrap()]);
        let info: serde_json::Value = client()
            .get(server.url("/info.php"))
            .header("X-Forwarded-For", "203.0.113.7, 127.0.0.1")
            .header("X-Forwarded-Proto", "https")
            .header("X-Forwarded-Host", "example.com")
            .send()
            .unwrap()
            .json()
            .unwrap();

        assert_eq!(info["remote_addr"], "203.0.113.7", "{mode}");
        assert_eq!(info["remote_port"], serde_json::Value::Null, "{mode}: unknown");
        assert_eq!(info["https"], "on", "{mode}");
        assert_eq!(info["scheme"], "https", "{mode}");
        assert_eq!(info["server_port"], "443", "{mode}");
        assert_eq!(info["server_name"], "example.com", "{mode}");
        assert_eq!(info["http_host"], "example.com", "{mode}");

        // Another proxy is not trusted.
        let server = Server::start(mode, &["--workers", "1", "--trusted-proxy", "192.0.2.1"]);
        let info: serde_json::Value = client()
            .get(server.url("/info.php"))
            .header("X-Forwarded-For", "203.0.113.7")
            .header("X-Forwarded-Proto", "https")
            .send()
            .unwrap()
            .json()
            .unwrap();

        assert_eq!(info["remote_addr"], "127.0.0.1", "{mode}");
        assert!(info["remote_port"].is_string(), "{mode}");
        assert_eq!(info["https"], serde_json::Value::Null, "{mode}");
    }

    let _ = std::fs::remove_file(config);
}

/// The lines of `path` once it has `count`.
fn wait_lines(path: &std::path::Path, count: usize) -> Vec<String> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let lines = std::fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        if lines.len() >= count || Instant::now() > deadline {
            return lines;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn access_log() {
    for mode in modes() {
        let log = temp_file("access.log");
        let server = Server::start(
            mode,
            &[
                "--workers",
                "1",
                "--fallback",
                "",
                "--access-log",
                log.to_str().unwrap(),
            ],
        );

        let response = client()
            .get(server.url("/info.php?a=1"))
            .header("User-Agent", "test \"agent\"")
            .header("Referer", "http://example.com/")
            .send()
            .unwrap();
        let size = response.bytes().unwrap().len();
        server.get("/static.txt");
        server.get("/missing.txt");

        let lines = wait_lines(&log, 3);
        assert_eq!(lines.len(), 3, "{mode}: {lines:?}");
        let expected = format!(
            r#"127.0.0.1 - - [.. "GET /info.php?a=1 HTTP/1.1" 200 {size} "http://example.com/" "test \x22agent\x22" "#
        );
        let (start, end) = expected.split_once("..").unwrap();
        assert!(lines[0].starts_with(start), "{mode}: {}", lines[0]);
        assert!(lines[0].contains(end), "{mode}: {}", lines[0]);
        assert!(
            lines[1].contains(r#""GET /static.txt HTTP/1.1" 200 "#),
            "{mode}: {}",
            lines[1]
        );
        assert!(
            lines[2].contains(r#""GET /missing.txt HTTP/1.1" 404 "#),
            "{mode}: {}",
            lines[2]
        );
        drop(server);

        // JSON, and a client that goes away before its response.
        let config = temp_file("access.yaml");
        std::fs::write(
            &config,
            format!(
                "access_log:\n  output: file\n  format: json\n  path: {}\n",
                log.display()
            ),
        )
        .unwrap();
        let _ = std::fs::remove_file(&log);
        let server = Server::start(mode, &["--workers", "1", "-n", "--config", config.to_str().unwrap()]);
        let quick = Client::builder().timeout(Duration::from_millis(200)).build().unwrap();
        assert!(quick.get(server.url("/sleep.php?us=1000000")).send().is_err());

        let lines = wait_lines(&log, 1);
        let entry: serde_json::Value = serde_json::from_str(&lines[0]).unwrap();
        assert_eq!(entry["status"], 499, "{mode}: {entry}");
        assert_eq!(entry["path"], "/sleep.php", "{mode}");
        assert_eq!(entry["query"], "us=1000000", "{mode}");
        assert_eq!(entry["client"], "127.0.0.1", "{mode}");

        let _ = std::fs::remove_file(log);
        let _ = std::fs::remove_file(config);
    }
}

fn status_line(server: &Server, path: &str) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", server.port)).unwrap();
    write!(stream, "GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    response.lines().next().unwrap_or_default().to_string()
}

#[test]
fn reason_phrase_set_by_php() {
    for mode in modes() {
        let server = Server::start(mode, &["--workers", "1"]);
        assert_eq!(
            status_line(&server, "/reason.php"),
            "HTTP/1.1 399 Choose Your Own Adventure"
        );
        assert_eq!(
            status_line(&server, "/reason.php?code=299&redirect"),
            "HTTP/1.1 302 Found"
        );
        assert_eq!(
            status_line(&server, "/status.php?code=418"),
            "HTTP/1.1 418 I'm a teapot"
        );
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

        // The status of a request does not stay for the next one on the same worker.
        assert_eq!(server.get("/nothing.php").status(), 200, "{mode}");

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

fn gunzip(bytes: &[u8]) -> String {
    let mut out = String::new();
    flate2::read::GzDecoder::new(bytes).read_to_string(&mut out).unwrap();
    out
}

#[test]
fn compression() {
    let root = std::env::temp_dir().join(format!("hyperphp-compress-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/root");
    for script in ["large.php", "stream.php"] {
        std::fs::copy(fixtures.join(script), root.join(script)).unwrap();
    }
    let text = "hello ".repeat(100);
    std::fs::write(root.join("page.txt"), &text).unwrap();
    std::fs::write(root.join("image.png"), &text).unwrap();
    std::fs::write(root.join("pre.txt"), &text).unwrap();
    let mut precompressed = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    precompressed.write_all(b"precompressed").unwrap();
    std::fs::write(root.join("pre.txt.gz"), precompressed.finish().unwrap()).unwrap();

    for mode in modes() {
        let server = Server::start_in(&root, mode, &["--workers", "1", "--compress"]);
        let get = |path: &str, encoding: &str| {
            client()
                .get(server.url(path))
                .header("Accept-Encoding", encoding)
                .send()
                .unwrap()
        };

        for size in [1_000, 100_000] {
            let response = get(&format!("/large.php?size={size}"), "gzip, deflate");
            assert_eq!(response.headers()["content-encoding"], "gzip", "{mode}");
            assert_eq!(response.headers()["vary"], "accept-encoding", "{mode}");
            assert!(!response.headers().contains_key("content-length"), "{mode}");
            assert_eq!(gunzip(&response.bytes().unwrap()), "a".repeat(size), "{mode}");
        }
        let response = get("/large.php?size=1000", "gzip, br");
        assert_eq!(response.headers()["content-encoding"], "br", "{mode}: brotli first");
        let response = get("/large.php?size=1000", "identity");
        assert!(!response.headers().contains_key("content-encoding"), "{mode}");
        assert_eq!(response.headers()["content-length"], "1000", "{mode}");
        let response = get("/large.php?size=10", "gzip");
        assert!(
            !response.headers().contains_key("content-encoding"),
            "{mode}: too small"
        );

        // Static files: compressed when their type is worth it, or their precompressed file.
        let response = get("/page.txt", "gzip");
        assert_eq!(response.headers()["content-encoding"], "gzip", "{mode}");
        assert_eq!(gunzip(&response.bytes().unwrap()), text, "{mode}");
        let response = get("/image.png", "gzip");
        assert!(!response.headers().contains_key("content-encoding"), "{mode}");
        let response = get("/pre.txt", "gzip");
        assert_eq!(response.headers()["content-encoding"], "gzip", "{mode}");
        assert_eq!(gunzip(&response.bytes().unwrap()), "precompressed", "{mode}");
        assert_eq!(get("/pre.txt", "").text().unwrap(), text, "{mode}");

        // What PHP flushes reaches the client before the script ends, compressed.
        let start = Instant::now();
        let response = get("/stream.php?sleep=1000000", "gzip");
        assert_eq!(response.headers()["content-encoding"], "gzip", "{mode}");
        let mut reader = BufReader::new(flate2::read::GzDecoder::new(response));
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert_eq!(line, "first\n", "{mode}");
        assert!(
            start.elapsed() < Duration::from_millis(800),
            "{mode}: {:?}",
            start.elapsed()
        );
        let mut rest = String::new();
        reader.read_to_string(&mut rest).unwrap();
        assert_eq!(rest, "second\n", "{mode}");
    }

    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn sendfile() {
    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures");
    let outside = fixtures.join("php.ini");
    let expected = std::fs::read_to_string(fixtures.join("root/static.txt")).unwrap();

    for mode in modes() {
        let server = Server::start(mode, &["--workers", "1", "--sendfile"]);

        let response = server.get("/sendfile.php?path=static.txt");
        assert_eq!(response.status(), 200, "{mode}");
        assert_eq!(response.headers()["content-type"], "application/octet-stream", "{mode}");
        assert_eq!(
            response.headers()["content-disposition"],
            r#"attachment; filename="file.txt""#,
            "{mode}"
        );
        assert_eq!(response.headers().get_all("set-cookie").iter().count(), 2, "{mode}");
        assert!(!response.headers().contains_key("x-sendfile"), "{mode}");
        assert!(response.headers().contains_key("last-modified"), "{mode}");
        assert_eq!(response.text().unwrap(), expected, "{mode}");

        let absolute = fixtures.join("root/static.txt").canonicalize().unwrap();
        let range = client()
            .get(server.url(&format!("/sendfile.php?path={}", absolute.display())))
            .header("Range", "bytes=0-3")
            .send()
            .unwrap();
        assert_eq!(range.status(), 206, "{mode}");
        assert_eq!(range.text().unwrap(), &expected[..4], "{mode}");

        let response = server.get(&format!("/sendfile.php?path={}", outside.display()));
        assert_eq!(response.status(), 403, "{mode}: outside of the roots");
        assert_eq!(server.get("/sendfile.php?path=missing.txt").status(), 404, "{mode}");
        drop(server);

        // Another root.
        let root = fixtures.to_str().unwrap();
        let server = Server::start(mode, &["--workers", "1", "--sendfile-root", root]);
        let response = server.get(&format!("/sendfile.php?path={}", outside.display()));
        assert_eq!(response.status(), 200, "{mode}");
        assert_eq!(response.text().unwrap(), std::fs::read_to_string(&outside).unwrap());
        drop(server);

        // Without it, PHP answers.
        let server = Server::start(mode, &["--workers", "1"]);
        assert_eq!(
            server.get("/sendfile.php?path=static.txt").text().unwrap(),
            "php",
            "{mode}"
        );
    }
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

#[test]
fn https() {
    let dir = std::env::temp_dir().join(format!("hyperphp-tls-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let key = rcgen::KeyPair::generate().unwrap();
    let certificate = rcgen::CertificateParams::new(vec!["hyperphp.test".to_owned()])
        .unwrap()
        .self_signed(&key)
        .unwrap();
    std::fs::write(dir.join("cert.pem"), certificate.pem()).unwrap();
    std::fs::write(dir.join("key.pem"), key.serialize_pem()).unwrap();
    let trusted = reqwest::Certificate::from_pem(certificate.pem().as_bytes()).unwrap();

    for mode in modes() {
        let port = free_port();
        let listen = format!("tls://127.0.0.1:{port}");
        let server = Server::start(
            mode,
            &[
                "--workers",
                "1",
                "--listen",
                &listen,
                "--tls-cert",
                dir.join("cert.pem").to_str().unwrap(),
                "--tls-key",
                dir.join("key.pem").to_str().unwrap(),
            ],
        );
        let address = format!("127.0.0.1:{port}").parse().unwrap();
        let client = |http2: bool| {
            let builder = Client::builder()
                .tls_certs_only([trusted.clone()])
                .resolve("hyperphp.test", address);
            match http2 {
                true => builder.http2_prior_knowledge(),
                false => builder.http1_only(),
            }
            .build()
            .unwrap()
        };
        let url = format!("https://hyperphp.test:{port}/info.php");

        for http2 in [false, true] {
            let response = client(http2).get(&url).send().unwrap();
            let version = response.version();
            let info: serde_json::Value = response.json().unwrap();
            assert_eq!(info["https"], "on", "{mode}");
            assert_eq!(info["scheme"], "https", "{mode}");
            assert_eq!(info["server_port"], port.to_string(), "{mode}");
            let protocol = if http2 { "HTTP/2.0" } else { "HTTP/1.1" };
            assert_eq!(info["protocol"], protocol, "{mode}");
            assert_eq!(version == reqwest::Version::HTTP_2, http2, "{mode}");
        }
        // The plain listener still answers.
        assert_eq!(server.json("/info.php")["https"], serde_json::Value::Null, "{mode}");
    }

    // Without a certificate, one for localhost.
    let port = free_port();
    let listen = format!("tls://127.0.0.1:{port}");
    let server = Server::start("process", &["--workers", "1", "--listen", &listen]);
    let insecure = Client::builder().tls_danger_accept_invalid_certs(true).build().unwrap();
    let response = insecure
        .get(format!("https://localhost:{port}/static.txt"))
        .send()
        .unwrap();
    assert_eq!(response.text().unwrap(), "hello static\n");
    assert!(
        server.log().contains("signed by the server for localhost"),
        "{}",
        server.log()
    );

    std::fs::remove_dir_all(dir).unwrap();
}

/// Runs `image` with the network of the host, until dropped. `None` without Docker or the image.
struct Container(String);

impl Container {
    fn run(name: &str, args: &[&str]) -> Option<Self> {
        let name = format!("{name}-{}", std::process::id());
        let status = Command::new("docker")
            .args(["run", "-d", "--rm", "--name", &name, "--network", "host"])
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .ok()?;
        status.success().then_some(Self(name))
    }
}

impl Drop for Container {
    fn drop(&mut self) {
        let _ = Command::new("docker")
            .args(["rm", "-f", &self.0])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// Gets a certificate from Pebble, the test authority of Let's Encrypt, with TLS-ALPN-01. Skipped
/// without Docker or the images (`ghcr.io/letsencrypt/pebble`, `pebble-challtestsrv`).
#[test]
fn acme_certificate() {
    let images = [
        "ghcr.io/letsencrypt/pebble:2.10.3",
        "ghcr.io/letsencrypt/pebble-challtestsrv:2.10.3",
    ];
    let present = images.iter().all(|image| {
        Command::new("docker")
            .args(["image", "inspect", image])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    });
    if !present {
        eprintln!("skipped: no Docker, or no {}", images.join(" nor "));
        return;
    }

    let dir = std::env::temp_dir().join(format!("hyperphp-acme-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (tls, acme, management, dns) = (free_port(), free_port(), free_port(), free_port());
    std::fs::write(
        dir.join("pebble.json"),
        format!(
            r#"{{"pebble": {{"listenAddress": "127.0.0.1:{acme}", "managementListenAddress": "127.0.0.1:{management}", "certificate": "test/certs/localhost/cert.pem", "privateKey": "test/certs/localhost/key.pem", "httpPort": 5002, "tlsPort": {tls}, "ocspResponderURL": "", "externalAccountBindingRequired": false}}}}"#
        ),
    )
    .unwrap();

    // Every name is 127.0.0.1, for the authority.
    let dns_address = format!("127.0.0.1:{dns}");
    let _dns = Container::run(
        "hyperphp-challtestsrv",
        &[
            images[1],
            "-defaultIPv4",
            "127.0.0.1",
            "-defaultIPv6",
            "",
            "-dnsserver",
            &dns_address,
            "-http01",
            "",
            "-https01",
            "",
            "-tlsalpn01",
            "",
            "-doh",
            "",
            "-management",
            "",
        ],
    )
    .expect("challtestsrv");
    let volume = format!("{}:/pebble.json", dir.join("pebble.json").display());
    let pebble = Container::run(
        "hyperphp-pebble",
        &[
            "-e",
            "PEBBLE_VA_NOSLEEP=1",
            "-v",
            &volume,
            images[0],
            "-config",
            "/pebble.json",
            "-dnsserver",
            &dns_address,
        ],
    )
    .expect("pebble");
    let deadline = Instant::now() + Duration::from_secs(10);
    while TcpStream::connect(("127.0.0.1", acme)).is_err() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    let copied = Command::new("docker")
        .args(["cp", &format!("{}:/test/certs/pebble.minica.pem", pebble.0)])
        .arg(dir.join("ca.pem"))
        .status()
        .unwrap();
    assert!(copied.success());

    std::fs::write(
        dir.join("hyperphp.yaml"),
        format!(
            "certificate:\n  acme:\n    contacts: [mailto:test@example.com]\n    directory_url: https://localhost:{acme}/dir\n    ca: ca.pem\n    storage: storage\nvirtual_hosts:\n- domains: [hyperphp.test, tcp://plain.test]\n- domains: other.test\n"
        ),
    )
    .unwrap();
    let config = dir.join("hyperphp.yaml");
    // The options win over the `listen` of the file: the test listens with them.
    let listen = format!("tls://127.0.0.1:{tls}");
    let args = [
        "--workers",
        "1",
        "--config",
        config.to_str().unwrap(),
        "-n",
        "--listen",
        &listen,
    ];
    let server = Server::start("process", &args);

    let deadline = Instant::now() + Duration::from_secs(30);
    while !server.log().contains("got the certificate of other.test") && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    for domain in ["hyperphp.test", "other.test"] {
        let got = format!("got the certificate of {domain}\n");
        assert!(server.log().contains(&got), "{domain}: {}", server.log());
    }

    // The certificate the authority signed, from its root.
    let root = Client::builder()
        .tls_danger_accept_invalid_certs(true)
        .build()
        .unwrap()
        .get(format!("https://127.0.0.1:{management}/roots/0"))
        .send()
        .unwrap()
        .text()
        .unwrap();
    let client = Client::builder()
        .tls_certs_only([reqwest::Certificate::from_pem(root.as_bytes()).unwrap()])
        .resolve("hyperphp.test", format!("127.0.0.1:{tls}").parse().unwrap())
        .resolve("other.test", format!("127.0.0.1:{tls}").parse().unwrap())
        .build()
        .unwrap();
    for domain in ["hyperphp.test", "other.test"] {
        let response = client.get(format!("https://{domain}:{tls}/static.txt")).send().unwrap();
        assert_eq!(response.text().unwrap(), "hello static\n", "{domain}");
    }
    drop(server);

    // Started again, it serves the certificate of its storage.
    let server = Server::start("process", &args);
    assert!(server.log().contains("from "), "{}", server.log());
    assert!(!server.log().contains("getting the certificate"), "{}", server.log());
    let response = client
        .get(format!("https://hyperphp.test:{tls}/static.txt"))
        .send()
        .unwrap();
    assert_eq!(response.text().unwrap(), "hello static\n");

    drop(server);
    std::fs::remove_dir_all(dir).unwrap();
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
fn large_static_file_is_sent_whole() {
    let root = std::env::temp_dir().join(format!("hyperphp-static-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    // Several read chunks, the last one partial.
    let content: Vec<u8> = (0..700_001u32)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8)
        .collect();
    std::fs::write(root.join("large.bin"), &content).unwrap();

    let server = Server::start_in(&root, "process", &["--workers", "1"]);
    let url = server.url("/large.bin");
    for client in [client(), Client::builder().http2_prior_knowledge().build().unwrap()] {
        let response = client.get(&url).send().unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["content-length"], content.len().to_string());
        assert!(response.bytes().unwrap() == content);
    }

    let response = client().head(&url).send().unwrap();
    assert_eq!(response.headers()["content-length"], content.len().to_string());

    drop(server);
    std::fs::remove_dir_all(&root).unwrap();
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
        if mode != "threads" {
            let mut pids = results.iter().map(|(_, pid)| *pid).collect::<Vec<_>>();
            pids.sort_unstable();
            pids.dedup();
            assert_eq!(pids.len(), 4, "a worker process runs one request at a time");
        }
    }
}

#[test]
fn process_workers_are_recycled_without_losing_requests() {
    for mode in process_modes() {
        let server = Server::start(mode, &["--workers", "2", "--max-requests", "3"]);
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
}

#[test]
fn process_workers_are_replaced() {
    for mode in process_modes() {
        let server = Server::start(mode, &["--workers", "1"]);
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

/// The exit status of `child`, `None` if it still runs after `timeout`.
fn wait_timeout(child: &mut Child, timeout: Duration) -> Option<std::process::ExitStatus> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait().unwrap() {
            return Some(status);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    None
}

#[test]
fn missing_worker_script_is_a_start_up_error() {
    for mode in modes() {
        let mut child = Command::new(env!("CARGO_BIN_EXE_hyperphp"))
            .arg(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/root"))
            .args(["--listen", "127.0.0.1:0", "--mode", mode, "-n"])
            .args(["--workers", "1", "--worker", "missing.php"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();

        let status = wait_timeout(&mut child, Duration::from_secs(5));
        if status.is_none() {
            let _ = child.kill();
        }
        let mut log = String::new();
        child.stdout.take().unwrap().read_to_string(&mut log).unwrap();
        child.stderr.take().unwrap().read_to_string(&mut log).unwrap();
        let status = status.unwrap_or_else(|| panic!("{mode}: the server runs without its worker script\n{log}"));
        assert!(!status.success(), "{mode}: {status}");
        assert!(log.contains("missing.php is not a file"), "{mode}: {log}");
    }
}

#[test]
fn worker_script_failing_before_its_first_request_does_not_block_the_stop() {
    for mode in modes() {
        let mut server = Server::start(mode, &["--workers", "2", "--worker", "../worker/broken.php"]);
        std::thread::sleep(Duration::from_millis(300));

        server.signal("TERM");
        let status = wait_timeout(&mut server.child, Duration::from_secs(5))
            .unwrap_or_else(|| panic!("{mode}: still running\n{}", server.log()));
        assert!(status.success(), "{mode}: {status}\n{}", server.log());
        assert!(server.log().contains("fails before its first request"), "{mode}");
    }
}

#[test]
fn php_ini() {
    let ini = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/php.ini");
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

#[test]
fn configuration_file() {
    let dir = std::env::temp_dir().join(format!("hyperphp-config-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures");
    std::fs::copy(fixtures.join("php.ini"), dir.join("php.ini")).unwrap();
    let config = dir.join("hyperphp.yaml");
    std::fs::write(
        &config,
        "pools:\n  app:\n    workers: 1\n    php_ini: php.ini\n    ini:\n      memory_limit: ${HYPERPHP_TEST_MEMORY:-64M}\n      precision: 9\nunknown_key: true\n",
    )
    .unwrap();

    for mode in modes() {
        let server = Server::start_with_env(
            &fixtures.join("root"),
            mode,
            &["--config", config.to_str().unwrap(), "-d", "precision=11"],
            &[("HYPERPHP_TEST_MEMORY", "80M")],
        );
        let ini: serde_json::Value = server.json("/ini.php");

        assert!(
            ini["loaded"].as_str().unwrap().starts_with(dir.to_str().unwrap()),
            "the php.ini is relative to the configuration: {ini}"
        );
        assert_eq!(ini["memory_limit"], "80M", "from the environment");
        assert_eq!(ini["precision"], "11", "the options win over the file");
        assert!(server.log().contains("unknown key `unknown_key`"), "{}", server.log());
    }

    std::fs::remove_dir_all(dir).unwrap();
}

/// A directory with these files.
fn site_dir(name: &str, files: &[(&str, &str)]) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("hyperphp-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for (file, contents) in files {
        let path = dir.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }
    dir.canonicalize().unwrap()
}

/// The status and the body of `path` for the domain `host`.
fn get_host(server: &Server, host: &str, path: &str) -> (u16, String) {
    let response = client().get(server.url(path)).header("Host", host).send().unwrap();
    (response.status().as_u16(), response.text().unwrap())
}

#[test]
fn virtual_hosts_and_routes() {
    let show = "<?php echo basename(__DIR__), ' ', $_SERVER['DOCUMENT_ROOT'], ' ', $_SERVER['SCRIPT_NAME'];";
    let dir = site_dir(
        "vhosts",
        &[
            ("main/index.php", show),
            ("shop/index.php", show),
            ("shop/build/app.js", "js"),
            ("shop/build/leak.php", "<?php // secret"),
            ("shop/health.txt", "up"),
            ("docs/index.html", "the docs"),
            (
                "hyperphp.yaml",
                "pools: {app: {workers: 1}}\n\
                 root: main\n\
                 headers: {X-Site: main, X-Server: test}\n\
                 access_log: {output: file, path: access.log}\n\
                 virtual_hosts:\n\
                 - domains: [shop.test, '*.shop.test']\n  \
                   root: shop\n  \
                   php: {pool: app}\n  \
                   headers: {X-Site: shop}\n  \
                   routes:\n  \
                   - path: {exact: /health.txt}\n    \
                     access_log: false\n  \
                   - path: {prefix: /build}\n    \
                     php: false\n    \
                     headers: {Cache-Control: immutable}\n\
                 - domains: docs.test\n  \
                   root: docs\n  \
                   php: false\n",
            ),
        ],
    );
    let config = dir.join("hyperphp.yaml");
    let log = dir.join("access.log");

    for mode in modes() {
        let _ = std::fs::remove_file(&log);
        let server = Server::start_in("".as_ref(), mode, &["-n", "--config", config.to_str().unwrap()]);
        let page = |site: &str| (200, format!("{site} {}/{site} /index.php", dir.display()));

        assert_eq!(get_host(&server, "unknown.test", "/a"), page("main"), "{mode}");
        assert_eq!(get_host(&server, "shop.test", "/a"), page("shop"), "{mode}");
        assert_eq!(get_host(&server, "FR.shop.test:80", "/a"), page("shop"), "{mode}");
        assert_eq!(get_host(&server, "docs.test", "/"), (200, "the docs".into()), "{mode}");

        // A route without PHP: neither the fallback nor the source of a script.
        assert_eq!(get_host(&server, "shop.test", "/build/app.js"), (200, "js".into()));
        assert_eq!(get_host(&server, "shop.test", "/build/missing.js").0, 404);
        assert_eq!(get_host(&server, "shop.test", "/build/leak.php"), (404, String::new()));
        assert_eq!(
            get_host(&server, "shop.test", "//%62uild/leak.php"),
            (404, String::new())
        );
        assert_eq!(get_host(&server, "shop.test", "/health.txt"), (200, "up".into()));

        let headers = |host: &str, path: &str| {
            let response = client().get(server.url(path)).header("Host", host).send().unwrap();
            let header = |name| {
                response
                    .headers()
                    .get(name)
                    .map(|v: &reqwest::header::HeaderValue| v.to_str().unwrap().to_owned())
            };
            (header("x-site"), header("x-server"), header("cache-control"))
        };
        let some = |value: &str| Some(value.to_owned());
        assert_eq!(headers("main.test", "/"), (some("main"), some("test"), None), "{mode}");
        assert_eq!(headers("shop.test", "/"), (some("shop"), some("test"), None), "{mode}");
        assert_eq!(
            headers("shop.test", "/build/app.js"),
            (some("shop"), some("test"), some("immutable")),
            "{mode}"
        );

        // The sites share the log they inherit, except the route that has none.
        let lines = wait_lines(&log, 11);
        assert_eq!(lines.len(), 11, "{mode}: {lines:#?}");
        assert!(
            !lines.iter().any(|line| line.contains("/health.txt")),
            "{mode}: {lines:#?}"
        );
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_domain_without_a_site_is_not_found() {
    let dir = site_dir(
        "nosite",
        &[
            ("a/index.php", "<?php echo 'a';"),
            (
                "hyperphp.yaml",
                "pools: {app: {workers: 1}}\nvirtual_hosts: [{domains: a.test, root: a}]\n",
            ),
        ],
    );
    let config = dir.join("hyperphp.yaml");

    for mode in modes() {
        let server = Server::start_in("".as_ref(), mode, &["-n", "--config", config.to_str().unwrap()]);
        assert_eq!(get_host(&server, "a.test", "/"), (200, "a".into()), "{mode}");
        assert_eq!(get_host(&server, "b.test", "/"), (404, String::new()), "{mode}");
        // Not the current directory of the server.
        assert_eq!(get_host(&server, "b.test", "/Cargo.toml").0, 404, "{mode}");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn virtual_hosts_with_a_worker_script() {
    let dir = site_dir(
        "vhosts-worker",
        &[
            (
                "a/worker.php",
                "<?php $n = 0; while (hyperphp_handle_request(function () use (&$n) {\n\
                 echo ++$n, ' ', basename($_SERVER['DOCUMENT_ROOT']), ' ', $_SERVER['SCRIPT_NAME']; }));",
            ),
            ("b/file.txt", "file of b"),
            (
                "hyperphp.yaml",
                "root: a\npools: {app: {workers: 1, worker: a/worker.php}}\n\
                 virtual_hosts: [{domains: b.test, root: b}]\n",
            ),
        ],
    );
    let config = dir.join("hyperphp.yaml");

    for mode in modes() {
        let server = Server::start_in("".as_ref(), mode, &["-n", "--config", config.to_str().unwrap()]);
        assert_eq!(
            get_host(&server, "a.test", "/x"),
            (200, "1 a /worker.php".into()),
            "{mode}"
        );
        assert_eq!(
            get_host(&server, "b.test", "/x"),
            (200, "2 b /worker.php".into()),
            "{mode}"
        );
        assert_eq!(
            get_host(&server, "b.test", "/file.txt"),
            (200, "file of b".into()),
            "{mode}"
        );
    }
    std::fs::remove_dir_all(dir).unwrap();
}

/// Two pools: `api` in worker mode, `web` without, on one worker each.
fn two_pools(name: &str) -> PathBuf {
    let info = "json_encode(['pid' => getmypid(), 'zygote' => posix_getppid(), \
                'precision' => ini_get('precision'), 'root' => basename($_SERVER['DOCUMENT_ROOT'])";
    let worker = format!(
        "<?php $boot = basename($_SERVER['DOCUMENT_ROOT']); $n = 0;\n\
         while (hyperphp_handle_request(function () use (&$n, $boot) {{\n\
         echo {info}, 'boot' => $boot, 'count' => ++$n]); }}));"
    );
    let page = format!("<?php usleep((int) ($_GET['us'] ?? 0)); echo {info}]);");
    site_dir(
        name,
        &[
            ("api/worker.php", &worker),
            ("web/index.php", &page),
            ("docs/index.html", "docs"),
            (
                "hyperphp.yaml",
                "root: web\nphp: {pool: web}\npools:\n\
                 \x20 api: {workers: 1, worker: api/worker.php, ini: {precision: 5}}\n\
                 \x20 web: {workers: 1, ini: {precision: 7}}\n\
                 routes: [{path: {prefix: /api}, root: api, php: {pool: api}}]\n\
                 virtual_hosts:\n\
                 - {domains: api.test, root: api, php: {pool: api}}\n\
                 - {domains: docs.test, root: docs, php: false}\n",
            ),
        ],
    )
}

#[test]
fn each_pool_has_its_workers_and_its_options() {
    let dir = two_pools("pools");
    let config = dir.join("hyperphp.yaml");
    let config = config.to_str().unwrap();

    for mode in process_modes() {
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let address = format!("127.0.0.1:{port}");
        let args = ["-n", "--config", config, "--metrics-listen", &address];
        let server = Server::start_in("".as_ref(), mode, &args);
        let json = |host: &str, path: &str| -> serde_json::Value {
            let (status, body) = get_host(&server, host, path);
            assert_eq!(status, 200, "{mode}: {body}");
            serde_json::from_str(&body).unwrap_or_else(|_| panic!("{mode}: {body}"))
        };

        let web = json("a.test", "/");
        let api = json("api.test", "/x");
        assert_eq!((&web["precision"], &web["root"]), (&"7".into(), &"web".into()));
        assert_eq!((&api["precision"], &api["root"]), (&"5".into(), &"api".into()));
        assert_eq!(api["boot"], "api", "{mode}: the root of the sites of the pool");
        assert_ne!(web["pid"], api["pid"], "{mode}");
        assert_ne!(web["zygote"], api["zygote"], "{mode}: a PHP engine each");

        // A route chooses its pool as well, the same as the virtual host.
        let routed = json("a.test", "/api/x");
        assert_eq!((&routed["pid"], &routed["count"]), (&api["pid"], &2.into()), "{mode}");
        assert_eq!(get_host(&server, "docs.test", "/"), (200, "docs".into()), "{mode}");

        // The requests that wait for a pool do not hold the ones of the other.
        std::thread::scope(|scope| {
            let slow = scope.spawn(|| get_host(&server, "a.test", "/?us=1500000"));
            std::thread::sleep(Duration::from_millis(300));
            assert_eq!(metric_of(port, "web", "hyperphp_workers_busy"), 1.0, "{mode}");
            assert_eq!(metric_of(port, "api", "hyperphp_workers_busy"), 0.0, "{mode}");
            json("api.test", "/x");
            assert!(!slow.is_finished(), "{mode}");
            assert_eq!(slow.join().unwrap().0, 200, "{mode}");
        });

        // The last request counts once its response ended, after the client read it.
        std::thread::sleep(Duration::from_millis(100));
        let requests = r#"hyperphp_php_requests_total{status="200"}"#;
        assert_eq!(metric_of(port, "web", requests), 2.0, "{mode}");
        assert_eq!(metric_of(port, "api", requests), 3.0, "{mode}");
        let queued = "hyperphp_php_queue_time_seconds_count";
        assert_eq!(metric_of(port, "web", queued), 2.0, "{mode}");
        let ready = client().get(format!("http://{address}/ready")).send().unwrap();
        assert_eq!(ready.status(), 200, "{mode}");
        let ready: serde_json::Value = ready.json().unwrap();
        assert_eq!(ready["workers"], 2, "{mode}: {ready}");
        assert_eq!(ready["pools"]["api"]["ready"], 1, "{mode}: {ready}");
        assert_eq!(ready["pools"]["web"]["ready"], 1, "{mode}: {ready}");

        // `SIGHUP` replaces the workers of every pool.
        server.signal("HUP");
        std::thread::sleep(Duration::from_secs(1));
        assert_ne!(json("a.test", "/")["zygote"], web["zygote"], "{mode}");
        assert_ne!(json("api.test", "/x")["zygote"], api["zygote"], "{mode}");
    }

    // PHP threads share one engine.
    if modes().contains(&"threads") {
        let output = Command::new(env!("CARGO_BIN_EXE_hyperphp"))
            .args(["--mode", "threads", "--listen", "127.0.0.1:0", "--config", config])
            .output()
            .unwrap();
        let log = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success() && log.contains("PHP threads are one pool"),
            "{log}"
        );
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_pool_without_a_ready_worker_is_not_ready() {
    let dir = two_pools("pools-ready");
    // Its script never asks for a request.
    std::fs::write(dir.join("api/worker.php"), "<?php sleep(60);").unwrap();
    let config = dir.join("hyperphp.yaml");
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let address = format!("127.0.0.1:{port}");
    let args = ["-n", "--config", config.to_str().unwrap(), "--metrics-listen", &address];
    let server = Server::start_in(
        "".as_ref(),
        "process",
        &[&args[..], &["--shutdown-timeout", "1s"]].concat(),
    );

    assert_eq!(get_host(&server, "a.test", "/").0, 200);
    let ready = client().get(format!("http://{address}/ready")).send().unwrap();
    assert_eq!(ready.status(), 503);
    let ready: serde_json::Value = ready.json().unwrap();
    assert_eq!(ready["pools"]["web"]["ready"], 1, "{ready}");
    assert_eq!(ready["pools"]["api"]["ready"], 0, "{ready}");
    drop(server);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_wrong_configuration_stops_the_start() {
    for (name, config, expected) in [
        (
            "pools",
            "pools: {a: {}, b: {}}",
            "in the default site: several `pools`, and no `php.pool`",
        ),
        (
            "pools-host",
            "pools: {a: {}, b: {}}\nvirtual_hosts: [{domains: a.test, root: .}]",
            "in a.test: several `pools`, and no `php.pool`",
        ),
        (
            "pools-start",
            "root: .\nmode: process\nphp: {pool: a}\npools: {a: {}, b: {worker: missing.php}}",
            "in the pool b: ",
        ),
        ("pool", "php: {pool: a}", "the pool `a`"),
        (
            "root",
            "virtual_hosts: [{domains: a.test}]",
            "in the virtual host a.test: no document root",
        ),
        ("domains", "virtual_hosts: [{root: .}]", "needs `domains`"),
        (
            "twice",
            "virtual_hosts: [{domains: a.test, root: .}, {domains: A.test, root: .}]",
            "two virtual hosts have the domain",
        ),
        ("path", "root: .\nroutes: [{php: false}]", "either `exact` or `prefix`"),
        ("header", "root: .\nheaders: {'a b': c}", "invalid header name"),
        (
            "acme",
            "root: .\nlisten: 'tls://127.0.0.1:0'\ncertificate: {acme: true}",
            "set `certificate.acme.domains`",
        ),
        (
            "wildcard",
            "root: .\nlisten: 'tls://127.0.0.1:0'\ncertificate: {acme: {domains: ['*.a.test']}}",
            "ACME cannot get a certificate for `*.a.test`",
        ),
    ] {
        let config = match config.contains("listen:") {
            true => config.to_owned(),
            false => format!("listen: 127.0.0.1:0\n{config}"),
        };
        let dir = site_dir(&format!("wrong-{name}"), &[("hyperphp.yaml", &config)]);
        let output = Command::new(env!("CARGO_BIN_EXE_hyperphp"))
            // The name alone: the paths are still relative to its directory.
            .current_dir(&dir)
            .args(["-n", "--workers", "1", "--config", "hyperphp.yaml"])
            .output()
            .unwrap();
        let log = String::from_utf8_lossy(&output.stderr).into_owned() + &String::from_utf8_lossy(&output.stdout);
        assert!(!output.status.success(), "{name}: {log}");
        assert!(log.contains(expected), "{name}: {log}");
        std::fs::remove_dir_all(dir).unwrap();
    }
}

/// The value of `name` (with its labels, but the pool) in the metrics of `port`, for the pool
/// a server without `pools` has.
fn metric(port: u16, name: &str) -> f64 {
    metric_of(port, "default", name)
}

fn metric_of(port: u16, pool: &str, name: &str) -> f64 {
    let name = match name.split_once('{') {
        Some((name, labels)) => format!("{name}{{pool=\"{pool}\",{labels}"),
        None => format!("{name}{{pool=\"{pool}\"}}"),
    };
    let metrics = client()
        .get(format!("http://127.0.0.1:{port}/metrics"))
        .send()
        .unwrap()
        .text()
        .unwrap();
    metrics
        .lines()
        .find_map(|line| line.strip_prefix(&*name)?.strip_prefix(' ')?.parse().ok())
        .unwrap_or_else(|| panic!("no {name} in\n{metrics}"))
}

#[test]
fn health_and_readiness() {
    for mode in modes() {
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let address = format!("127.0.0.1:{port}");
        let server = Server::start(mode, &["--workers", "2", "--metrics-listen", &address]);
        let get = |path: &str| client().get(format!("http://{address}{path}")).send().unwrap();

        let health = get("/healthz");
        assert_eq!(health.status(), 200, "{mode}");
        assert_eq!(health.text().unwrap(), "ok\n");

        let deadline = Instant::now() + Duration::from_secs(5);
        let ready = loop {
            let response = get("/ready");
            let status = response.status();
            let ready: serde_json::Value = response.json().unwrap();
            if ready["ready"] == 2 || Instant::now() > deadline {
                break (status, ready);
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(ready.0, 200, "{mode}: {}", ready.1);
        assert_eq!(ready.1["workers"], 2, "{mode}");
        assert_eq!(ready.1["stopping"], false, "{mode}");
        assert_eq!(metric(port, "hyperphp_workers_ready"), 2.0, "{mode}");
        drop(server);
    }
}

#[test]
fn max_memory_replaces_the_workers() {
    for mode in modes() {
        // The worker script starts again once it keeps more than 6 MiB.
        let mut args = worker_args("1");
        args.extend(["--max-memory", "6M"]);
        let server = Server::start(mode, &args);
        let leaks = (0..12).map(|_| server.json("/leak")).collect::<Vec<_>>();
        let boots = leaks
            .iter()
            .map(|leak| leak["boot"].clone())
            .collect::<std::collections::HashSet<_>>();
        assert!(boots.len() >= 2, "{mode}: {leaks:?}");
        assert!(
            leaks.iter().all(|leak| leak["count"].as_u64().unwrap() <= 6),
            "{mode}: {leaks:?}"
        );
        assert!(server.log().contains("max_memory"), "{}", server.log());
        drop(server);

        // Below, the script keeps serving.
        let mut args = worker_args("1");
        args.extend(["--max-memory", "512M"]);
        let server = Server::start(mode, &args);
        let leaks = (0..12).map(|_| server.json("/leak")).collect::<Vec<_>>();
        assert_eq!(leaks[11]["count"], 12, "{mode}: {leaks:?}");
    }

    // A worker process above its private memory is replaced after its request.
    let server = Server::start("process", &["--workers", "1", "--max-memory", "1M"]);
    let pids = (0..3)
        .map(|_| server.json("/info.php")["pid"].as_u64().unwrap())
        .collect::<std::collections::HashSet<_>>();
    assert_eq!(pids.len(), 3, "{pids:?}");
}

#[test]
fn slowlog_logs_the_stack_of_slow_requests() {
    for mode in modes() {
        let server = Server::start(mode, &["--workers", "1", "--slowlog", "300ms"]);

        assert_eq!(server.get("/slow.php?s=0.05").text().unwrap(), "done");
        assert_eq!(server.get("/slow.php?s=1").text().unwrap(), "done");

        let deadline = Instant::now() + Duration::from_secs(2);
        while !server.log().contains("still running") && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let log = server.log();
        assert_eq!(
            log.matches("still running").count(),
            1,
            "{mode}: once, for the slow one\n{log}"
        );
        assert!(log.contains("hyperphp::slowlog"), "{mode}: {log}");
        assert!(
            log.contains("GET /slow.php?s=1 still running after 300ms"),
            "{mode}: {log}"
        );
        // From the frame running, `microtime()` or `spin()`, with the line of each call.
        assert!(
            log.contains(" spin() ") && log.contains("slow.php:6\n"),
            "{mode}: {log}"
        );
        assert!(
            log.contains(" Report::build() ") && log.contains("slow.php:14\n"),
            "{mode}: {log}"
        );
        assert!(
            log.contains(" {main} ") && log.contains("slow.php:20\n"),
            "{mode}: {log}"
        );
        drop(server);

        // In worker mode, from the handler. A call that waits logs once it returns.
        let mut args = worker_args("1");
        args.extend(["--slowlog", "200ms"]);
        let server = Server::start(mode, &args);
        server.get("/sleep.php?us=500000");
        let deadline = Instant::now() + Duration::from_secs(2);
        while !server.log().contains("still running") && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let log = server.log();
        assert!(
            log.contains("GET /sleep.php?us=500000 still running after 200ms"),
            "{mode}: {log}"
        );
        assert!(log.contains("hyperphp_handle_request()"), "{mode}: {log}");
    }
}

#[test]
fn watch_reloads_the_code() {
    for mode in modes() {
        let root = std::env::temp_dir().join(format!("hyperphp-watch-{mode}-{}", std::process::id()));
        std::fs::create_dir_all(root.join("var/cache")).unwrap();
        std::fs::write(root.join("version.php"), "<?php return 'v1';").unwrap();
        // The version is read once, when the worker boots.
        std::fs::write(
            root.join("worker.php"),
            "<?php $v = require __DIR__.'/version.php'; while (hyperphp_handle_request(function () use ($v) { echo $v; })) {}",
        )
        .unwrap();

        let server = Server::start_in(
            &root,
            mode,
            &[
                "--workers",
                "2",
                "--worker",
                "worker.php",
                "--watch",
                root.to_str().unwrap(),
            ],
        );
        assert_eq!(server.get("/").text().unwrap(), "v1", "{mode}");

        // A cache the application writes does not reload it.
        std::fs::write(root.join("var/cache/container.php"), "<?php").unwrap();
        std::thread::sleep(Duration::from_millis(500));
        assert!(!server.log().contains("reloading"), "{mode}: {}", server.log());

        std::fs::write(root.join("version.php"), "<?php return 'v2';").unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut versions = Vec::new();
        while Instant::now() < deadline {
            let version = server.get("/").text().unwrap();
            if version == "v2" {
                break;
            }
            versions.push(version);
            std::thread::sleep(Duration::from_millis(20));
        }
        // Once reloaded, every worker has the new code: none serves the old one.
        assert!(versions.len() < 250, "{mode}: {}", server.log());
        for _ in 0..10 {
            assert_eq!(server.get("/").text().unwrap(), "v2", "{mode}");
        }
        assert!(
            server.log().contains("version.php changed, reloading"),
            "{mode}: {}",
            server.log()
        );

        drop(server);
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn workers_scale_with_the_load() {
    for mode in modes() {
        let port = free_port();
        let address = format!("127.0.0.1:{port}");
        let server = Server::start(
            mode,
            &[
                "--workers",
                "1..4",
                "--worker-idle-timeout",
                "500ms",
                "--metrics-listen",
                &address,
            ],
        );
        assert_eq!(metric(port, "hyperphp_workers"), 1.0, "{mode}");

        // 4 requests of 1 s at once: one worker would take 4 s.
        let start = Instant::now();
        let url = server.url("/sleep.php?us=1000000");
        let clients = (0..4)
            .map(|_| {
                let url = url.clone();
                std::thread::spawn(move || client().get(url).send().unwrap().text().unwrap())
            })
            .collect::<Vec<_>>();
        let pids = clients
            .into_iter()
            .map(|client| client.join().unwrap())
            .collect::<std::collections::HashSet<_>>();
        assert!(
            start.elapsed() < Duration::from_millis(2500),
            "{mode}: {:?}",
            start.elapsed()
        );
        if mode == "process" {
            assert!(pids.len() >= 2, "{mode}: {pids:?}");
        }
        assert!(metric(port, "hyperphp_workers") >= 2.0, "{mode}");

        // Idle, the pool goes back to its minimum.
        let deadline = Instant::now() + Duration::from_secs(5);
        while metric(port, "hyperphp_workers") > 1.0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(metric(port, "hyperphp_workers"), 1.0, "{mode}: {}", server.log());
        assert_eq!(server.get("/sleep.php?us=1").status(), 200, "{mode}");
    }
}

#[test]
fn prometheus_metrics() {
    for mode in modes() {
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let address = format!("127.0.0.1:{port}");
        let server = Server::start(mode, &["--workers", "1", "--metrics-listen", &address]);

        for _ in 0..3 {
            server.get("/sleep.php?us=1");
        }
        server.get("/status.php?code=404");
        server.get("/static.txt");
        assert_eq!(
            metric(port, r#"hyperphp_php_requests_total{status="200"}"#),
            3.0,
            "{mode}"
        );
        assert_eq!(
            metric(port, r#"hyperphp_php_requests_total{status="404"}"#),
            1.0,
            "{mode}"
        );
        assert_eq!(
            metric(port, "hyperphp_php_request_duration_seconds_count"),
            4.0,
            "{mode}"
        );
        assert_eq!(metric(port, "hyperphp_workers"), 1.0, "{mode}");

        // The only worker runs the first request, the second one waits for it.
        let requests = ["/sleep.php?us=600000", "/sleep.php?us=1"].map(|path| {
            let url = server.url(path);
            let request = std::thread::spawn(move || client().get(url).send().unwrap().status());
            std::thread::sleep(Duration::from_millis(150));
            request
        });
        assert_eq!(metric(port, "hyperphp_workers_busy"), 1.0, "{mode}");
        assert_eq!(metric(port, "hyperphp_queue_length"), 1.0, "{mode}");
        assert_eq!(metric(port, "hyperphp_php_requests_in_flight"), 2.0, "{mode}");
        let queued_before = metric(port, "hyperphp_php_queue_time_seconds_sum");
        for request in requests {
            assert_eq!(request.join().unwrap(), 200, "{mode}");
        }

        assert_eq!(metric(port, "hyperphp_php_requests_in_flight"), 0.0, "{mode}");
        assert_eq!(metric(port, "hyperphp_workers_busy"), 0.0, "{mode}");
        let waited = metric(port, "hyperphp_php_queue_time_seconds_sum") - queued_before;
        assert!((0.3..2.0).contains(&waited), "{mode}: waited {waited} s");
    }
}

fn worker_args(workers: &'static str) -> Vec<&'static str> {
    vec!["--workers", workers, "--worker", "../worker/worker.php"]
}

#[test]
fn worker_keeps_its_state_and_resets_the_request() {
    for mode in modes() {
        let server = Server::start(mode, &worker_args("1"));

        let first = server.json("/state?a=1");
        let second: serde_json::Value = client()
            .post(server.url("/state?b=2"))
            .header("Cookie", "k=v")
            .header("X-Custom", "hey")
            .form(&[("p", "1")])
            .send()
            .unwrap()
            .json()
            .unwrap();

        assert_eq!(first["count"], 1, "{mode}");
        assert_eq!(second["count"], 2, "{mode}: the worker keeps its state");
        assert_eq!(first["boot"], second["boot"]);
        assert!(first["script_name"].as_str().unwrap().ends_with("worker/worker.php"));

        assert_eq!(first["method"], "GET");
        assert_eq!(first["get"], serde_json::json!({"a": "1"}));
        assert_eq!(first["cookie"], serde_json::json!([]));
        assert_eq!(first["header"], serde_json::Value::Null);

        assert_eq!(second["method"], "POST");
        assert_eq!(second["uri"], "/state?b=2");
        assert_eq!(second["get"], serde_json::json!({"b": "2"}), "{mode}: $_GET is rebuilt");
        assert_eq!(second["post"], serde_json::json!({"p": "1"}));
        // `variables_order` is `EGPCS` without a php.ini: `$_REQUEST` has the cookies too.
        assert_eq!(second["request"], serde_json::json!({"b": "2", "p": "1", "k": "v"}));
        assert_eq!(second["cookie"], serde_json::json!({"k": "v"}));
        assert_eq!(second["input"], "p=1");
        assert_eq!(second["header"], "hey", "{mode}: $_SERVER is rebuilt");

        // The response of a request does not leak into the next one.
        let response = server.get("/headers");
        assert_eq!(response.status(), 201);
        assert_eq!(response.headers()["x-only-here"], "1");
        assert_eq!(response.headers()["set-cookie"], "c=v");
        assert_eq!(response.text().unwrap(), "headers");

        let response = server.get("/state");
        assert_eq!(response.status(), 200, "{mode}");
        assert!(!response.headers().contains_key("x-only-here"));
        assert!(!response.headers().contains_key("set-cookie"));
        // The output between two requests is in no response.
        assert_eq!(response.json::<serde_json::Value>().unwrap()["count"], 4);

        assert_eq!(
            server.get("/ob").text().unwrap(),
            "buffered",
            "{mode}: open buffers are sent"
        );
        assert_eq!(server.get("/large").bytes().unwrap().len(), 200_000);

        // An INI change ends with its request, the changes of the worker boot stay.
        assert_eq!(server.get("/ini").text().unwrap(), "3 64M");
        let state = server.json("/state");
        assert_eq!(state["precision"], "10", "{mode}");
        assert_eq!(state["memory_limit"], "128M", "{mode}");

        assert!(server.log().contains("worker booted"));
        assert!(server.log().contains("between requests"));
    }
}

#[test]
fn worker_starts_again_after_a_failure() {
    for mode in modes() {
        let server = Server::start(mode, &worker_args("1"));
        let boot = server.json("/state")["boot"].clone();

        // An uncaught exception ends the script. PHP writes it into the response, as for a script.
        let error = server.get("/fatal").text().unwrap();
        assert!(error.starts_with("before"), "{mode}: {error}");
        assert!(error.contains("Uncaught Error: Call to undefined function undefined_function()"));
        let after = server.json("/state");
        assert_eq!(after["count"], 1, "{mode}: the worker started again");
        assert_ne!(after["boot"], boot);

        let exception = server.get("/exception");
        assert_eq!(exception.status(), 500, "{mode}: nothing was sent before the exception");
        assert!(exception.text().unwrap().contains("Uncaught RuntimeException: boom"));
        assert_eq!(server.json("/state")["count"], 1);

        // A fatal error (bailout) too.
        let oom = server.get("/oom").text().unwrap();
        assert!(oom.starts_with("before"), "{mode}: {oom}");
        assert!(oom.contains("Allowed memory size of 16777216 bytes exhausted"));
        assert_eq!(server.json("/state")["count"], 1);

        // An exception the script catches: the script goes on.
        let state = server.json("/state");
        let caught = server.get("/caught");
        assert_eq!(caught.status(), 200, "{mode}: sent with the output");
        assert_eq!(caught.text().unwrap(), "partial");
        let after = server.json("/state");
        assert_eq!(after["boot"], state["boot"], "{mode}: the worker did not start again");
        assert_eq!(after["count"], state["count"].as_u64().unwrap() + 2);
        assert!(server.log().contains("caught: caught by the script"));

        let exit = server.get("/exit");
        assert_eq!(exit.status(), 200, "{mode}: exit() is not an error");
        assert_eq!(exit.headers()["x-exit"], "yes");
        assert_eq!(exit.text().unwrap(), "bye");
        assert_eq!(server.json("/state")["count"], 1);

        let start = Instant::now();
        let timeout = server.get("/timeout").text().unwrap();
        assert!(
            timeout.contains("Maximum execution time of 1 second exceeded"),
            "{mode}: {timeout}"
        );
        assert!(start.elapsed() < Duration::from_secs(5));
        assert_eq!(server.json("/state")["count"], 1);
    }
}

#[test]
fn worker_starts_again_after_a_fatal_error_at_the_end_of_a_request() {
    for mode in modes() {
        // Otherwise PHP sends the head of the response, a 200, to show the error.
        let mut args = worker_args("1");
        args.extend(["-d", "display_errors=0"]);
        let server = Server::start(mode, &args);

        // The response is sent before the session and the superglobals end.
        for (path, status) in [
            ("/fatal-session", 200),
            ("/fatal-destructor", 200),
            ("/fatal-header", 500),
            ("/fatal-output", 500),
            ("/fatal-shutdown", 500),
        ] {
            let before = server.json("/session-id");
            let response = server.get(path);
            assert_eq!(response.status(), status, "{mode}: {path}");
            if status == 200 {
                assert_eq!(response.text().unwrap(), "sent", "{mode}: {path}");
            }

            let after = server.json("/session-id");
            assert_eq!(after["id"], "", "{mode}: {path}: the session of another client");
            assert_eq!(after["status"], 1, "{mode}: {path}");
            assert_ne!(
                after["boot"], before["boot"],
                "{mode}: {path}: the worker started again"
            );
        }
    }
}

#[test]
fn worker_runs_the_shutdown_functions_of_a_request_at_its_end() {
    for mode in modes() {
        let server = Server::start(mode, &worker_args("1"));
        let boot = server.json("/state")["boot"].clone();

        for _ in 0..2 {
            assert_eq!(
                server.get("/shutdown").text().unwrap(),
                "handler first nested",
                "{mode}"
            );
        }
        assert_eq!(server.json("/state")["boot"], boot, "{mode}");
        assert!(!server.log().contains("shutdown function of the boot"), "{mode}");

        let exception = server.get("/shutdown-exception");
        assert_eq!(exception.status(), 500, "{mode}");
        assert!(
            exception
                .text()
                .unwrap()
                .contains("Uncaught RuntimeException: in shutdown")
        );
        // The script ended: its own functions ran.
        assert_ne!(server.json("/state")["boot"], boot, "{mode}");
        let deadline = Instant::now() + Duration::from_secs(2);
        while !server.log().contains("shutdown function of the boot") {
            assert!(Instant::now() < deadline, "{mode}: {}", server.log());
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

#[test]
fn worker_keeps_the_session_handler_of_its_boot() {
    for mode in modes() {
        let server = Server::start(mode, &["--workers", "1", "--worker", "../worker/session.php"]);
        for _ in 0..3 {
            assert_eq!(server.get("/").text().unwrap(), "user boot", "{mode}");
        }
    }
}

#[test]
fn filter_input_reads_the_server_variables() {
    for mode in modes() {
        let server = Server::start(mode, &["--workers", "1"]);
        let get = |value: &str| -> serde_json::Value {
            let request = client().get(server.url("/filter.php?a=1")).header("X-Custom", value);
            request.send().unwrap().json().unwrap()
        };
        for value in ["one", "two"] {
            let expected = serde_json::json!({"method": "GET", "header": value, "server": value, "get": 1});
            assert_eq!(get(value), expected, "{mode}");
        }
    }
}

#[test]
fn worker_waits_without_a_time_limit() {
    for mode in modes() {
        let server = Server::start(
            mode,
            &[
                "--workers",
                "1",
                "--worker",
                "../worker/worker.php",
                "-d",
                "max_execution_time=1",
            ],
        );
        let boot = server.json("/state")["boot"].clone();

        // Longer than the time limit, between two requests.
        std::thread::sleep(Duration::from_millis(1500));

        assert_eq!(
            server.json("/state")["boot"],
            boot,
            "{mode}: the worker did not time out while waiting"
        );
    }
}

#[test]
fn worker_mode_routing() {
    let server = Server::start("process", &worker_args("1"));

    assert_eq!(server.get("/static.txt").text().unwrap(), "hello static\n");
    // A PHP file of the root goes to the worker, it does not run on its own.
    assert_eq!(server.json("/info.php")["uri"], "/info.php");
    assert_eq!(server.json("/no/such/page")["uri"], "/no/such/page");
}

#[test]
fn worker_processes_are_recycled() {
    for mode in process_modes() {
        let mut args = worker_args("2");
        args.extend(["--max-requests", "3"]);
        let server = Server::start(mode, &args);
        let mut pids = std::collections::HashMap::new();

        for _ in 0..20 {
            let state = server.json("/state");
            *pids.entry(state["pid"].as_u64().unwrap()).or_insert(0) += 1;
            assert!(state["count"].as_u64().unwrap() <= 3);
        }

        assert!(pids.values().all(|&count| count <= 3), "{pids:?}");
    }
}

/// Keep-alive clients, more than the workers, all sending slow requests: each one gets served.
/// `padding` bytes of headers make the requests large.
fn fairness(mode: &str, args: &[&str], padding: usize) {
    let server = Server::start(mode, args);
    let deadline = Instant::now() + Duration::from_secs(2);

    let threads = (0..16)
        .map(|_| {
            let url = server.url("/sleep.php?us=100000");
            let padding = "a".repeat(padding);
            std::thread::spawn(move || {
                // One client: one keep-alive connection.
                let client = client();
                let mut served = 0;
                while Instant::now() < deadline {
                    let request = client.get(&url).timeout(deadline - Instant::now());
                    let request = if padding.is_empty() {
                        request
                    } else {
                        request.header("x-padding", &padding)
                    };
                    if request.send().is_ok() {
                        served += 1;
                    }
                }
                served
            })
        })
        .collect::<Vec<_>>();

    let served = threads.into_iter().map(|t| t.join().unwrap()).collect::<Vec<u32>>();

    // 2 workers, 100 ms per request, 2 s: 40 requests for 16 clients. Served in turn, a client
    // waits at most 16 / 2 * 100 ms = 800 ms: each one gets at least 2.
    assert!(
        served.iter().all(|&s| s >= 2),
        "{mode}: some clients waited too long: {served:?}"
    );
    assert!(served.iter().sum::<u32>() >= 30, "{mode}: {served:?}");
}

#[test]
fn slow_requests_are_shared_between_clients() {
    for mode in modes() {
        fairness(mode, &["--workers", "2"], 0);
        fairness(mode, &["--workers", "2", "--worker", "../worker/worker.php"], 0);
    }
}

#[test]
fn process_queue_drops_the_requests_of_gone_clients() {
    let server = Server::start("process", &["--workers", "1"]);
    let mark = std::env::temp_dir().join(format!("hyperphp-mark-{}", std::process::id()));
    let _ = std::fs::remove_file(&mark);

    // The only worker is busy: the next request waits in the queue, and its client gives up.
    let busy = {
        // Built here: under load, building a client can take longer than the wait below.
        let request = client().get(server.url("/sleep.php?us=800000"));
        std::thread::spawn(move || request.send().map(|r| r.status()))
    };
    std::thread::sleep(Duration::from_millis(100));
    let gone = client()
        .get(server.url(&format!("/mark.php?file={}", mark.display())))
        .timeout(Duration::from_millis(200))
        .send();
    assert!(gone.is_err());

    assert_eq!(busy.join().unwrap().unwrap(), 200);
    std::thread::sleep(Duration::from_millis(300));
    assert!(!mark.exists(), "the request of a gone client ran");

    // The worker serves the next requests.
    assert_eq!(server.get("/sleep.php?us=1").status(), 200);
}

#[test]
fn process_queue_takes_large_requests() {
    let server = Server::start("process", &["--workers", "1", "--io-threads", "1"]);
    // 40 requests of 64 KiB of headers: more than the shared memory of a request.
    let padding = "a".repeat(64 * 1024);

    let threads = (0..40)
        .map(|_| {
            let url = server.url("/sleep.php?us=1000");
            let padding = padding.clone();
            std::thread::spawn(move || {
                client()
                    .get(url)
                    .header("x-padding", padding)
                    .send()
                    .map(|r| r.status())
            })
        })
        .collect::<Vec<_>>();

    for thread in threads {
        assert_eq!(thread.join().unwrap().unwrap(), 200, "{}", server.log());
    }
}

#[test]
fn process_queue_with_large_requests_is_shared_between_clients() {
    // 16 clients with 64 KiB of headers on 4 HTTP threads: more than the shared memory of a request.
    fairness("process", &["--workers", "2", "--io-threads", "4"], 64 * 1024);
}

/// A file of the temporary directory, unique to this test process and `name`.
fn temp_file(name: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("hyperphp-{name}-{}", std::process::id()));
    let _ = std::fs::remove_file(&path);
    path
}

#[test]
fn worker_ends_the_session_with_its_request() {
    for mode in modes() {
        let server = Server::start(mode, &worker_args("2"));
        let client = Client::builder().timeout(Duration::from_secs(5)).build().unwrap();

        let first = client.get(server.url("/session")).send().unwrap();
        let cookie = first.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        let first: serde_json::Value = first.json().unwrap();
        assert_eq!(first["n"], 1, "{mode}");

        // A client without a cookie gets a session of its own, not the one of the last request.
        for _ in 0..4 {
            let other: serde_json::Value = client.get(server.url("/session")).send().unwrap().json().unwrap();
            assert_ne!(other["id"], first["id"], "{mode}: the session of another client");
            assert_eq!(other["n"], 1, "{mode}");
        }

        // The session was written and its lock released: the other worker reads it at once.
        for n in 2..6 {
            let again: serde_json::Value = client
                .get(server.url("/session"))
                .header("Cookie", &cookie)
                .send()
                .unwrap()
                .json()
                .unwrap();
            assert_eq!(again["id"], first["id"], "{mode}");
            assert_eq!(again["n"], n, "{mode}");
        }
    }
}

#[test]
fn worker_closes_the_body_and_the_uploads_of_a_request() {
    for mode in modes() {
        let server = Server::start(mode, &worker_args("1"));
        let body = vec![b'a'; 300_000];

        let post = || {
            client()
                .post(server.url("/fds"))
                .body(body.clone())
                .send()
                .unwrap()
                .text()
                .unwrap()
        };
        post();
        let before: usize = post().parse().unwrap();
        for _ in 0..20 {
            post();
        }
        let after: usize = post().parse().unwrap();
        assert_eq!(after, before, "{mode}: a file stays open per request body");

        let form = reqwest::blocking::multipart::Form::new().part(
            "upload",
            reqwest::blocking::multipart::Part::bytes(b"hello".to_vec()).file_name("a.txt"),
        );
        let files = client()
            .post(server.url("/files"))
            .multipart(form)
            .send()
            .unwrap()
            .text()
            .unwrap();
        assert_eq!(files, r#"["upload"]"#, "{mode}");
        assert_eq!(
            server.get("/files").text().unwrap(),
            "[]",
            "{mode}: $_FILES of the previous request"
        );
    }
}

#[test]
fn worker_errors_of_the_request_do_not_reach_the_error_handler_of_the_script() {
    for mode in modes() {
        let server = Server::start(mode, &worker_args("1"));
        let query = (0..1100).map(|i| format!("v{i}=1")).collect::<Vec<_>>().join("&");

        // More variables than `max_input_vars`: PHP warns while it parses them, before the script
        // runs, and the handler of the script turns warnings into exceptions.
        let response = server.get(&format!("/vars?{query}"));
        assert_eq!(response.status(), 200, "{mode}");
        // PHP shows the warning, as php-fpm does without a php.ini.
        let text = response.text().unwrap();
        assert!(
            text.contains("Input variables exceeded 1000") && text.ends_with("1000"),
            "{mode}: {text}"
        );
        // The output of the worker reaches the log of the test a little later.
        let deadline = Instant::now() + Duration::from_secs(2);
        while !server.log().contains("worker booted at /") && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            server.log().contains("worker booted at /"),
            "{mode}: REQUEST_URI while it boots"
        );
    }
}

#[test]
fn worker_requests_start_their_output_as_php() {
    for mode in modes() {
        let mut args = worker_args("1");
        args.extend(["-d", "output_buffering=4096"]);
        let server = Server::start(mode, &args);

        let response = server.get("/late-header");
        assert_eq!(response.headers()["x-late"], "1", "{mode}: output_buffering");
        assert!(
            response.headers()["x-powered-by"].to_str().unwrap().starts_with("PHP/"),
            "{mode}"
        );
    }
}

#[test]
fn putenv_ends_with_its_request() {
    for mode in modes() {
        let server = Server::start(mode, &worker_args("1"));
        assert_eq!(server.get("/putenv").text().unwrap(), "false", "{mode}");
        assert_eq!(server.get("/putenv").text().unwrap(), "false", "{mode}: worker");

        let server = Server::start(mode, &["--workers", "1"]);
        assert_eq!(server.json("/putenv.php")["before"], false, "{mode}");
        assert_eq!(server.json("/putenv.php")["before"], false, "{mode}: classic");
    }
}

#[test]
fn putenv_stays_in_its_thread() {
    if !is_zts() {
        return;
    }
    let server = Server::start("threads", &["--workers", "2"]);
    let slow = std::thread::scope(|scope| {
        let slow = scope.spawn(|| server.json("/putenv.php?v=secret&us=500000"));
        std::thread::sleep(Duration::from_millis(150));
        let other = server.json("/putenv.php?v=other");
        assert_eq!(other["before"], false, "a variable of another thread");
        slow.join().unwrap()
    });
    assert_eq!(slow["after"], "secret");
}

#[test]
fn client_gone_ends_the_script() {
    for mode in modes() {
        let server = Server::start(mode, &["--workers", "1"]);
        let file = temp_file(&format!("abort-{mode}"));

        let mut stream = TcpStream::connect(("127.0.0.1", server.port)).unwrap();
        write!(
            stream,
            "GET /abort.php?file={} HTTP/1.1\r\nHost: localhost\r\n\r\n",
            file.display()
        )
        .unwrap();
        let mut buf = [0; 1024];
        stream.read_exact(&mut buf).unwrap();
        drop(stream);

        std::thread::sleep(Duration::from_secs(3));
        assert!(!file.exists(), "{mode}: the script ran to its end");
    }
}

#[test]
fn incomplete_body_is_not_taken_for_the_whole() {
    for mode in modes() {
        let server = Server::start(mode, &["--workers", "1"]);
        let file = temp_file(&format!("input-{mode}"));

        let mut stream = TcpStream::connect(("127.0.0.1", server.port)).unwrap();
        write!(
            stream,
            "POST /input.php?file={} HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2000000\r\n\r\n",
            file.display()
        )
        .unwrap();
        stream.write_all(&vec![b'a'; 1_500_000]).unwrap();
        stream.shutdown(std::net::Shutdown::Write).unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        while !file.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(
            std::fs::read_to_string(&file).unwrap_or_default(),
            "Request body incomplete",
            "{mode}"
        );
        let _ = std::fs::remove_file(&file);
    }
}

#[test]
fn server_variables_have_the_environment() {
    for mode in modes() {
        let server = Server::start(mode, &["--workers", "1"]);
        assert_eq!(server.get("/env.php").text().unwrap(), "yes", "{mode}");
    }
}

#[test]
fn request_and_response_headers_functions() {
    for mode in modes() {
        let server = Server::start(mode, &["--workers", "1"]);
        let headers: serde_json::Value = client()
            .post(server.url("/headers.php"))
            .header("X-Request-Id", "abc")
            .header("Content-Type", "text/plain")
            .body("x")
            .send()
            .unwrap()
            .json()
            .unwrap();

        assert_eq!(headers["all"]["X-Request-Id"], "abc", "{mode}");
        assert_eq!(headers["all"]["Content-Type"], "text/plain");
        assert_eq!(headers["all"]["Content-Length"], "1");
        assert_eq!(headers["all"], headers["apache"]);
        assert_eq!(headers["response"]["X-Answer"], "42");
    }
}

#[test]
fn fastcgi_finish_request_sends_the_response() {
    for mode in modes() {
        let server = Server::start(mode, &["--workers", "1"]);
        let start = Instant::now();
        assert_eq!(server.get("/finish.php").text().unwrap(), "sent", "{mode}");
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "{mode}: {:?}",
            start.elapsed()
        );

        let server = Server::start(mode, &worker_args("1"));
        let start = Instant::now();
        assert_eq!(server.get("/finish").text().unwrap(), "sent", "{mode}");
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "{mode}: worker {:?}",
            start.elapsed()
        );
    }
}

#[test]
fn worker_does_not_keep_the_names_clients_send() {
    for mode in modes() {
        // Without OPcache, which interns the strings itself.
        let server = Server::start(mode, &worker_args("1"));
        let send = |round: usize| {
            let query = (0..900)
                .map(|i| format!("n{round}x{i}=1"))
                .collect::<Vec<_>>()
                .join("&");
            server.get(&format!("/vars?{query}")).text().unwrap();
        };
        send(0);
        let before: i64 = server.get("/memory").text().unwrap().parse().unwrap();
        for round in 1..20 {
            send(round);
        }
        let after: i64 = server.get("/memory").text().unwrap().parse().unwrap();
        assert!(after - before < 100_000, "{mode}: {} bytes more", after - before);
    }
}

#[test]
fn unreadable_script_is_forbidden() {
    use std::os::unix::fs::PermissionsExt;

    let root = std::env::temp_dir().join(format!("hyperphp-locked-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let script = root.join("locked.php");
    std::fs::write(&script, "<?php echo 'secret';").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o000)).unwrap();

    for mode in modes() {
        let server = Server::start_in(&root, mode, &["--workers", "1"]);
        let response = server.get("/locked.php");
        assert_eq!(response.status(), 403, "{mode}");
        assert_eq!(response.text().unwrap(), "Access denied.\n");
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// An OTLP collector, over HTTP with JSON: keeps the spans, the log records and the metrics it
/// receives. It is a Sentry project too: keeps the envelopes.
struct Collector {
    port: u16,
    spans: Arc<Mutex<Vec<serde_json::Value>>>,
    logs: Arc<Mutex<Vec<serde_json::Value>>>,
    metrics: Arc<Mutex<Vec<serde_json::Value>>>,
    envelopes: Arc<Mutex<Vec<String>>>,
}

struct Received {
    spans: Arc<Mutex<Vec<serde_json::Value>>>,
    logs: Arc<Mutex<Vec<serde_json::Value>>>,
    metrics: Arc<Mutex<Vec<serde_json::Value>>>,
    envelopes: Arc<Mutex<Vec<String>>>,
}

impl Collector {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let spans = Arc::new(Mutex::new(Vec::new()));
        let logs = Arc::new(Mutex::new(Vec::new()));
        let metrics = Arc::new(Mutex::new(Vec::new()));
        let envelopes = Arc::new(Mutex::new(Vec::new()));

        let received = Arc::new(Received {
            spans: spans.clone(),
            logs: logs.clone(),
            metrics: metrics.clone(),
            envelopes: envelopes.clone(),
        });
        std::thread::spawn(move || {
            for stream in listener.incoming().map_while(Result::ok) {
                let received = received.clone();
                std::thread::spawn(move || Self::serve(stream, &received));
            }
        });

        Self {
            port,
            spans,
            logs,
            metrics,
            envelopes,
        }
    }

    fn serve(stream: TcpStream, received: &Received) {
        let Received {
            spans,
            logs,
            metrics,
            envelopes,
        } = received;
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut stream = stream;
        loop {
            let mut length = 0;
            let mut line = String::new();
            let mut request_line = String::new();
            loop {
                line.clear();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    return;
                }
                if line == "\r\n" {
                    break;
                }
                if request_line.is_empty() {
                    request_line.clone_from(&line);
                }
                if let Some((name, value)) = line.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    length = value.trim().parse().unwrap();
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();

            if request_line.contains("/envelope/") {
                envelopes.lock().unwrap().push(String::from_utf8(body).unwrap());
                stream
                    .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 2\r\n\r\n{}")
                    .unwrap();
                continue;
            }

            let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
            for resource in request["resourceSpans"].as_array().into_iter().flatten() {
                for scope in resource["scopeSpans"].as_array().unwrap() {
                    spans
                        .lock()
                        .unwrap()
                        .extend(scope["spans"].as_array().unwrap().iter().cloned());
                }
            }
            for resource in request["resourceLogs"].as_array().into_iter().flatten() {
                for scope in resource["scopeLogs"].as_array().unwrap() {
                    logs.lock()
                        .unwrap()
                        .extend(scope["logRecords"].as_array().unwrap().iter().cloned());
                }
            }
            for resource in request["resourceMetrics"].as_array().into_iter().flatten() {
                for scope in resource["scopeMetrics"].as_array().unwrap() {
                    metrics
                        .lock()
                        .unwrap()
                        .extend(scope["metrics"].as_array().unwrap().iter().cloned());
                }
            }
            stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 2\r\n\r\n{}")
                .unwrap();
        }
    }

    fn endpoint(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// The spans of `trace_id`, once there are `count` of them.
    fn wait(&self, trace_id: &str, count: usize) -> Vec<serde_json::Value> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let spans = self.trace(trace_id);
            if spans.len() >= count || Instant::now() > deadline {
                return spans;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The log records of `trace_id`, once there are `count` of them.
    fn wait_logs(&self, trace_id: &str, count: usize) -> Vec<serde_json::Value> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let logs = (self.logs.lock().unwrap().iter())
                .filter(|log| log["traceId"] == trace_id)
                .cloned()
                .collect::<Vec<_>>();
            if logs.len() >= count || Instant::now() > deadline {
                return logs;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The payloads of the `profile_chunk` items received.
    fn profile_chunks(&self) -> Vec<serde_json::Value> {
        let envelopes = self.envelopes.lock().unwrap();
        let mut chunks = Vec::new();
        for envelope in envelopes.iter() {
            let lines = envelope.lines().collect::<Vec<_>>();
            for item in lines[1..].chunks(2) {
                let header: serde_json::Value = serde_json::from_str(item[0]).unwrap();
                if header["type"] == "profile_chunk" {
                    chunks.push(serde_json::from_str(item[1]).unwrap());
                }
            }
        }
        chunks
    }

    /// The data points of the last export of the metric `name` with a point that `found` accepts,
    /// once there is one.
    fn wait_metric(&self, name: &str, found: impl Fn(&serde_json::Value) -> bool) -> Vec<serde_json::Value> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let points = (self.metrics.lock().unwrap().iter().rev())
                .filter(|metric| metric["name"] == name)
                .map(|metric| {
                    let data = ["histogram", "sum", "gauge"].iter().find_map(|kind| metric.get(*kind));
                    data.and_then(|data| data["dataPoints"].as_array())
                        .cloned()
                        .unwrap_or_default()
                })
                .find(|points| points.iter().any(&found));
            match points {
                Some(points) => return points,
                None if Instant::now() > deadline => return Vec::new(),
                None => std::thread::sleep(Duration::from_millis(20)),
            }
        }
    }

    fn trace(&self, trace_id: &str) -> Vec<serde_json::Value> {
        let spans = self.spans.lock().unwrap();
        spans.iter().filter(|s| s["traceId"] == trace_id).cloned().collect()
    }
}

/// The value of the attribute `key` of `span`, as a string.
fn attribute(span: &serde_json::Value, key: &str) -> Option<String> {
    let attribute = span["attributes"].as_array()?.iter().find(|a| a["key"] == key)?;
    let value = attribute["value"].as_object()?.values().next()?;
    Some(value.as_str().map_or_else(|| value.to_string(), str::to_owned))
}

/// The one span named `name`.
fn span<'a>(spans: &'a [serde_json::Value], name: &str) -> &'a serde_json::Value {
    let found = spans.iter().filter(|s| s["name"] == name).collect::<Vec<_>>();
    assert_eq!(found.len(), 1, "one span {name} in {spans:#?}");
    found[0]
}

fn traced_server(mode: &str, collector: &Collector, args: &[&str]) -> Server {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/root");
    let endpoint = collector.endpoint();
    let mut args = args.to_vec();
    args.extend(["--workers", "1", "--trace"]);
    Server::start_with_env(
        &root,
        mode,
        &args,
        &[
            ("OTEL_EXPORTER_OTLP_ENDPOINT", &endpoint),
            ("OTEL_EXPORTER_OTLP_PROTOCOL", "http/json"),
            ("OTEL_BSP_SCHEDULE_DELAY", "50"),
            ("OTEL_BLRP_SCHEDULE_DELAY", "50"),
        ],
    )
}

/// A number of OTLP JSON: a 64-bit integer is a string.
fn number(value: &serde_json::Value) -> Option<f64> {
    value.as_f64().or_else(|| value.as_str()?.parse().ok())
}

#[test]
fn metrics_count_every_request_by_route_without_traces() {
    for mode in modes() {
        let collector = Collector::start();
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/root");
        let endpoint = collector.endpoint();
        let server = Server::start_with_env(
            &root,
            mode,
            &["--workers", "1", "--export-metrics"],
            &[
                ("OTEL_EXPORTER_OTLP_ENDPOINT", &endpoint),
                ("OTEL_EXPORTER_OTLP_PROTOCOL", "http/json"),
                ("OTEL_METRIC_EXPORT_INTERVAL", "100"),
            ],
        );

        for _ in 0..2 {
            assert_eq!(server.get("/trace.php").text().unwrap(), "handled", "{mode}");
        }
        assert_eq!(server.get("/status.php?code=503").status(), 503, "{mode}");

        // The route of Symfony, without a trace.
        let route = |point: &serde_json::Value| attribute(point, "http.route");
        // The last request: it counts once its response ended, after the client read it.
        let points = collector.wait_metric("http.server.request.duration", |point| {
            attribute(point, "http.response.status_code").as_deref() == Some("503")
        });
        let handled = points.iter().find(|point| route(point).as_deref() == Some("app_trace"));
        let handled = handled.unwrap_or_else(|| panic!("{mode}: {points:#?}"));
        assert_eq!(number(&handled["count"]), Some(2.0), "{mode}");
        assert_eq!(attribute(handled, "http.request.method").as_deref(), Some("GET"));
        assert_eq!(attribute(handled, "url.scheme").as_deref(), Some("http"));
        assert_eq!(attribute(handled, "http.response.status_code").as_deref(), Some("200"));
        assert_eq!(attribute(handled, "error.type"), None, "{mode}");

        let failed = points
            .iter()
            .find(|point| attribute(point, "http.response.status_code").as_deref() == Some("503"));
        let failed = failed.unwrap_or_else(|| panic!("{mode}: {points:#?}"));
        assert_eq!(route(failed), None, "{mode}: no route without Symfony");
        assert_eq!(attribute(failed, "error.type").as_deref(), Some("503"), "{mode}");
        assert_eq!(number(&failed["count"]), Some(1.0), "{mode}");

        let workers = collector.wait_metric("hyperphp.workers", |point| number(&point["asInt"]).is_some());
        assert_eq!(
            workers.first().and_then(|point| number(&point["asInt"])),
            Some(1.0),
            "{mode}"
        );
        let active = collector.wait_metric("http.server.active_requests", |point| {
            number(&point["asInt"]) == Some(0.0)
        });
        assert!(!active.is_empty(), "{mode}: no request in flight once answered");
        let queue = collector.wait_metric("hyperphp.queue.duration", |point| number(&point["count"]) == Some(3.0));
        assert!(!queue.is_empty(), "{mode}: the wait of the 3 requests");

        assert!(
            collector.spans.lock().unwrap().is_empty(),
            "{mode}: no trace without --trace"
        );
    }
}

#[test]
fn exported_metrics_have_their_pool() {
    let dir = two_pools("pools-otlp");
    let config = dir.join("hyperphp.yaml");
    let collector = Collector::start();
    let endpoint = collector.endpoint();
    let server = Server::start_with_env(
        "".as_ref(),
        "process",
        &["-n", "--config", config.to_str().unwrap(), "--export-metrics"],
        &[
            ("OTEL_EXPORTER_OTLP_ENDPOINT", &endpoint),
            ("OTEL_EXPORTER_OTLP_PROTOCOL", "http/json"),
            ("OTEL_METRIC_EXPORT_INTERVAL", "100"),
        ],
    );
    assert_eq!(get_host(&server, "a.test", "/").0, 200);
    assert_eq!(get_host(&server, "api.test", "/x").0, 200);

    for (name, value) in [("hyperphp.workers", "asInt"), ("hyperphp.queue.duration", "count")] {
        for pool in ["api", "web"] {
            let points = collector.wait_metric(name, |point| {
                attribute(point, "hyperphp.pool").as_deref() == Some(pool) && number(&point[value]) == Some(1.0)
            });
            assert!(!points.is_empty(), "{name} of {pool}");
        }
    }
    drop(server);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn traces_follow_the_request_into_php() {
    const CLIENT_SPAN: &str = "b7ad6b7169203331";
    const TRACE: &str = "0af7651916cd43dd8448eb211c80319c";
    const NOT_SAMPLED: &str = "11111111111111111111111111111111";
    const HANDLE: &str = "Symfony\\Component\\HttpKernel\\HttpKernel::handle";

    for mode in modes() {
        let collector = Collector::start();
        let server = traced_server(
            mode,
            &collector,
            &["--trace-function", "traced_work", "--trace-function", "Traced_Failure"],
        );

        for (trace, flags) in [(NOT_SAMPLED, "00"), (TRACE, "01")] {
            let response = client()
                .get(server.url("/trace.php?a=1"))
                .header("traceparent", format!("00-{trace}-{CLIENT_SPAN}-{flags}"))
                .send()
                .unwrap();
            assert_eq!(response.text().unwrap(), "handled", "{mode}");
        }

        // The server, queue, php, startup, shutdown, send response, two handles and two
        // functions. No body to read.
        let spans = collector.wait(TRACE, 10);
        assert_eq!(spans.len(), 10, "{mode}: {spans:#?}");
        assert!(collector.trace(NOT_SAMPLED).is_empty(), "{mode}");

        // Named after the route of the main request, not of the sub-request.
        let request = span(&spans, "GET app_trace");
        assert_eq!(request["kind"], 2, "{mode}: a server span");
        assert_eq!(request["parentSpanId"], CLIENT_SPAN, "{mode}");
        assert_eq!(attribute(request, "http.route").as_deref(), Some("app_trace"), "{mode}");
        assert_eq!(attribute(request, "http.response.status_code").as_deref(), Some("200"));
        assert_eq!(attribute(request, "url.path").as_deref(), Some("/trace.php"), "{mode}");
        assert_eq!(attribute(request, "url.query").as_deref(), Some("a=1"), "{mode}");
        assert_eq!(
            attribute(request, "http.response.body.size").as_deref(),
            Some("7"),
            "{mode}"
        );

        let id = |span: &serde_json::Value| span["spanId"].clone();
        for name in ["queue", "php", "send response"] {
            assert_eq!(span(&spans, name)["parentSpanId"], id(request), "{mode}: {name}");
        }
        let php = span(&spans, "php");
        assert_eq!(attribute(php, "hyperphp.worker.mode").as_deref(), Some(mode));
        // The request not sampled was the first one of the worker.
        assert_eq!(
            attribute(php, "hyperphp.worker.requests").as_deref(),
            Some("2"),
            "{mode}"
        );
        let thread = attribute(php, "thread.name");
        assert_eq!(thread.as_deref(), (mode == "threads").then_some("php-0"), "{mode}");
        for name in ["startup", "shutdown"] {
            assert_eq!(span(&spans, name)["parentSpanId"], id(php), "{mode}: {name}");
        }

        let handles = spans.iter().filter(|s| s["name"] == HANDLE).collect::<Vec<_>>();
        let main = handles.iter().find(|s| s["parentSpanId"] == id(php));
        let main = main.unwrap_or_else(|| panic!("{mode}: {handles:#?}"));
        assert!(
            handles.iter().any(|s| s["parentSpanId"] == id(main)),
            "{mode}: the sub-request"
        );

        let work = span(&spans, "traced_work");
        assert_eq!(work["parentSpanId"], id(main), "{mode}");
        let failure = span(&spans, "traced_failure");
        assert_eq!(failure["parentSpanId"], id(work), "{mode}");
        assert_eq!(failure["status"]["code"], 2, "{mode}: an error");
        assert_eq!(
            attribute(failure, "exception.type").as_deref(),
            Some("RuntimeException"),
            "{mode}"
        );
    }
}

#[test]
fn php_has_the_trace_of_its_request_with_the_secrets_of_the_query_redacted() {
    const TRACE: &str = "0af7651916cd43dd8448eb211c80319c";

    for mode in modes() {
        let collector = Collector::start();
        let server = traced_server(
            mode,
            &collector,
            &["--trace-redact-query", "key", "--trace-sample", "/traceparent.php=0"],
        );

        // No trace of the client: the rule leaves it out, PHP still gets its trace.
        let unsampled = client()
            .get(server.url("/traceparent.php"))
            .send()
            .unwrap()
            .text()
            .unwrap();
        let parts = unsampled.split('-').collect::<Vec<_>>();
        assert_eq!(parts.len(), 4, "{mode}: {unsampled}");
        assert_eq!((parts[0], parts[3]), ("00", "00"), "{mode}: {unsampled}");

        // The trace of the client, sampled: the rule does not apply.
        let sampled = client()
            .get(server.url("/traceparent.php?key=secret&page=2"))
            .header("traceparent", format!("00-{TRACE}-b7ad6b7169203331-01"))
            .send()
            .unwrap()
            .text()
            .unwrap();
        let spans = collector.wait(TRACE, 6);
        let request = spans.iter().find(|s| s["kind"] == 2).unwrap();
        assert_eq!(
            sampled,
            format!("00-{TRACE}-{}-01", request["spanId"].as_str().unwrap()),
            "{mode}"
        );
        assert_eq!(
            attribute(request, "url.query").as_deref(),
            Some("key=REDACTED&page=2"),
            "{mode}"
        );
        assert!(collector.trace(parts[1]).is_empty(), "{mode}");
    }
}

#[test]
fn the_profiler_samples_the_stacks_of_php_and_links_them_to_the_trace() {
    const TRACE: &str = "0af7651916cd43dd8448eb211c80319c";

    for mode in modes() {
        let collector = Collector::start();
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/root");
        let endpoint = collector.endpoint();
        let dsn = format!("http://key@127.0.0.1:{}/42", collector.port);
        let server = Server::start_with_env(
            &root,
            mode,
            &["--workers", "1", "--trace", "--profile"],
            &[
                ("OTEL_EXPORTER_OTLP_ENDPOINT", &endpoint),
                ("OTEL_EXPORTER_OTLP_PROTOCOL", "http/json"),
                ("OTEL_BSP_SCHEDULE_DELAY", "50"),
                ("SENTRY_DSN", &dsn),
                ("SENTRY_RELEASE", "app@1"),
            ],
        );
        let response = client()
            .get(server.url("/profile.php"))
            .header("traceparent", format!("00-{TRACE}-b7ad6b7169203331-01"))
            .send()
            .unwrap();
        assert_eq!(response.text().unwrap(), "done", "{mode}");
        let spans = collector.wait(TRACE, 6);
        // The worker sends its samples as it stops.
        drop(server);

        let chunks = collector.profile_chunks();
        assert_eq!(chunks.len(), 1, "{mode}: {chunks:#?}");
        let chunk = &chunks[0];
        assert_eq!(chunk["version"], "2", "{mode}");
        assert_eq!(chunk["platform"], "php", "{mode}");
        assert_eq!(chunk["release"], "app@1", "{mode}");
        let profile = &chunk["profile"];
        let samples = profile["samples"].as_array().unwrap();
        // 200 ms at 101 Hz, with a margin for a loaded machine.
        assert!(samples.len() >= 5, "{mode}: {} samples", samples.len());
        let frames = profile["frames"].as_array().unwrap();
        let spin = frames.iter().position(|f| f["function"] == "spin").unwrap();
        // The loop, where PHP checks its interrupts.
        let line = frames[spin]["lineno"].as_u64();
        assert!(matches!(line, Some(6 | 7)), "{mode}: {:#?}", frames[spin]);
        assert!(
            frames[spin]["abs_path"].as_str().unwrap().ends_with("/profile.php"),
            "{mode}"
        );
        let main = frames
            .iter()
            .position(|f| f["function"].as_str().unwrap().ends_with("/profile.php"));
        let microtime = frames.iter().position(|f| f["function"] == "microtime").unwrap();
        assert_eq!(
            frames[microtime],
            serde_json::json!({"function": "microtime"}),
            "{mode}"
        );
        let stacks = profile["stacks"].as_array().unwrap();
        // From the function running, an internal one or `spin`, to the code of the file.
        assert!(
            stacks.iter().any(|stack| {
                let stack = stack.as_array().unwrap();
                (stack[0] == spin || (stack[0] == microtime && stack[1] == spin)) && stack.last() == Some(&main.into())
            }),
            "{mode}: {stacks:#?} {frames:#?}"
        );

        let php = span(&spans, "php");
        assert_eq!(
            attribute(php, "sentry.profiler_id").as_deref(),
            chunk["profiler_id"].as_str(),
            "{mode}"
        );
        assert_eq!(
            attribute(php, "thread.id").as_deref(),
            samples[0]["thread_id"].as_str(),
            "{mode}"
        );
    }
}

#[test]
fn traces_of_a_worker_script() {
    for mode in modes() {
        let collector = Collector::start();
        let server = traced_server(
            mode,
            &collector,
            &[
                "--worker",
                "../worker/worker.php",
                "--no-default-trace-functions",
                "--trace-function",
                "json_encode",
            ],
        );

        let traces = ["0af7651916cd43dd8448eb211c80319c", "4bf92f3577b34da6a3ce929d0e0e4736"];
        for trace in traces {
            let response = client()
                .post(server.url("/"))
                .header("traceparent", format!("00-{trace}-b7ad6b7169203331-01"))
                .body("a body")
                .send()
                .unwrap();
            assert_eq!(response.status(), 200, "{mode}");
        }

        // Each request has its own spans: the server, read body, queue, php, startup, shutdown,
        // json_encode, send response.
        for (served, trace) in traces.into_iter().enumerate() {
            let spans = collector.wait(trace, 8);
            assert_eq!(spans.len(), 8, "{mode}: {spans:#?}");
            let php = span(&spans, "php");
            assert_eq!(span(&spans, "json_encode")["parentSpanId"], php["spanId"], "{mode}");
            let request = spans.iter().find(|s| s["kind"] == 2).unwrap();
            for name in ["php", "read body", "send response"] {
                assert_eq!(span(&spans, name)["parentSpanId"], request["spanId"], "{mode}: {name}");
            }
            // Counted since the worker script started.
            let served = (served + 1).to_string();
            assert_eq!(attribute(php, "hyperphp.worker.requests"), Some(served), "{mode}");
        }
    }
}

#[test]
fn logs_of_php_belong_to_their_request() {
    const TRACE: &str = "0af7651916cd43dd8448eb211c80319c";

    for mode in modes() {
        let collector = Collector::start();
        let server = traced_server(mode, &collector, &["--export-logs"]);

        let response = client()
            .get(server.url("/logs.php"))
            .header("traceparent", format!("00-{TRACE}-b7ad6b7169203331-01"))
            .send()
            .unwrap();
        assert_eq!(response.text().unwrap(), "logged", "{mode}");

        let mut logs = collector.wait_logs(TRACE, 5);
        logs.sort_by_key(|log| log["observedTimeUnixNano"].as_str().unwrap().parse::<u64>().unwrap());
        let php = collector.wait(TRACE, 5);
        let php = span(&php, "php");
        let records = logs
            .iter()
            .map(|log| {
                assert_eq!(log["spanId"], php["spanId"], "{mode}: in the php span");
                (
                    log["severityText"].as_str().unwrap(),
                    log["body"]["stringValue"].as_str().unwrap(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            records,
            [
                (
                    "ERROR",
                    "[2026-12-17T10:00:00+00:00] app.ERROR: payment failed {\"order\":42} []"
                ),
                (
                    "WARN",
                    r#"{"message":"slow query","level":300,"level_name":"WARNING","channel":"doctrine"}"#
                ),
                ("INFO", "written in two parts"),
                ("ERROR", "[critical] Uncaught PHP Exception"),
                // The end of the request ends the line.
                ("INFO", "not ended"),
            ],
            "{mode}"
        );

        // php://stderr goes to the stderr of the server as PHP wrote it, once.
        let log = server.log();
        assert_eq!(log.matches("app.ERROR: payment failed").count(), 1, "{mode}: {log}");
        assert!(log.contains("\nwritten in two parts\n"), "{mode}: {log}");
    }
}
