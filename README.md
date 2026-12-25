# hyperphp

A PHP application server: one binary that serves HTTP with [hyper](https://hyper.rs) and runs
PHP through its own SAPI, built on [ext-php-rs](https://github.com/extphprs/ext-php-rs).

```sh
hyperphp public/ --listen 0.0.0.0:8080
```

Its parts are also a Rust library: put PHP behind an axum or hyper server, see
[Use as a library](#use-as-a-library).

## Modes

PHP is not thread safe unless it is built with ZTS, so hyperphp has two modes:

| Mode      | PHP     | How it runs                                                                    |
| --------- | ------- | ------------------------------------------------------------------------------ |
| `threads` | ZTS     | One process. A pool of PHP threads takes the requests from one shared queue.   |
| `process` | NTS/ZTS | The same HTTP threads, PHP runs in worker processes that share a queue.       |

`threads` mode needs the `threads` feature, which needs a ZTS PHP: the build fails otherwise.
`--mode auto` (the default) picks `threads` when the binary has it, `process` otherwise.

### `threads`

```
accept thread ──round robin──> HTTP threads (one tokio current-thread runtime each)
                                   │  static files are served here (tower-http)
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
- The HTTP threads attach to the pool: each one queues its requests and relays their responses
  itself. The request goes in shared memory, or over the socket when it is larger than 16 KiB.
  The worker answers on its socket with the HTTP thread that has the request, and asks it for the
  rest of the body as PHP reads it.
- A table in shared memory has the state of each request (queued, taken by a worker, given up by
  its client), changed with atomic operations: a request that timed out in the queue, or whose
  client went away, is withdrawn and never runs. A worker sees a client that went away when PHP
  writes output, and drops it.
- The zygote starts PHP once and forks the workers, as the php-fpm master does: they share the
  opcache memory. The master runs threads, so it starts the zygote by running its own binary
  again.
- The master replaces a worker that exits: the request it ran ends with a 500. It also replaces a
  worker after `--max-requests N` requests, and a worker whose private memory (resident, without
  the pages shared with the other processes, as the opcache: Linux only) is above
  `--max-memory SIZE` after a request. `SIGHUP` starts a new zygote, which reads the php.ini
  again, and replaces every worker once the requests queued before are served.

`--workers 4..32` scales the workers, in both modes: 4 at the start, more while requests wait
and every worker is busy (as many as run at most every 20 ms, up to 32), and a worker that waited
for a request longer than `--worker-idle-timeout` (10 s) stops, down to 4. In worker mode, a new
worker boots its script before its first request. `hyperphp_workers` follows the count.

All modes stop gracefully on `SIGTERM`, `SIGINT` or `SIGQUIT`: the requests in flight finish.

`SIGHUP` loads the PHP code again: the worker processes are replaced, by a new zygote which
reads the php.ini again; the PHP threads start their worker script again after their request (a
thread waiting for one serves the next with the new code), and compile the scripts of the requests
as the opcache sees them change.

### Watch mode

`--watch src --watch config` (or `watch:` in the configuration file) reloads as `SIGHUP` does when
a file of these directories changes: for development, the worker mode then serves the code as it
is written. Changes less than 200 ms apart make one reload. The changes in `.git`, `.idea`,
`node_modules`, `var/cache`, `var/log`, `storage/framework` and `storage/logs` do not reload: the
caches and logs the application writes would reload it again and again.

```yaml
watch: [src, config, templates]
# or
watch:
  paths: [src, config]
  ignore: [var/cache, generated]   # instead of the default ones
```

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
  returns `false` when the server stops, or when the script uses more than `--max-memory`
  (`memory_get_usage()`) after a request: the script ends, and starts again. The waiting time does not count in `max_execution_time`.
- The request ends as soon as the handler returns: its response is sent, its session written and
  closed, its body and uploaded files freed, its superglobals emptied. The next one starts fresh:
  headers, status, output buffers (`output_buffering`, `X-Powered-By`), superglobals, session,
  `putenv()`. The variables, objects and static properties of the script stay.
- PHP parses each request with its own error handler: one the script set (a framework turning
  warnings into exceptions) does not run for the errors of a client, as too many input variables.
- A client that goes away does not stop the handler: the worker serves the next request.
- When the handler throws or hits a fatal error, PHP writes the error into the response, as for a
  script, and the script ends. hyperphp starts it again. A script that catches the exception goes
  on, and its next call sends the response.
- A fatal error while the request ends (an output handler, the write of the session, a destructor)
  also ends the script, which starts again.
- The functions a request registers with `register_shutdown_function()` run when its handler
  returns, before its response is sent. The ones the script registers before its first request, or
  between two requests, run when the script ends.
- `exit()` ends the script normally, and it starts again.
- The worker script must exist when the server starts. A script that ends before its first request
  (an error while it boots) starts again a second later, until the server stops.
- An INI change (`ini_set`) ends with its request. The changes the script makes before its first
  request stay, as does the save handler it sets with `session_set_save_handler()`.

## Requests and responses

- Each request is a full PHP request (`php_request_startup` … `php_request_shutdown`), as with
  php-fpm: no state leaks from one request into the next.
- Request bodies up to `--body-buffer-size` (1 MiB) are read before PHP starts, so a slow client
  does not hold a PHP worker. Larger bodies are streamed to PHP.
- A response below 64 KiB that does not call `flush()` goes out in one piece with a
  `content-length`. Larger responses, and `flush()`, stream the output as PHP writes it.
- The reason phrase PHP sets with a status line (`header('HTTP/1.1 399 Custom')`) goes out in the
  HTTP/1.1 status line.
- `$_SERVER` follows php-fpm behind nginx: `SCRIPT_NAME`, `PATH_INFO`, `PHP_SELF`,
  `DOCUMENT_ROOT`, `REMOTE_ADDR`, `HTTP_*` (without `HTTP_PROXY`, httpoxy), `PHP_AUTH_*`, …
  It also has the environment of the server when it started, as with the CLI: the request wins.
- `fastcgi_finish_request()` sends the response and lets the script go on, as with php-fpm.
  `getallheaders()`, `apache_request_headers()` and `apache_response_headers()` give the headers.
- A client that goes away ends the script, unless it calls `ignore_user_abort(true)`, as with
  php-fpm. A request body that ends before its `content-length` makes `php://input` throw a
  `RuntimeException`. When PHP reads it itself (form data), the request gets a 400.
- A script that cannot be read answers 403, one that does not exist 404, as with php-fpm.
- With a thread safe PHP, `putenv()` only changes what `getenv()` returns in its thread, for its
  request: the threads share the environment of the process, and `setenv` races with them. The
  commands the script runs do not see the change.
- Routing: `/a.php/b` runs `a.php` with `PATH_INFO=/b`. A directory runs its `--index`. Other
  existing files are served as static files. Everything else goes to `--fallback` (`index.php`,
  empty for a 404).
- Static files are served by tower-http's `ServeDir`: `Last-Modified`, ranges, `HEAD`.
- `--compress` (`http.compress: true`) compresses the responses, of PHP and static files, with
  brotli or gzip as the client prefers them in `Accept-Encoding`, brotli first at an
  equal quality. Only the types worth it: text, JSON, XML, JavaScript, SVG, wasm, fonts other than
  woff; not the images, media or archives, nor `text/event-stream`, a body below 64 bytes, a 206,
  a 304, a response already encoded or with `Cache-Control: no-transform`. What PHP flushes is
  flushed compressed. A compressed response has `Vary: accept-encoding`, no `Content-Length` and no
  `Accept-Ranges`, and a weak `ETag`. A static file with a `.br` or `.gz` next to it goes as that
  file, compressed once ahead. Both encoders run at their fastest level by default (brotli 1,
  gzip 1: brotli 1 is still smaller than gzip); `http.compress: {brotli: 4, gzip: 6}` compresses
  more, for fewer requests per second (see `bench/README.md`).
- `--sendfile` (`http.sendfile`) sends the file a PHP response names in `X-Sendfile`, from the HTTP
  thread: the PHP worker is free as soon as it answered. PHP gets `X-Sendfile-Type: X-Sendfile`
  (`$_SERVER['HTTP_X_SENDFILE_TYPE']`), so Symfony's `BinaryFileResponse` (and Laravel's
  `download()`) answer with the path instead of the content once
  `BinaryFileResponse::trustXSendfileTypeHeader()` is called. The response keeps the headers of
  PHP (its `Content-Type`, `Content-Disposition`, cookies), with the length and the date of the
  file, and the ranges and conditional requests of the client. The path is absolute, or relative
  to the document root, and must be inside one of `--sendfile-root` (the document root by
  default): 403 otherwise, 404 for a file that does not exist. `header: X-Accel-Redirect` uses the
  header of nginx instead.
- Behind a trusted proxy (`--trusted-proxy 10.0.0.0/8`, or `trusted_proxies`),
  `REMOTE_ADDR` is the client the proxy gives in `Forwarded` or `X-Forwarded-For` (the first
  address that is not a trusted proxy), without `REMOTE_PORT`, and `HTTPS`, `REQUEST_SCHEME` and
  `SERVER_PORT` follow `X-Forwarded-Proto` or the `proto` of `Forwarded`. With
  `x_forwarded_host: true`, `HTTP_HOST` and `SERVER_NAME` are the host of `X-Forwarded-Host`. The
  headers of a client that is not a trusted proxy change nothing. The traces and the access log
  have the same client.
- HTTP/1.1 and HTTP/2 with prior knowledge (h2c), and HTTPS (below).

## HTTPS

`--listen tls://0.0.0.0:443` (or `https://`) serves HTTPS: TLS 1.2 and 1.3 with rustls and
aws-lc-rs, the post-quantum key exchange (X25519MLKEM768) first, then HTTP/2 or HTTP/1.1 as ALPN
chooses. PHP gets `HTTPS=on`. The certificate comes from:

- files: `--tls-cert cert.pem --tls-key key.pem`, or `certificate.file`, one entry per
  certificate. Each one serves the names of its certificate (SNI, `*.domain` too), the first one
  the clients that give no name or another one;
- an ACME authority, Let's Encrypt by default (`certificate.acme`), for the domains of the virtual
  hosts, one certificate each, with the TLS-ALPN-01 challenge: the authority connects to port 443 of
  each name, and the `tls://` listener answers with the certificate of the challenge. No other port,
  no file in the document root. The server keeps the account and the certificates in `storage` (the
  keys readable by their owner only), serves the stored ones at once when it starts, and renews each
  30 days before it ends. The files win over it for the names they have;
- without either, a certificate for `localhost` the server signs itself, for development (logged).

```yaml
listen: [":80", "tls://:443"]

certificate:
  file:                          # --tls-cert, --tls-key
    - key: /etc/ssl/private/example.key
      certificates: [/etc/ssl/example.crt]   # the certificate, then its chain
  acme:                          # or true, without contacts
    contacts: ["mailto:admin@example.com"]
    directory_url: https://acme-v02.api.letsencrypt.org/directory  # the default
    storage: /var/lib/hyperphp/acme          # the default
    # ca: pebble.pem             # an authority the system does not trust

virtual_hosts:
  - domains: [example.com, www.example.com]  # a certificate for both

  - domains: ["*.example.org"]
    certificate:
      acme: { domains: [a.example.org, b.example.org] }

  - domains: [internal.example.com]
    certificate: { acme: false }
```

- A virtual host takes the `acme` section of the top of the file, and changes what it sets. The
  domains that no `tls://` listener serves, as `tcp://example.com`, get no certificate.
- ACME proves whole public domains only. For a wildcard, give its certificate in a file, or the
  names it needs in `acme.domains`, which replaces the domains of the virtual host. The server logs
  the domains it has no certificate for when it starts.
- Without virtual hosts, `acme.domains` at the top of the file gives the names.

## Options

```
hyperphp [ROOT] [--config FILE | --no-config] [--listen ADDR]... [--mode auto|threads|process]
         [--workers N|MIN..MAX [--worker-idle-timeout 10s]] [--io-threads N] [--max-requests N] [--max-memory SIZE] [--queue-size N]
         [--queue-timeout 30s] [--slowlog DURATION [--slowlog-max-frames 50]]
         [--body-buffer-size 1M] [--header-read-timeout 10s] [--trusted-proxy NETWORK]...
         [--access-log OUTPUT] [--compress] [--sendfile [--sendfile-root DIR]...]
         [--fallback index.php]
         [--index index.php] [--worker script.php] [-c php.ini | -n] [-d name=value]...
         [--metrics-listen ADDR]
         [--trace [--trace-function NAME]... [--no-default-trace-functions]
                  [--trace-sample RULE]... [--trace-redact-query NAME]...]
         [--tls-cert FILE --tls-key FILE]
         [--export-logs] [--export-metrics] [--profile] [--watch PATH]... [--shutdown-timeout 30s]
         [--debug]
```

`--listen` takes `host:port`, `:port`, `tls://host:port` (HTTPS) or `unix:/path`,
`--metrics-listen` the same without TLS. Durations take
`ms`, `s` (the default), `m` or `h`, sizes `K`, `M` or `G`.

PHP finds its php.ini as with the other SAPIs: `PHPRC`, then the configuration path PHP was built
with, plus the `.ini` files of its scan directory (`PHP_INI_SCAN_DIR`). `-c` gives another
php.ini, `-n` loads none, and `-d` entries win over the php.ini.

## Configuration file

The server reads `--config FILE`, or the first `hyperphp.yaml`, `hyperphp.yml`, `hyperphp.json`
or `hyperphp.toml` of `./`, `~/.config/hyperphp/` (`$XDG_CONFIG_HOME/hyperphp/`) and
`/etc/hyperphp/`; `--no-config` reads none.

- `${NAME}` is the environment variable `NAME`, `${NAME:-default}` gives a default when it is not
  set or empty, `$$` is a `$`. A variable that is not set, without a default, is an error.
- A key the server does not know is logged, as a typo.
- [`config.schema.json`](config.schema.json) is its JSON schema: an editor completes the keys and shows
  the errors, with this first line in YAML (`"$schema"` in JSON):

  ```yaml
  # yaml-language-server: $schema=https://raw.githubusercontent.com/joelwurtz/hyperphp/main/config.schema.json
  ```

- The paths are relative to the directory of the file.

The top of the file is the default site. A server with one site needs nothing else:

```yaml
listen: [":8080"]
root: public
pools:
  app: { workers: 16, worker: public/index.php }
```

[`examples/config/`](examples/config) has complete files to start from: [one application](examples/config/single-site.yaml),
[worker mode](examples/config/worker.yaml) behind a load balancer,
[several sites](examples/config/virtual-hosts.yaml), [several pools](examples/config/pools.yaml) of PHP workers,
[HTTPS](examples/config/https.yaml) with Let's Encrypt, and
[development](examples/config/development.yaml).

### Virtual hosts and routes

A virtual host serves some domains, a route some paths of a site. They have the same sections as
the top of the file, and take from the level above what they do not set:

```yaml
root: /srv/app/public
php: { fallback: index.php }
http: { compress: true }
access_log: { output: stdout }

virtual_hosts:
  - domains: [example.com, "*.example.com"]
    routes:
      - path: { exact: /health }
        access_log: false
      - path: { prefix: /build }
        php: false               # only the static files
        headers: { Cache-Control: "public, max-age=31536000, immutable" }

  - domains: [docs.example.com]
    root: /srv/docs
    php: false
```

| Section | What it sets |
| --- | --- |
| `root` | The document root. A route keeps the whole path: with `root: /srv/a`, `/build/app.js` is `/srv/a/build/app.js`. |
| `php` | `false` for the static files only, or `index`, `fallback` and `pool`. |
| `http` | `compress`, `sendfile` and `body_buffer_size`. |
| `headers` | Headers set on the responses, over the ones of PHP. A level adds its own to the ones above. |
| `access_log` | Where the requests are logged, `false` for nowhere. A level that sets one replaces the one above. |
| `certificate` | The certificates, not in a route: see [HTTPS](#https). |

- `php`, `access_log`, `http.compress` and `http.sendfile` are `false`, `true` or their options.
  `true` below a `false` finds the options of the levels above.
- The most specific wins, whatever the order of the file: a whole domain, then the longest
  wildcard (`*.example.com` has the subdomains at any depth, not `example.com`), then the default
  site; in a site, an exact path, then the longest prefix.
- A prefix is made of whole segments: `/build` has `/build` and `/build/app.js`, not `/builder`.
- A domain can be the one of a listener only: `tls://example.com:443`, `tcp://example.com`,
  `example.com:8081`, or `:8081` for any domain.
- The routes of the top of the file are the ones of the default site: the virtual hosts do not
  have them.
- With virtual hosts and no `root` at the top (nor `ROOT`), the other domains get a 404.
- Without PHP, a directory serves its `index.html`, and a `.php` file is a 404, not its source.
- In worker mode, the PHP requests of every site of the pool go to its worker script, with the
  `DOCUMENT_ROOT` of their site.

The options of the command line win over the top of the file, and the `-d` entries over the `ini` of
the pools. What a virtual host or a route sets wins over the options.

### Pools

`pools` are the PHP workers, as the pools of php-fpm: each has its own workers, queue, php.ini, `ini`
entries, worker script and opcache. A site, or a route, chooses its own with `php.pool`:

```yaml
root: /srv/app/public
php: { pool: web }

pools:
  web: { workers: 8..32 }
  api: { workers: 8, worker: /srv/api/public/index.php }
  slow: { workers: 2, ini: { memory_limit: 1G, max_execution_time: 300 } }

routes:
  - path: { prefix: /export }
    php: { pool: slow }          # its long requests do not take the workers of `web`

virtual_hosts:
  - domains: [api.example.com]
    root: /srv/api/public
    php: { pool: api }
```

- With one pool, or none, `php.pool` is not needed. With several, a site that runs PHP must have one,
  its own or the one of the level above.
- Several pools need `process` mode: PHP threads share the PHP engine of their process, with one
  php.ini.
- The options of the command line about the workers (`--workers`, `-c`, `-d`, `--max-requests`...)
  win in every pool. `--worker` is an error with several pools.
- `SIGHUP` and `--watch` reload every pool.
- The pools isolate the load and the PHP configuration, not the users: every worker runs as the user of
  the server.

### Reference

```yaml
# The default site: also in a virtual host and in a route
root: public                     # ROOT
php:                             # or false
  pool: app                      # one of `pools`, not needed when there is only one
  index: index.php
  fallback: index.php
http:
  compress: true                 # --compress, or {brotli: 4, gzip: 6} for the levels
  sendfile:                      # --sendfile
    header: X-Sendfile           # or X-Accel-Redirect
    roots: [/var/private]        # --sendfile-root; the document root when empty
  body_buffer_size: 1M
headers: { X-Frame-Options: DENY }
access_log: { output: stdout }   # --access-log, see Access log
certificate:                     # also in a virtual host, see HTTPS
  acme: { contacts: ["mailto:admin@example.com"] }
routes: []                       # also in a virtual host
virtual_hosts: []

# The server
listen: [":8080", "tls://:8443", "unix:/run/hyperphp.sock"]
mode: auto                       # --mode
io_threads: 8
header_read_timeout: 10s
trusted_proxies:                 # --trusted-proxy
  ips: [10.0.0.0/8]              # the loopback and private networks when empty
  forwarded: true                # the defaults
  x_forwarded_for: true
  x_forwarded_proto: true
  x_forwarded_host: false        # also the host that chooses the virtual host

pools:                           # the PHP workers, see Pools
  app:
    workers: 16                  # or "4..32" (or {min: 4, max: 32}) to scale
    worker: public/index.php     # --worker
    php_ini: /usr/local/etc/php/php.ini # -c, or false for -n
    ini:                         # -d
      memory_limit: 256M
      opcache.enable: true
    idle_timeout: 10s            # --worker-idle-timeout
    max_requests: 1000
    max_memory: 256M             # --max-memory
    slowlog:
      timeout: 2s                # --slowlog
      max_frames: 50
    queue:
      size: 1024                 # --queue-size
      timeout: 30s               # --queue-timeout

metrics:
  listen: 127.0.0.1:9100         # --metrics-listen: /metrics, /healthz, /ready

telemetry:
  trace:                         # or `trace: true`
    functions: ["App\\Service\\Mailer::send"]
    default_functions: true
    sample: ["admin.example.com/*=1", "/health=0"]
    redact_query: [token]
  logs: true                     # --export-logs
  metrics: true                  # --export-metrics
  profile: true                  # --profile

log:                             # stderr in text by default
  - output: stderr               # stderr, stdout or file
    format: json                 # text or json
    level: info                  # trace, debug, info, warn, error; RUST_LOG wins
  - output: file
    path: /var/log/hyperphp.log
    level: warn

watch: [src, config]             # --watch
shutdown_timeout: 30s
debug: false
```

## Metrics

`--metrics-listen 127.0.0.1:9100` serves Prometheus metrics on `/metrics`, on its own address. All but
`hyperphp_info` have the name of their [pool](#pools) in the label `pool`, `default` without `pools`:

| Metric | What it counts |
| --- | --- |
| `hyperphp_php_requests_total{status}` | PHP requests answered, by status. The static files do not count. |
| `hyperphp_php_request_duration_seconds` | From the request to the end of its response (histogram). |
| `hyperphp_php_queue_time_seconds` | How long a request waited for a free worker (histogram). |
| `hyperphp_php_requests_in_flight` | PHP requests not answered yet. |
| `hyperphp_workers`, `hyperphp_workers_busy` | The PHP workers, and the ones running a request. |
| `hyperphp_workers_ready` | The PHP workers that started and asked for a request: their worker script booted. |
| `hyperphp_queue_length` | Requests waiting for a worker. |
| `hyperphp_info{version, mode}` | Always 1. |

The same address serves the health of the server, for a load balancer or Kubernetes:

- `/healthz`: 200 while the server runs (liveness);
- `/ready`: 200 while each pool has at least one PHP worker ready for requests and the server does not
  stop, 503 otherwise (readiness), with the workers in JSON, all together then by pool:
  `{"ready":16,"workers":16,"busy":3,"queued":0,"stopping":false,"pools":{"default":{…}}}`. A worker
  is ready once it asked for its first request: in worker mode, once its script booted.

The worker measures the queue time with the monotonic clock of the machine, the same in every
process. A request whose client goes away before its response counts in no total.

`--export-metrics` sends metrics with OTLP instead, with the same variables as the traces
(`OTEL_EXPORTER_OTLP_METRICS_ENDPOINT` for another endpoint), every `OTEL_METRIC_EXPORT_INTERVAL`
milliseconds (60 000), cumulative unless `OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE=delta`.
They count every request, whether `--trace` records it or not, and the names follow the
conventions of OpenTelemetry for HTTP:

| Metric | What it counts |
| --- | --- |
| `http.server.request.duration` | From the request to the end of its response (histogram), by `http.request.method`, `url.scheme`, `network.protocol.version`, `http.response.status_code`, `http.route`, and `error.type` for a 5xx. |
| `http.server.active_requests` | PHP requests not answered yet, by method and scheme. |
| `hyperphp.queue.duration` | How long a request waited for a free worker (histogram). |
| `hyperphp.workers`, `hyperphp.workers.busy` | The PHP workers, and the ones running a request. |
| `hyperphp.workers.ready` | The PHP workers that started and asked for a request. |
| `hyperphp.queue.length` | Requests waiting for a worker. |

The `hyperphp.*` metrics have the name of their [pool](#pools) in the attribute `hyperphp.pool`.

The route is the one of the traces (below): Symfony's, or the one of `hyperphp_set_route()`, so
that a page counts once whatever its parameters. A request without one has no `http.route`. To
read the route of Symfony, PHP runs with the observer of `HttpKernel::handle`, as with `--trace`.

## Traces

`--trace` records an OpenTelemetry trace of each PHP request, and exports it with OTLP over HTTP
(protobuf, or JSON with `OTEL_EXPORTER_OTLP_PROTOCOL=http/json`). The standard variables configure
it:

```sh
OTEL_EXPORTER_OTLP_ENDPOINT=https://collector.example.com/otlp \
OTEL_EXPORTER_OTLP_HEADERS="Authorization=Bearer <token>" \
hyperphp --trace public
```

The export goes over rustls with aws-lc-rs: TLS 1.3 with a post-quantum key exchange
(X25519MLKEM768) when the collector has one. The certificates of the system are trusted
(`SSL_CERT_FILE` and `SSL_CERT_DIR` change them, also for the static binary).

The service is `hyperphp` unless `OTEL_SERVICE_NAME` names it. `OTEL_TRACES_SAMPLER` and
`OTEL_TRACES_SAMPLER_ARG` choose the requests to record: all of them by default, and the ones the
client records when it sends a `traceparent`.

`--trace-sample [HOST]/PATH=RATIO` records another ratio of the requests to a host and a path:
`HOST` a name or `*.domain` (any host without it), `PATH` a path or a prefix ending with `*`,
`RATIO` from 0 to 1. The first rule that matches applies; a request with the trace of its client
follows the client:

```sh
OTEL_TRACES_SAMPLER=parentbased_traceidratio OTEL_TRACES_SAMPLER_ARG=0.01 \
hyperphp --trace --trace-sample 'admin.example.com/*=1' --trace-sample '/health=0' public
```

The server decides before PHP runs: a request it does not record costs PHP nothing.

The trace has the query of the URL (`url.query`), without the values of the secrets the
conventions of OpenTelemetry list (`sig`, `Signature`, `X-Goog-Signature`, `AWSAccessKeyId`):
`--trace-redact-query key` adds one, `key=REDACTED` in the trace.

PHP gets the span of the server for its request, recorded or not, as a W3C `traceparent` in
`$_SERVER['HYPERPHP_TRACEPARENT']` (`00-<trace id>-<span id>-<flags>`): what PHP reports goes in
the trace of the server with it, as the errors of Sentry with
`Sentry\State\Scope::registerExternalPropagationContext()`.

A trace has:

- the server span, `GET /index.php`, from the request to the end of its response. With a route,
  it is named after it (`GET app_products`) and has `http.route`: Symfony's (`_route` of the main
  request), or the one the script gives to `hyperphp_set_route('/products/{id}')`, and the size of
  the response body (`http.response.body.size`);
- `read body`: the read of the request body before it goes to a worker, when it has one. A body
  above the buffer (1 MiB) goes on to PHP as it reads it;
- `queue`: the wait for a worker;
- `php`: the request in PHP, with `startup` and `shutdown`, and a span for each call of the
  traced functions, nested as they call each other. A database call has its SQL
  (`db.query.text`), a call that throws is an error, with `exception.type`. The span has the
  worker: `hyperphp.worker.mode` (`process` or `threads`), the thread (`thread.name`) in `threads`
  mode, and `hyperphp.worker.requests`, the requests the worker served, this one included: since
  its worker script started, in worker mode;
- `send response`: from the start of the response to its end, as the client reads it.

The traced functions: PDO, `PDOStatement::execute`, mysqli, `pg_query` and the other pgsql
queries, `curl_exec`, `Redis::*`, `RedisCluster::*`, `Memcached::*`, Predis, the request handler
of Symfony and Laravel, and `Twig\Environment::render` (`TraceConfig::DEFAULT_FUNCTIONS`).
`--trace-function` adds one, `function`, `Class::method` or `Class::*`; with
`--no-default-trace-functions`, only these. A request has at most 1 000 function spans.

PHP asks once per function whether to trace it: the others cost nothing. Without `--trace` or
`--export-metrics`, PHP runs without the observer. Each worker process exports its own spans,
from a thread of its own; under a load above what the collector takes, the exporter drops spans
and logs it (`OTEL_BSP_MAX_QUEUE_SIZE`, or sample less).

## Access log

`--access-log stdout` (or `stderr`, or the path of a file) logs one line per request, PHP or static
file, in the combined log format of Apache and nginx, with the duration in seconds:

```
203.0.113.7 - - [21/Dec/2026:21:29:32 +0000] "GET /a?b=1 HTTP/1.1" 200 1234 "-" "curl/8.24.0" 0.012
```

The `access_log` section also writes JSON, and to syslog (RFC 5424, `udp://host:port` or
`unix:///dev/log`):

```yaml
access_log:
  output: syslog                 # stdout, stderr, file or syslog
  format: json                   # text or json
  address: udp://127.0.0.1:514   # syslog; unix:///dev/log by default
  tag: my-app                    # the application of the syslog messages: hyperphp by default
  # path: /var/log/access.log    # file
```

```json
{"time":"2026-12-21T21:29:32.035000Z","client":"203.0.113.7","method":"GET","host":"example.com","path":"/a","query":"b=1","protocol":"HTTP/1.1","status":200,"body_size":1234,"duration":0.012,"referer":null,"user_agent":"curl/8.24.0"}
```

- The client is the one of a trusted proxy (`--trusted-proxy`).
- A request counts once its response is sent, with the size of the body the client got. A client
  that goes away before the response is a 499.
- A thread of its own writes the log: an output that does not keep up drops lines (and logs
  it), it never holds a request.

## Logs

What PHP writes to `php://stderr` goes to the stderr of the server as it is: a Monolog
`StreamHandler` on `php://stderr` logs as in a container. The messages of PHP (`error_log()`,
warnings, uncaught exceptions) go to the log of the server.

`--export-logs` also exports them with OTLP, with the same variables as the traces
(`OTEL_EXPORTER_OTLP_LOGS_ENDPOINT` for another endpoint), one record per line, with the logs of
the server. A record belongs to its request: with `--trace`, it has the trace and the `php` span of
the request. Its level comes from the line when it has one: Monolog's `app.ERROR:` or JSON
`"level_name"`, Symfony's `[error]`; a line without one is `INFO`, a PHP error `ERROR`, a warning
`WARN`.

## Slow log

`--slowlog 2s` logs the stack of a PHP request still running after 2 s, once per request, as the
slow log of php-fpm, at the level `warn` with the target `hyperphp::slowlog`:

```
WARN hyperphp::slowlog: GET /report?id=4 still running after 2s:
#0 PDOStatement::execute()
#1 App\Repository\ReportRepository::find() /app/src/Repository/ReportRepository.php:42
#2 App\Controller\ReportController::show() /app/src/Controller/ReportController.php:18
...
#9 {main} /app/public/index.php:20
```

- A thread of each process watches the requests; past the timeout, it sets the interrupt flag of
  PHP (`EG(vm_interrupt)`), as `max_execution_time` does, and PHP logs its own stack at its next
  instruction: no `ptrace`, nothing stops. A call that waits (a query, `sleep()`) logs once it
  returns, its stack still the one of the request.
- With `--trace` and `--export-logs`, the record has the trace of its request.
- `--slowlog-max-frames` (50) bounds the stack, from the frame running. `RUST_LOG` filters it as
  the other logs (`hyperphp::slowlog=off`).

```yaml
pools:
  app:
    slowlog:
      timeout: 2s                # --slowlog
      max_frames: 50             # --slowlog-max-frames
```

## Profiles

`--profile` samples the stack of the PHP requests 101 times a second, and sends the samples to the
continuous profiling of the Sentry project of `SENTRY_DSN`, with `SENTRY_RELEASE` and
`SENTRY_ENVIRONMENT` (`production` by default):

```sh
SENTRY_DSN=https://<key>@o1.ingest.sentry.io/<project> hyperphp --profile --trace public
```

A thread of the process sets the interrupt flag of PHP (`EG(vm_interrupt)`) for each PHP thread
running a request, as `max_execution_time` does; PHP reads its stack at the next instruction that
checks it, on its own thread (`zend_interrupt_function`), as Excimer does. A worker between two
requests gets no sample. A call that holds PHP, as a query, ends before PHP reads the stack: the
sample after it starts one tick after the previous one, and the wait shows in the function that
made the call.

Each worker process sends its samples from a thread of its own, every 60 s and when it stops, in
`profile_chunk` envelopes (sample format v2) of up to 10 waiting; above, a chunk is dropped. With
`--trace`, the spans of PHP have `sentry.profiler_id` and `thread.id`, so that Sentry finds the
samples of a span.

## Build

hyperphp links the `libphp` of `PHP_CONFIG` (or `php-config` on `PATH`). That PHP must be built
with `--enable-embed`, and with `--enable-zts` for `threads` mode, which also needs
`--features threads`.

With the PHP of the system (`php-embed` on Arch, `libphp-embed` on Debian), a plain `cargo build`
is enough. hyperphp then runs the same PHP as php-fpm: it loads the same php.ini, the `.ini` files
of the same scan directory, and the same shared extensions.

A PHP installed elsewhere links as well, and needs an rpath to find its `libphp` at run time:

```sh
PHP_CONFIG=/opt/php-zts/bin/php-config \
RUSTFLAGS="-C link-arg=-Wl,-rpath,/opt/php-zts/lib" \
cargo build --release --features threads
```

The `static-php` feature builds php-src and links it into the binary instead
(`ext_php_rs_build::PhpBinaryBuild`, see `crates/hyperphp/build.rs`). It downloads the version of
`php-config`, whose headers it builds against: that PHP needs no embed SAPI. The binary loads no
`libphp` at run time:

```sh
cargo build --release --features static-php
```

### Static binary

`build-static.sh` builds a hyperphp that loads no library at all, for any Linux of the same
architecture: `dist/hyperphp-linux-<arch>`. [static-php-cli](https://static-php.dev) (spc, downloaded
in `target/spc`) builds PHP as a static embed library against musl, with its extensions and their
libraries, then hyperphp links it into a `<arch>-unknown-linux-musl` binary:

```sh
./build-static.sh
PHP_EXTENSIONS=ctype,mbstring,pdo_mysql PHP_VERSION=8.4 PHP_ZTS=1 ./build-static.sh
./build-static.sh test   # the tests, on the same PHP
```

- `PHP_EXTENSIONS` lists the extensions (see the script for the default), `PHP_VERSION` the
  version of PHP. `PHP_ZTS=1` builds a thread safe PHP, for `threads` mode:
  `dist/hyperphp-zts-linux-<arch>`.
- Zig, which spc uses to build PHP, links the binary as well: with its musl, and its libc++ for
  the C++ of ICU (`intl`). It also builds the C of the crates (`aws-lc-sys` for TLS).
- spc downloads most sources through the GitHub API, which allows 60 requests an hour without a
  token: set `GITHUB_TOKEN`.
- The extensions are built in: such a binary cannot load a shared extension (`extension=`, `dl()`,
  FFI).
- [mimalloc](https://github.com/microsoft/mimalloc) replaces the allocator of musl, for PHP and
  for the server: with the one of musl, the server answers half the requests.
- PHP looks for its php.ini in `/usr/local/etc/php`, as the official Docker images of PHP.
- musl resolves names from `/etc/hosts` and `/etc/resolv.conf` only: no NSS.
- With the default extensions, the binary weighs about 75 MB, most of it the data of ICU.

Any PHP built with `--enable-embed=static` links the same way: without a `libphp.so` next to
`php-config`, hyperphp links `libphp.a`, and the libraries of `HYPERPHP_PHP_LIBS` (linker
arguments: `-L`, `-l`, paths of `.a` files), or by default those of `php-config --libs`.

## Use as a library

| Crate | What it does |
| --- | --- |
| `hyperphp-sapi` | Starts PHP and runs its requests and worker scripts, without a web server. `threads` feature: PHP threads in this process. `otel` feature: the spans of the workers. |
| `hyperphp-process` | Worker processes forked from a zygote, sharing one queue, as php-fpm. Any PHP. |
| `hyperphp-tower` | A tower layer: the requests its resolver finds a PHP script for go to PHP, the others to the next service. `metrics` feature: the metrics above, in a `prometheus-client` registry (`PhpMetrics`, `PhpLayer::metrics`). `otel` feature: the traces above (`otel::install`, `PoolBuilder::trace`); the server span is a child of the span the service is called in, from `tracing` with `tracing-opentelemetry` or the current OpenTelemetry context, before the `traceparent` of the client. |
| `hyperphp` | The server binary, built on `hyperphp-tower`. |

```rust
use hyperphp_tower::{FrontController, PhpLayer, Pool};
use tower_layer::Layer;

fn main() {
    hyperphp_tower::run_zygote_if_needed(); // first: the workers come from this binary
    hyperphp_tower::block_php_timers(); // before any thread starts

    let pool = Pool::builder().workers(8).start_process().unwrap();
    let php = PhpLayer::new(pool.clone(), FrontController::new("public", "index.php").with_static_files())
        .layer(tower_http::services::ServeDir::new("public"));
    // axum: Router::new().route(...).fallback_service(php)
}
```

- One pool per process: PHP has one engine per process.
- With worker processes, the binary calls `run_zygote_if_needed()` at the start of `main`: the
  zygote is the binary started again. The pool fails to start otherwise.
- The PHP timers (`max_execution_time`) are signals: `block_php_timers()` before any thread starts.
- With worker processes, the pool relays the requests through its own IO threads. The threads of
  a server that each run a tokio `LocalSet`, as the binary's HTTP threads, can attach to the pool
  (`attached_threads`, `attach_current_thread()`) and queue their requests themselves: one hop
  less, 13 to 20 % more requests per second on a small script.
- A `ResolveScript`, or a closure, chooses the script of a request and fills `$_SERVER`: the
  client address comes from it, as axum's `ConnectInfo` gives it.
- What goes wrong on the PHP side becomes a response: 503 when no worker is free within the queue
  timeout, 500 when the worker dies, 400 when the request body cannot be read.

`crates/hyperphp-tower/examples/axum.rs` serves a Rust route, static files and a PHP front
controller: `cargo run -p hyperphp-tower --example axum`.

## Benchmarks

`bench/` compares hyperphp with nginx + php-fpm and FrankenPHP, on small scripts and on a Symfony
application, in classic and worker mode. See [bench/README.md](bench/README.md) for the results
and how to run them.

## Tests

`cargo test` runs the unit tests, `tests/server.rs` and the tests of the layer
(`crates/hyperphp-tower/tests/layer.rs`). `tests/server.rs` starts the binary on
`tests/fixtures/root` in each mode it has. Run it against an NTS PHP, and against a ZTS PHP with
`--features threads`.
