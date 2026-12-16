//! An axum application: a route in Rust, the files of `public/` with tower-http, and every other
//! request to the PHP front controller `public/index.php`, run by worker processes.
//!
//! ```sh
//! cargo run -p hyperphp-tower --example axum
//! curl localhost:8080/api/hello   # Rust
//! curl localhost:8080/hello.txt   # a static file
//! curl localhost:8080/any/path    # PHP
//! ```

use std::{net::SocketAddr, path::PathBuf, time::Duration};

use axum::{Router, extract::ConnectInfo, routing::get};
use http::request::Parts;
use hyperphp_tower::{FrontController, PhpLayer, PhpScript, Pool, ResolveScript};
use tower_http::services::ServeDir;
use tower_layer::Layer;

fn main() {
    // Before anything else: the worker processes come from this binary, started again.
    hyperphp_tower::run_zygote_if_needed();
    // Before any thread starts: only the PHP workers take the signals of the PHP timers.
    hyperphp_tower::block_php_timers();
    tracing_subscriber::fmt::init();

    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("examples/public");

    let pool = Pool::builder()
        .workers(4)
        .no_php_ini()
        .start_process()
        .expect("cannot start the PHP workers");

    // `index.php` for every request but the files of `public/`, with the address of the client,
    // which axum gives with `ConnectInfo`.
    let front = FrontController::new(&root, "index.php").with_static_files();
    let resolver = move |request: &Parts| -> Option<PhpScript> {
        let mut script = front.resolve(request)?;
        if let Some(ConnectInfo(addr)) = request.extensions.get::<ConnectInfo<SocketAddr>>() {
            script.remote_addr = Some(*addr);
        }
        Some(script)
    };

    let php = PhpLayer::new(pool.clone(), resolver).layer(ServeDir::new(&root));
    let app = Router::new()
        .route("/api/hello", get(|| async { "Hello from Rust\n" }))
        .fallback_service(php);

    let runtime = tokio::runtime::Runtime::new().expect("cannot start the runtime");
    runtime.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:8080")
            .await
            .expect("cannot listen on 127.0.0.1:8080");
        tracing::info!("listening on http://127.0.0.1:8080");

        axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
            .with_graceful_shutdown(async {
                let _ = tokio::signal::ctrl_c().await;
            })
            .await
            .expect("the server failed");
    });

    pool.shutdown(Duration::from_secs(30));
}
