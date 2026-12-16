# hyperphp: how to work in this repository

hyperphp is a PHP application server: one binary that serves HTTP with hyper and runs PHP through
its own SAPI, built on the ext-php-rs fork `joelwurtz/ext-php-rs` (branch `master`). Read
`README.md` first: it describes the modes, the options and the architecture.

## Map

| Path | What it does |
| --- | --- |
| `src/main.rs` | Parses the options, resolves the mode, runs the zygote when `HYPERPHP_ZYGOTE_FD` is set, blocks the signals, starts a backend. |
| `src/instance.rs` | Runs the HTTP server with a `Backend`, handles `SIGHUP` (reload) and the stop signals. |
| `src/server/` | The accept thread, and the HTTP threads: a tokio current-thread runtime and a `LocalSet` each, hyper-util `auto` (HTTP/1.1, h2c). |
| `src/http/` | Routing (`resolve.rs`: `PATH_INFO`, index, fallback), static files, `$_SERVER`, the request body, and `Dispatch` to the PHP workers. |
| `src/php/` | The SAPI: `engine.rs` (startup, php.ini), `sapi.rs` (callbacks, through `SG(server_context)`), `request.rs` (`Job`, body, `ResponseWriter`, `Link`), `worker.rs` (the request loop and worker mode), `module.rs` (`hyperphp_handle_request()`). |
| `src/process/` | `process` mode, the queue shared by the worker processes: the master side (`Pool`, one `IoThread` state per HTTP thread) and the worker side (`WorkerJobs`, `WorkerLink`). `shm.rs`: shared memory and the table of request states. |
| `src/zygote.rs` | The process that starts PHP once and forks the workers. |
| `src/ipc.rs` | The frames between a worker and an HTTP thread, and the encoding of requests and response heads. |
| `tests/server.rs` | Integration tests: start the binary on `tests/fixtures/` and check what HTTP clients get. |
| `bench/` | Benchmarks against nginx + php-fpm and FrankenPHP, micro scripts and a Symfony app. |

## Invariants that bite

Breaking one of these does not always fail a test at once. Keep them in mind for every change.

- **NTS PHP runs on one thread.** `zend_call_stack_init` only runs for the thread that started PHP.
  Elsewhere PHP reports a false "Maximum call stack size" error. In `process` mode, PHP runs on
  the main thread of each worker process. Never move it to another thread.
- **The master runs threads, so it cannot fork.** It starts the zygote by running its own binary
  again, with `HYPERPHP_ZYGOTE_FD`. `main` checks for it before it binds the listeners. Only the
  single-threaded zygote forks.
- **Signals.** `main` blocks the stop signals, `SIGHUP`, `SIGCHLD` and the PHP timers (`SIGPROF`,
  `SIGALRM`) before it starts any thread. Threads and processes inherit the mask. Only a thread
  that runs PHP unblocks the timers (`worker::work`), for `max_execution_time`.
- **SAPI details PHP leaves to the SAPI**:
  - `sapi_activate` keeps the status code of the previous request: `install()` resets it to 200.
  - PHP takes a short `read_post` for the end of the body: `RequestBody::read` fills the buffer
    whole.
  - `exit()` in worker mode is an unwind exit, not a failure (`zend_is_unwind_exit`).
- **Worker mode** (`php/worker.rs`) resets the request state between two
  `hyperphp_handle_request()` calls by hand: the output layers, the SAPI, the INI entries the
  request changed (`restore_ini`), and the time limit. A new kind of request state needs the
  same reset, with a test in `worker_keeps_its_state_and_resets_the_request`.
- **The queue of `process` mode** (`src/process/mod.rs`):
  - A slot of the table is `[generation: 32][worker: 24][flags: 8]`. A request goes
    `FREE → QUEUED`, then either `QUEUED → CLAIMED` (a worker, CAS) or `QUEUED → FREE`
    (withdrawn by the master, CAS), never both.
  - Only the HTTP thread that owns a slot releases it, writes its request memory or reuses it.
  - The pipe holds one byte per ring entry. `RING_SIZE` must stay at or below the smallest pipe
    buffer (16 KiB on macOS).
  - A worker only writes to its socket with an HTTP thread, and the thread only answers. Keep it
    that way, or a full socket buffer can block both sides.
- **No path that skips the waiters.** Starvation came back twice:
  - flume's async `send` let new requests pass the ones that waited;
  - a unix socket is only reported writable again below a quarter of its buffer, so a thread
    that wrote whenever it found room starved the other threads.

  `slow_requests_are_shared_between_clients` and
  `process_queue_with_large_requests_is_shared_between_clients` guard this: keep them passing.
- **File descriptors.** The master holds one socket per (HTTP thread, worker) pair. `main` raises
  the soft `RLIMIT_NOFILE` to the hard limit.

## Building

- The PHP of the system with its embed SAPI (`php-embed` on Arch): a plain `cargo build`. This
  gives an NTS PHP, so only `process` mode.
- A ZTS PHP for `threads` mode: build php-src with `--enable-embed=shared --enable-zts`. Then
  point the build at it. ext-php-rs finds its `libphp`, the rpath finds it at run time:

  ```sh
  PHP_CONFIG=/tmp/php-zts/bin/php-config \
  RUSTFLAGS="-C link-arg=-Wl,-rpath,/tmp/php-zts/lib" \
  CARGO_TARGET_DIR=target/zts cargo build --release
  ```

  The benchmarks expect it in `target/zts/release/hyperphp`. A PHP under `/tmp` goes away on
  reboot.
- The ext-php-rs build bakes in the PHP it found. After a switch to another PHP at the same
  target directory, run `cargo clean -p ext-php-rs`.
- Zend symbols that ext-php-rs does not bind go in `EXT_PHP_RS_ALLOWED_BINDINGS`
  (`.cargo/config.toml`). Don't add an `extern "C"` block. A fix that belongs in ext-php-rs goes
  to the fork, then `cargo update -p ext-php-rs` here.

## Tests

- `cargo test --release` runs the unit tests and `tests/server.rs`. The integration tests run
  each scenario in every mode the PHP supports (`modes()`: `threads` only with ZTS), with `-n`
  unless the test passes `-c`. Run them against an NTS and a ZTS build before saying a change
  works.
- A test for a fix must fail without the fix. To check, run it on the code without the change:
  `git diff > f.patch && git apply -R f.patch`, test, then `git apply f.patch`.
- Timing tests (fairness, parallelism, timeouts) need a margin. Run a new one several times. When
  a test writes an executable then runs it, other threads that fork meanwhile cause `ETXTBSY`:
  serialize them.
- `cargo clippy --release --all-targets` gives no warning, and `cargo fmt` is applied
  (`max_width = 120`).
- If `cargo` is a caching wrapper (`which cargo`), it can replay build scripts. Use the toolchain's
  own `cargo` for anything about build script reruns.

## Benchmarks

`bench/README.md` has the commands, the variables and the results.

- One server at a time on port 18300, pinned with `taskset`: `SERVER_CPUS` (0-11) and
  `CLIENT_CPUS` (12-15). `bench/lib.sh` refuses to start when the port is taken. Stop the
  leftovers with `pkill -x`, never `pkill -f`, which matches your own shell.
- The FrankenPHP process is named `frankenphp-linu` (truncated), and Caddy binds with
  `SO_REUSEPORT`, so a stale instance silently shares the port. This inflated early results.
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

- Commit and push only when asked. The repository is private (`joelwurtz/hyperphp`, branch
  `main`).
- Conventional commits in English, with a scope when one fits (`process`, `worker`, `sapi`):
  `perf(process): share one queue between the worker processes`. The subject says what changes
  for the user of the server. Add a body only when it adds something.
- No mention of an AI agent, and no `Co-Authored-By` trailer.
