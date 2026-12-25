# hyperphp: how to work in this repository

hyperphp is a PHP application server: one binary that serves HTTP with hyper and runs PHP through
its own SAPI, built on ext-php-rs (`extphprs/ext-php-rs`, branch `main`). Its crates are also a
Rust library. Read `README.md` first: it describes the modes, the options, the architecture and
the library.

## Map

A workspace: `Cargo.toml` at the root only declares it.

| Path | What it does |
| --- | --- |
| `crates/hyperphp-sapi` | The SAPI, without hyper, tower or tokio. `engine.rs` (startup, php.ini, one engine per process), `sapi.rs` (callbacks, through `SG(server_context)`), `request.rs` (`Job`, body, `ResponseWriter`, `Link`), `worker.rs` (`JobSource`, the request loop and worker mode), `lifecycle.rs` (the start and end of a worker request, the script opened as php-fpm, the client gone, the body cut short), `env.rs` (environment snapshot for `$_SERVER`, `putenv()` per thread, interned strings), `module.rs` (`hyperphp_handle_request()`, `fastcgi_finish_request()`, `getallheaders()`...), `hyperphp.c` and `ffi.rs` (the C helpers), `signals.rs` (PHP timers), `slowlog.rs` (the stack of the slow requests, through `zend_interrupt_function`, as the profiler), `threads.rs` (`threads` feature: `ThreadPool`), `trace.rs` (`otel` feature: the spans of a request, the Zend observer of the traced functions, the route of Symfony), `profile.rs` (`otel` feature: the sampling profiler, a ticker thread and `zend_interrupt_function`), `log.rs` (`php://stderr`, replaced in `hyperphp.c`, and the messages of PHP, as `tracing` events in their request). |
| `crates/hyperphp-process` | The worker processes. `pool.rs`: the master side (`ProcessPool`, one `IoThread` state per lane: its own IO threads, or the threads of the program that attach, as the binary's HTTP threads) and the worker side (`WorkerJobs`, `WorkerLink`). `shm.rs`: shared memory and the table of request states. `zygote.rs`: `run_zygote_if_needed`, the process that starts PHP once and forks the workers. `ipc.rs`: the frames between a worker and an IO thread, and the configuration the zygote gets. `otel.rs` (`otel` feature): the OTLP exporters of the traces and the logs, installed by each worker after the fork and by the master, the one of the metrics, in the master only, and the sampling rules. `profile.rs` (`otel` feature): the export of the samples to Sentry, in envelopes. |
| `crates/hyperphp-tower` | The library API: `Pool` (threads or processes, `threads` and `process` features), `PhpLayer`/`PhpService`, `ResolveScript`, `PhpScript`, `FrontController`. `request.rs`: `$_SERVER`, the request body, the response. `metrics.rs` (`metrics` feature: Prometheus, `PoolStats` read at each scrape). `otel.rs` (`otel` feature: the server span, `traceparent`, the redacted query, `HYPERPHP_TRACEPARENT`, the OTLP metrics of the requests and of the pool). `examples/axum.rs`, `tests/layer.rs` (custom `main`: the zygote needs `run_zygote_if_needed` first). |
| `crates/hyperphp` | The binary. `main.rs` (mode, signals, pool, layer), `config/` (the options with clap, over the top of the configuration file: `file.rs` for YAML, JSON, TOML and `${VAR}`, `site.rs` for what a site, a virtual host and a route set and inherit, `log.rs` for the log outputs, `units.rs` for the durations, sizes and worker counts), `server/` (the accept thread, and the HTTP threads: a tokio current-thread runtime and a `LocalSet` each, hyper-util `auto`, HTTP/1.1, h2c, and TLS for `tls://`), `pipeline.rs` (what the HTTP thread does around the application for each request: trusted proxies, the site, access log, X-Sendfile, headers, compression), `pools.rs` (the pools of the configuration: their start, their layers, the reload and the stop of all of them), `router.rs` (the virtual host of a request by its domain and listener, then the route by its path), `sites.rs` (what serves each site, built from the configuration: one `PhpService` each, on its pool), `proxy.rs`, `access_log.rs` (its own thread), `compress.rs` (brotli, gzip), `sendfile.rs`, `tls/` (certificates by SNI, self-signed, `acme.rs`: Let's Encrypt with TLS-ALPN-01, one certificate per site, on one thread with blocking reqwest), `watch.rs` (notify, reload), `resolve.rs` (routing as nginx: `PATH_INFO`, index, fallback, worker script), `files.rs` (tower-http `ServeDir`, 403 outside of the root, precompressed files), `metrics.rs` (`--metrics-listen`: `/metrics`, `/healthz`, `/ready` on a thread of its own). |
| `tests/server.rs` | Integration tests of the binary (a `[[test]]` of `crates/hyperphp`): start it on `tests/fixtures/` and check what HTTP clients get. |
| `config.schema.json` | The JSON schema of the configuration file, from its types and their comments (`schemars`). A unit test fails when it is not up to date: `UPDATE_SCHEMA=1 cargo test -p hyperphp --bin hyperphp schema` writes it again. |
| `examples/config/` | Configuration files, one per use. A unit test of `config/mod.rs` reads them all: an unknown key fails it. |
| `bench/` | Benchmarks against nginx + php-fpm and FrankenPHP, micro scripts and a Symfony app. |
| `build-static.sh` | The static binary: PHP from static-php-cli (musl, mimalloc), hyperphp for `<arch>-unknown-linux-musl`, in `dist/`. |

## Invariants that bite

Breaking one of these does not always fail a test at once. Keep them in mind for every change.

- **NTS PHP runs on one thread.** `zend_call_stack_init` only runs for the thread that started PHP.
  Elsewhere PHP reports a false "Maximum call stack size" error. In `process` mode, PHP runs on
  the main thread of each worker process. Never move it to another thread.
- **The master runs threads, so it cannot fork.** It starts the zygote by running its own binary
  again, with `HYPERPHP_ZYGOTE_FD`, and sends it its configuration (`ipc::ZygoteConfig`).
  `run_zygote_if_needed()` runs at the start of `main`, before any thread. Only the
  single-threaded zygote forks, and each worker calls `php_child_init()` right after the fork.
- **Signals.** `main` blocks the stop signals, `SIGHUP`, `SIGCHLD` and the PHP timers (`SIGPROF`,
  `SIGALRM`, `block_php_timers()`) before it starts any thread. Threads and processes inherit the
  mask. Only a thread that runs PHP unblocks the timers (`worker::work`), for
  `max_execution_time`.
- **No hyper, tower or tokio in `hyperphp-sapi`.** Its channels are flume's. What a worker in
  another process needs from the server goes through the `Link` trait, implemented in
  `hyperphp-process`.
- **SAPI details PHP leaves to the SAPI**:
  - `sapi_activate` keeps the status code of the previous request: `install()` resets it to 200.
  - PHP takes a short `read_post` for the end of the body: `RequestBody::read` fills the buffer
    whole.
  - `exit()` in worker mode is an unwind exit, not a failure (`zend_is_unwind_exit`).
- **Worker mode** (`worker.rs`, `lifecycle.rs`) ends each request as soon as its handler returns,
  by hand: output layers, session, superglobals, request body, uploads, `putenv()`, the modules
  in `RELOADED_MODULES`, the INI entries the request changed (`restore_ini`), and the time limit.
  Between two requests, the SAPI stays pointed at the last one, with an output layer whose
  output is logged. The PHP code that runs meanwhile (output handlers, session, destructors) can hit
  a fatal error: the script must then end (`lifecycle::bailed_out`), and every other reset still
  run. A new kind of request state needs the same reset, with a test. FrankenPHP
  (`frankenphp.c`) fixed most of these first: check it for a new one.
- **The queue of `process` mode** (`crates/hyperphp-process/src/pool.rs`):
  - A slot of the table is `[generation: 32][worker: 24][flags: 8]`. A request goes
    `FREE → QUEUED`, then either `QUEUED → CLAIMED` (a worker, CAS) or `QUEUED → FREE`
    (withdrawn by the master, CAS), never both.
  - Only the IO thread that owns a slot releases it, writes its request memory or reuses it.
  - The pipe holds one byte per ring entry. `RING_SIZE` must stay at or below the smallest pipe
    buffer (16 KiB on macOS).
  - A worker only writes to its socket with an IO thread, and the thread only answers. Keep it
    that way, or a full socket buffer can block both sides.
- **No path that skips the waiters.** Starvation came back twice:
  - flume's async `send` let new requests pass the ones that waited;
  - a unix socket is only reported writable again below a quarter of its buffer, so a thread
    that wrote whenever it found room starved the other threads.

  `slow_requests_are_shared_between_clients` and
  `process_queue_with_large_requests_is_shared_between_clients` guard this: keep them passing.
- **Interrupts.** The profiler and the slow log both chain `zend_interrupt_function` and set
  `EG(vm_interrupt)` from a thread of their own: each handler checks its own flag, then calls the
  previous one. These threads start lazily, on the first request of a worker, after the fork.
- **Worker counts.** With `--workers MIN..MAX`, the count of `process` mode is an atomic in the
  header of the ring (`Ring::workers`): the monitor adds to it while requests wait, an idle worker
  takes itself off with a CAS before it exits, and the monitor starts workers up to it. A worker
  that exits otherwise is replaced. The PHP threads do the same with `Queue::threads`.
- **Several pools** (`pools.rs`) only exist in `process` mode, each with its zygote. An HTTP thread is
  attached to all of them (`ATTACHED`). The zygote of each pool runs `main` again up to
  `run_zygote_if_needed`, and only knows its own pool, from its `ZygoteConfig`. Metrics of a pool carry
  its name, and their families are registered once for all the pools (`PhpMetrics::for_pools`).
- **PHP threads stop on the thread that started them.** `ThreadPool::shutdown` ends the PHP engine:
  from another thread, it crashes.
- **Attached threads.** A thread that attached to the `ProcessPool` (`attach_current_thread`) queues
  its requests itself, from its `LocalSet`: the binary's HTTP threads do, to skip a hop. A request
  from any other thread goes through a channel to an IO thread of the pool, or to an attached
  thread when the pool has none.
- **File descriptors.** The master holds one socket per (IO thread or attached thread, worker) pair,
  for the workers of every pool. `main` raises the soft `RLIMIT_NOFILE` to the hard limit.
- **Traces.** `hyperphp-sapi` only uses the API of OpenTelemetry (`opentelemetry::global`), not its
  SDK: the exporter, with its thread and its HTTP client, comes from `hyperphp-process`. Each worker
  process installs its own after the fork (the zygote has no thread), and shuts it down before it
  exits, to send its last spans. The binary installs the one of the master after it blocked the
  signals. Without `--trace` or `--export-metrics`, no observer is registered: PHP compiles every
  function with the observer calls once one is.
- **Logs.** PHP logs through `tracing` (`log.rs`), inside the context of the `php` span, so that a
  record carries its request. The lines of `php://stderr` are already on stderr as PHP wrote them:
  the binary's own output filters `php::stderr` out. A line not ended at the end of the request is
  flushed with it (`log::flush`, before `trace::finish`).

## Building

- The PHP of the system with its embed SAPI (`php-embed` on Arch): a plain `cargo build`. This
  gives an NTS PHP, so only `process` mode.
- A ZTS PHP for `threads` mode: build php-src with `--enable-embed=shared --enable-zts`. Then
  point the build at it, with the `threads` feature. ext-php-rs finds its `libphp`, the rpath
  finds it at run time:

  ```sh
  PHP_CONFIG=/tmp/php-zts/bin/php-config \
  RUSTFLAGS="-C link-arg=-Wl,-rpath,/tmp/php-zts/lib" \
  CARGO_TARGET_DIR=target/zts cargo build --release --features threads
  ```

  `threads` with an NTS PHP fails to build (an assertion in `hyperphp-sapi/src/lib.rs`).

  The benchmarks expect it in `target/zts/release/hyperphp`. A PHP under `/tmp` goes away on
  reboot.
- ext-php-rs runs with its `sapi` feature, which links no PHP. `hyperphp-sapi/build.rs` links the
  `libphp` of `php-config`. With `static-php`, `hyperphp/build.rs` builds php-src and links it
  instead: `PhpBinaryBuild` only works in the build script of a binary.
- `build-static.sh` builds the static binary with static-php-cli (`target/spc`, one
  `target/static-{nts,zts}` each). spc builds PHP with Zig, against its own musl, and gives the
  libraries of the extensions (`spc spc-config --libs`), passed in `HYPERPHP_PHP_LIBS`. Zig links
  the binary too (`CARGO_TARGET_<TRIPLE>_LINKER`, `-C link-self-contained=no`): the musl of Rust
  and the `libstdc++` of the system do not match its objects. mimalloc must come before the libc
  in the link (`MIMALLOC_VERBOSE=1` prints its start). `./build-static.sh test` (and `PHP_ZTS=1`)
  runs the tests on it. spc writes its cache and its logs in its current directory: run it in
  `target/spc`.
- The ext-php-rs build bakes in the PHP it found. After a switch to another PHP at the same
  target directory, run `cargo clean -p ext-php-rs`.
- Zend symbols that ext-php-rs does not bind go in `EXT_PHP_RS_ALLOWED_BINDINGS`
  (`.cargo/config.toml`), and the code that uses them is Rust. Only what bindings cannot reach
  goes in `hyperphp-sapi/src/hyperphp.c`, as small helpers declared in `ffi.rs`, the way
  ext-php-rs has `wrapper.c`: macros (`BG`, `PS`, `GC_ADD_FLAGS`...), structures its headers leave
  out, a function renamed between PHP versions. A fix that belongs in ext-php-rs goes upstream,
  then `cargo update -p ext-php-rs` here.
- A `zval` of ext-php-rs releases its value when it is dropped (`impl Drop for Zval`): never call
  `zval_ptr_dtor` on a Rust `zval` as well.

## Tests

- `acme_certificate` runs Pebble with Docker (`ghcr.io/letsencrypt/pebble`, `pebble-challtestsrv`),
  and skips without them. Pebble refuses 5 % of the nonces on purpose.
- `cargo test --release` runs the unit tests, `tests/server.rs` and `crates/hyperphp-tower/tests/layer.rs`.
  `tests/server.rs` runs each scenario in every mode the binary has (`modes()`: `threads` with a
  ZTS PHP and `--features threads`), with `-n` unless the test passes `-c`. Run them against an
  NTS build and a ZTS build with `--features threads` before saying a change works. A debug build
  of PHP (`--enable-debug`) catches heap corruption the release build hides.
- `tests/layer.rs` has its own `main` (`harness = false`): one pool for the whole test binary.
- A test for a fix must fail without the fix. To check, run it on the code without the change:
  `git diff > f.patch && git apply -R f.patch`, test, then `git apply f.patch`.
- Timing tests (fairness, parallelism, timeouts) need a margin. Run a new one several times. When
  a test writes an executable then runs it, other threads that fork meanwhile cause `ETXTBSY`:
  serialize them.
- `cargo clippy --release --all-targets` gives no warning (and with `--features
  hyperphp/threads,hyperphp-tower/threads,hyperphp-sapi/threads` on a ZTS PHP), and `cargo fmt` is applied
  (`max_width = 120`).
- If `cargo` is a caching wrapper (`which cargo`), it can replay build scripts. Use the toolchain's
  own `cargo` for anything about build script reruns.

## Benchmarks

`bench/README.md` has the commands, the variables and the results.

- One server at a time on port 18300, pinned with `taskset` on whole physical cores (CPU n and
  n+8 are one core): `SERVER_CPUS`, `CLIENT_CPUS`, and `DB_CPUS` for the MariaDB of the Symfony
  application (Docker, `bench/db.sh`). `bench/lib.sh` refuses to start when the port is taken. Stop the
  leftovers with `pkill -x`, never `pkill -f`, which matches your own shell.
- The FrankenPHP process is named `frankenphp-linu` (truncated), and Caddy binds with
  `SO_REUSEPORT`, so a stale instance silently shares the port. This inflated early results.
- FrankenPHP is a Go program: with the Go defaults it leaves its CPUs idle. `FRANKENPHP_ENV`
  (`GOMAXPROCS`, `GOGC`) keeps them busy; check the CPUs of every server under load before
  concluding.
- Only compare numbers of the same session: a reboot or another load moves them by 5-10 %.
- Check `sleep.php` with Little's law. 256 clients on 16 workers of 10 ms give 1 600 req/s and
  160 ms each. A p99 below the average means some requests never finished: starvation.
- `RUNTIME=1` shows the PHP of each server (version, ZTS, php.ini, opcache, JIT). Compare it
  before comparing numbers.

## Code style

- Match the surrounding code: names, comment density, idioms.
- Comments only explain what the code does not show. No history of the approaches that were
  tried. Every `unsafe` block says why it is sound (`// SAFETY:`).
- A change of behaviour, mode or option updates `README.md` in the same commit. A change of
  performance updates `bench/README.md` with numbers from the same session.

## Git

- Commit and push only when asked. The repository is public (`joelwurtz/hyperphp`, branch
  `main`).
- Conventional commits in English, with a scope when one fits (`process`, `worker`, `sapi`):
  `perf(process): share one queue between the worker processes`. The subject says what changes
  for the user of the server. Add a body only when it adds something.
- No mention of an AI agent, and no `Co-Authored-By` trailer.
