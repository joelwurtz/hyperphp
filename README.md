# hyperphp

A PHP application server: one binary that serves HTTP with [hyper](https://hyper.rs) and runs
PHP through its own SAPI, built on [ext-php-rs](https://github.com/joelwurtz/ext-php-rs).

```sh
hyperphp public/ --listen 0.0.0.0:8080
```

## Modes

PHP is not thread safe unless it is built with ZTS, so hyperphp has two modes:

| Mode      | PHP     | How it runs                                                                    |
| --------- | ------- | ------------------------------------------------------------------------------ |
| `threads` | ZTS     | One process. A pool of PHP threads takes the requests from one shared queue.  |
| `process` | NTS/ZTS | The same HTTP threads, PHP runs in worker processes that share a queue.       |

`--mode auto` (the default) picks `threads` with a ZTS PHP, `process` otherwise.

### `threads`

```
accept thread ──round robin──> HTTP threads (one tokio current-thread runtime each)
                                   │  static files are served here
                                   ▼
                       bounded queue of PHP requests
                                   ▼
                       PHP threads (--workers), one request at a time each
```

- The accept thread hands the connections to the HTTP threads in turn, as the redirection.io
  agent does: a thread that accepts for itself gets more than its share of the long-lived
  connections.
- The HTTP threads hand the PHP requests to one shared queue. A request goes to the first free PHP
  thread, whatever its connection.
- The PHP threads are started once and keep their TSRM context: no thread or TSRM setup per request.

### `process`

```
HTTP threads, as in `threads` mode                           (master, no PHP)
   │ request in shared memory, entry in the ring, one byte in the pipe
   ▼
queue: ring of requests in shared memory + pipe ──▶ a free worker reads a byte, takes the oldest
   ▲                                                 entry
   └── socket pair (HTTP thread, worker) ◀── response, and the body as PHP reads it
                                              ▲ fork
                                 zygote: PHP started once (MINIT, opcache)
```

- A free worker takes the next request itself, in the order they came, whatever their connection:
  no request waits behind a busy worker, and a slow script does not hold the other clients. The
  pipe counts the requests in the ring, and the kernel wakes one waiting worker per byte.
- The request goes in shared memory, or over the socket when it is larger than 16 KiB. The worker
  answers on its socket with the HTTP thread that has the request, and asks it for the rest of the
  body as PHP reads it.
- A table in shared memory has the state of each request (queued, taken by a worker, given up by
  its client), changed with atomic operations: a request that timed out in the queue, or whose
  client went away, is withdrawn and never runs. A worker sees a client that went away when PHP
  writes output, and drops it.
- The zygote starts PHP once and forks the workers, as the php-fpm master does: they share the
  opcache memory. The master runs threads, so it starts the zygote by running its own binary
  again.
- The master replaces a worker that exits: the request it ran ends with a 500. It also replaces a
  worker after `--max-requests N` requests. `SIGHUP` starts a new zygote, which reads the php.ini
  again, and replaces every worker once the requests queued before are served.

All modes stop gracefully on `SIGTERM`, `SIGINT` or `SIGQUIT`: the requests in flight finish.

## Worker mode

`--worker public/index.php` starts the script once per PHP worker (a thread in `threads` mode, a
process in `process` mode), so it can boot an application once and serve many requests with it.
Every request that is not a static file goes to it.

```php
<?php

$kernel = boot_the_application(); // once per worker

$handler = static function () use ($kernel): void {
    // $_SERVER, $_GET, $_POST, $_COOKIE, $_FILES and php://input are those of the current request
    $kernel->handle();
};

while (hyperphp_handle_request($handler)) {
    gc_collect_cycles(); // between two requests: output here goes to the log
}
```

- `hyperphp_handle_request()` waits for a request, runs the handler and sends the response. It
  returns `false` when the server stops. The waiting time does not count in `max_execution_time`.
- Headers, status, output buffers and superglobals start fresh for each request. The variables,
  objects and static properties of the script stay.
- When the handler throws or hits a fatal error, PHP writes the error into the response, as for a
  script, and the script ends. hyperphp starts it again. A script that catches the exception goes
  on, and its next call sends the response.
- `exit()` ends the script normally, and it starts again.
- An INI change (`ini_set`) ends with its request. The changes the script makes before its first
  request stay.

## Requests and responses

- Each request is a full PHP request (`php_request_startup` … `php_request_shutdown`), as with
  php-fpm: no state leaks from one request into the next.
- Request bodies up to `--body-buffer-size` (1 MiB) are read before PHP starts, so a slow client
  does not hold a PHP worker. Larger bodies are streamed to PHP.
- A response below 64 KiB that does not call `flush()` goes out in one piece with a
  `content-length`. Larger responses, and `flush()`, stream the output as PHP writes it.
- `$_SERVER` follows php-fpm behind nginx: `SCRIPT_NAME`, `PATH_INFO`, `PHP_SELF`,
  `DOCUMENT_ROOT`, `REMOTE_ADDR`, `HTTP_*` (without `HTTP_PROXY`, httpoxy), `PHP_AUTH_*`, …
- Routing: `/a.php/b` runs `a.php` with `PATH_INFO=/b`. A directory runs its `--index`. Other
  existing files are served as static files. Everything else goes to `--fallback` (`index.php`,
  empty for a 404).
- Static files are read by the HTTP thread itself, 256 KiB at a time: they are most often in the
  page cache, where a read is fast. A file on a slow disk holds its HTTP thread while it is read.
- HTTP/1.1 and HTTP/2 with prior knowledge (h2c).

## Options

```
hyperphp [ROOT] [--listen ADDR]... [--mode auto|threads|process] [--workers N]
         [--io-threads N] [--max-requests N] [--queue-size N] [--queue-timeout 30s]
         [--body-buffer-size BYTES] [--fallback index.php] [--index index.php]
         [--worker script.php] [-c php.ini | -n] [-d name=value]... [--shutdown-timeout 30s] [--debug]
```

`--listen` takes `host:port`, `:port` or `unix:/path`.

PHP finds its php.ini as with the other SAPIs: `PHPRC`, then the configuration path PHP was built
with, plus the `.ini` files of its scan directory (`PHP_INI_SCAN_DIR`). `-c` gives another
php.ini, `-n` loads none, and `-d` entries win over the php.ini.

## Build

hyperphp links the `libphp` of `PHP_CONFIG` (or `php-config` on `PATH`). That PHP must be built
with `--enable-embed`, and with `--enable-zts` for `threads` mode.

With the PHP of the system (`php-embed` on Arch, `libphp-embed` on Debian), a plain `cargo build`
is enough. hyperphp then runs the same PHP as php-fpm: it loads the same php.ini, the `.ini` files
of the same scan directory, and the same shared extensions.

A PHP installed elsewhere links as well, and needs an rpath to find its `libphp` at run time:

```sh
PHP_CONFIG=/opt/php-zts/bin/php-config \
RUSTFLAGS="-C link-arg=-Wl,-rpath,/opt/php-zts/lib" \
cargo build --release
```

The `static-php` feature builds php-src and links it into the binary instead
(`ext_php_rs_build::PhpBinaryBuild`, see `build.rs`). This path is not tested yet.

## Benchmarks

`bench/` compares hyperphp with nginx + php-fpm and FrankenPHP, on small scripts and on a Symfony
application, in classic and worker mode. See [bench/README.md](bench/README.md) for the results
and how to run them.

## Tests

`cargo test` runs the unit tests and `tests/server.rs`. The latter starts the binary on
`tests/fixtures/root` in each mode that the PHP supports. Run it against a ZTS and an NTS PHP.
