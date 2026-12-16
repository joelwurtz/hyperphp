//! Tests of the layer, on the fixtures of the binary, with one pool of worker processes: PHP has
//! one engine per process. A custom `main`, without the test harness: the zygote is this binary
//! started again, and `run_zygote_if_needed` must run first.

use std::{
    convert::Infallible,
    net::SocketAddr,
    path::PathBuf,
    time::{Duration, Instant},
};

use bytes::Bytes;
use http::{Request, Response, StatusCode, request::Parts};
use http_body_util::{BodyExt, Full, StreamBody};
use hyperphp_tower::{FrontController, PhpLayer, PhpScript, Pool, ResolveScript, ResponseBody};
use tower_layer::Layer;
use tower_service::Service;

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/root")
        .canonicalize()
        .unwrap()
}

/// The next service: answers `inner`.
#[derive(Clone)]
struct Inner;

impl<B> Service<Request<B>> for Inner {
    type Response = Response<Full<Bytes>>;
    type Error = Infallible;
    type Future = std::future::Ready<Result<Self::Response, Infallible>>;

    fn poll_ready(&mut self, _cx: &mut std::task::Context<'_>) -> std::task::Poll<Result<(), Infallible>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn call(&mut self, _request: Request<B>) -> Self::Future {
        std::future::ready(Ok(Response::new(Full::new(Bytes::from_static(b"inner")))))
    }
}

/// `/inner/*` to the next service, `/script.php` to that fixture, with an address and a variable.
fn resolver(request: &Parts) -> Option<PhpScript> {
    let path = request.uri.path();
    if path.starts_with("/inner") {
        return None;
    }
    let root = root();
    Some(
        PhpScript::new(&root, root.join(path.trim_start_matches('/')), path)
            .with_remote_addr("10.0.0.1:1234".parse::<SocketAddr>().unwrap())
            .with_server_var("HTTP_X_CUSTOM", "from the resolver"),
    )
}

async fn call<S>(service: &mut S, request: Request<Full<Bytes>>) -> (StatusCode, String)
where
    S: Service<Request<Full<Bytes>>, Response = Response<ResponseBody>, Error = Infallible>,
{
    let response = service.call(request).await.unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&body).into_owned())
}

fn get(uri: &str) -> Request<Full<Bytes>> {
    Request::get(uri).body(Full::default()).unwrap()
}

fn main() {
    hyperphp_tower::run_zygote_if_needed();
    hyperphp_tower::block_php_timers();

    let pool = Pool::builder()
        .workers(1)
        .io_threads(2)
        .no_php_ini()
        .start_process()
        .expect("cannot start the PHP workers");

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut failed = 0;
    let mut run = |name: &str, test: &dyn Fn(&Pool, &tokio::runtime::Runtime)| {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| test(&pool, &runtime)));
        println!("test {name} ... {}", if result.is_ok() { "ok" } else { "FAILED" });
        failed += usize::from(result.is_err());
    };

    run("requests_without_a_script_go_to_the_next_service", &|pool, runtime| {
        let mut service = PhpLayer::new(pool.clone(), resolver).layer(Inner);
        let (status, body) = runtime.block_on(call(&mut service, get("/inner/a")));
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "inner");
    });

    run("server_variables_come_from_the_script", &|pool, runtime| {
        let mut service = PhpLayer::new(pool.clone(), resolver).layer(Inner);
        let (status, body) = runtime.block_on(call(&mut service, get("/info.php?a=1")));
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body.contains(r#""remote_addr":"10.0.0.1""#), "{body}");
        assert!(body.contains(r#""http_x_custom":"from the resolver""#), "{body}");
        assert!(body.contains(r#""script_name":"\/info.php""#), "{body}");
        assert!(body.contains(r#""get":{"a":"1"}"#), "{body}");
    });

    run("front_controller_leaves_the_static_files", &|pool, runtime| {
        let front = FrontController::new(root(), "index.php").with_static_files();
        assert!(front.resolve(&get("/static.txt").into_parts().0).is_none());
        assert!(front.resolve(&get("/info.php").into_parts().0).is_some());
        assert!(front.resolve(&get("/../root/static.txt").into_parts().0).is_some());

        let mut service = PhpLayer::new(pool.clone(), front).layer(Inner);
        let (_, body) = runtime.block_on(call(&mut service, get("/static.txt")));
        assert_eq!(body, "inner");
    });

    run("requests_come_from_many_threads", &|pool, runtime| {
        let service = PhpLayer::new(pool.clone(), resolver).layer(Inner);
        let tasks = (0..20)
            .map(|i| {
                let mut service = service.clone();
                runtime.spawn(async move { call(&mut service, get(&format!("/sleep.php?us={}", 1000 * i))).await })
            })
            .collect::<Vec<_>>();
        for task in tasks {
            let (status, _) = runtime.block_on(task).unwrap();
            assert_eq!(status, StatusCode::OK);
        }
    });

    run("unreadable_body_is_a_400", &|pool, runtime| {
        let mut service = PhpLayer::new(pool.clone(), resolver).layer(Inner);
        let chunks: Vec<Result<http_body::Frame<Bytes>, std::io::Error>> = vec![Err(std::io::Error::other("broken"))];
        let body = StreamBody::new(futures_util_stream(chunks));
        let request = Request::post("/info.php").body(body).unwrap();
        let response = runtime.block_on(service.call(request)).unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    });

    run("no_free_worker_in_time_is_a_503", &|pool, runtime| {
        let slow = PhpLayer::new(pool.clone(), resolver).layer(Inner);
        let mut hurried = PhpLayer::new(pool.clone(), resolver)
            .queue_timeout(Duration::from_millis(200))
            .layer(Inner);

        let busy = {
            let mut slow = slow.clone();
            runtime.spawn(async move { call(&mut slow, get("/sleep.php?us=1500000")).await })
        };
        std::thread::sleep(Duration::from_millis(200));
        let started = Instant::now();
        let (status, _) = runtime.block_on(call(&mut hurried, get("/sleep.php?us=1")));
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(runtime.block_on(busy).unwrap().0, StatusCode::OK);
    });

    run("dead_worker_is_a_500", &|pool, runtime| {
        let mut service = PhpLayer::new(pool.clone(), resolver).layer(Inner);
        let (_, pid) = runtime.block_on(call(&mut service, get("/sleep.php?us=1")));
        let pid: i32 = pid.parse().unwrap();

        let running = {
            let mut service = service.clone();
            runtime.spawn(async move { call(&mut service, get("/sleep.php?us=2000000")).await })
        };
        std::thread::sleep(Duration::from_millis(300));
        // SAFETY: sends a signal to a worker process of this test.
        unsafe { libc::kill(pid, libc::SIGKILL) };

        let (status, _) = runtime.block_on(running).unwrap();
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        // A new worker replaces it.
        std::thread::sleep(Duration::from_millis(500));
        let (status, _) = runtime.block_on(call(&mut service, get("/sleep.php?us=1")));
        assert_eq!(status, StatusCode::OK);
    });

    drop(runtime);
    pool.shutdown(Duration::from_secs(5));

    if failed > 0 {
        println!("{failed} failed");
        std::process::exit(1);
    }
}

/// A stream of `items`, without a dependency on `futures`.
fn futures_util_stream<T: Unpin>(items: Vec<T>) -> impl futures_core::Stream<Item = T> + Unpin {
    struct Iter<T>(std::vec::IntoIter<T>);
    impl<T: Unpin> futures_core::Stream for Iter<T> {
        type Item = T;
        fn poll_next(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<T>> {
            std::task::Poll::Ready(self.0.next())
        }
    }
    Iter(items.into_iter())
}
