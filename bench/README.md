# Benchmarks

hyperphp against nginx + php-fpm and FrankenPHP, on the same PHP (8.6.0):

- `symfony.sh`: a Symfony 8.2 application in production mode (`symfony/`): a `Response`, a JSON
  API, a Twig page, and two routes that read a MariaDB database with Doctrine ORM: one product
  by its id, and a page of 20 products with their category and the number of pages.
- `micro.sh`: small scripts and a static file (`micro/`): what the server itself costs.

## Results

Requests per second, 128 clients at once, 16 PHP workers, PHP 8.6.0 everywhere, without a
php.ini: opcache on, JIT off. The server, the database and the load tool
([oha](https://github.com/hatoo/oha)) each run on their own CPU cores: 4 cores for the server with
Symfony, 6 with the small scripts.

| | nginx + php-fpm | FrankenPHP | FrankenPHP worker | hyperphp process | hyperphp process worker | hyperphp threads | hyperphp threads worker |
|---|---|---|---|---|---|---|---|
| Symfony `/hello` | 11 791 | 11 138 | 30 400 | 11 757 | 49 053 | 11 573 | **49 094** |
| Symfony `/api/products` (JSON) | 10 192 | 9 597 | 23 324 | 10 540 | 33 501 | 10 276 | **34 072** |
| Symfony `/products` (Twig) | 5 064 | 4 676 | 7 958 | 5 003 | **8 826** | 4 721 | 8 357 |
| Symfony + MariaDB: one product | 5 526 | 5 475 | 19 862 | 5 508 | **24 382** | 5 253 | 24 144 |
| Symfony + MariaDB: a page of products | 3 080 | 3 017 | 5 998 | 3 041 | **6 440** | 2 874 | 6 122 |
| `hello.php` | 103 157 | 80 427 | 102 746 | 210 535 | 218 111 | 202 008 | **225 989** |
| `json.php` | 46 188 | 46 308 | 55 498 | 71 814 | 79 863 | 74 557 | **85 677** |
| `static.txt` (100 KB) | **137 088** | 61 389 | 64 975 | 56 795 | 57 754 | 61 152 | 59 919 |

How to read it:

- **Worker mode** keeps the application in memory between two requests. On Symfony, hyperphp
  then serves 1.4 to 1.6 times the requests of FrankenPHP in worker mode. On the Twig page,
  rendering takes most of the time, so the servers are closer.
- **With a database**, worker mode also keeps the connection: about 4 times the requests for one
  product. On the page of products, Doctrine and Twig take most of the time, and MariaDB is almost
  busy too: the three servers in worker mode are within about 10 % of each other, the noise
  between two runs.
- **Without a worker**, Symfony boots on every request, and that costs more than any server: the
  servers are close.
- **process** (NTS PHP, one process per worker) and **threads** (ZTS PHP, one thread per worker)
  are about 10 % apart at most.
- **Static files**: nginx stays ahead. It sends them with `sendfile` (the kernel copies the file
  to the socket). hyperphp reads them itself, which works the same with HTTP/2.
- **FrankenPHP** runs with two Go threads per CPU and a less frequent garbage collector
  (`FRANKENPHP_ENV`). With the Go defaults, it leaves its CPUs about 15 % idle and serves up to
  30 % fewer requests. Its official build is a bit faster than a build on the PHP of the others,
  and more threads do not help.

Every server serves all its clients: with a script that sleeps 10 ms (`sleep.php`, 256 clients),
each one answers about 1 600 requests per second, the most 16 workers can do.

### Compression

`COMPRESS=1` makes every server compress, and the client accept `br, gzip` (or `ACCEPT_ENCODING`):
hyperphp with `--compress` (brotli 1, gzip 1, its defaults), FrankenPHP with
`encode zstd br gzip`, nginx with `gzip_comp_level 1` (it has no brotli module here, it sends
gzip). `json.php` (12 KB of JSON), 128 clients, worker mode, in one session. These PHPs differ
from the table above (PHP 8.5.14 for php-fpm and hyperphp process, 8.5.13 ZTS for hyperphp
threads, 8.6.0 in FrankenPHP 1.14.1): compare each server with itself.

| `json.php`, requests per second | nginx + php-fpm | FrankenPHP worker | hyperphp process worker | hyperphp threads worker |
|---|---|---|---|---|
| no compression (12 336 bytes) | 42 648 | 51 542 | 73 228 | **78 921** |
| gzip (2 391 bytes for hyperphp) | 36 436 | 35 873 | **60 891** | 59 313 |
| brotli, gzip for nginx (1 542 bytes for hyperphp) | 36 088 | 17 465 | **49 296** | 47 425 |

- gzip costs hyperphp about 20 % of its requests, as nginx; brotli 1 about 35 %, for a body a
  third smaller than gzip's. FrankenPHP loses two thirds with brotli: Caddy's encoder runs at a
  higher quality.
- `http.compress: {brotli: 4, gzip: 6}` compresses more, for fewer requests: brotli 4 gives
  935 bytes and about 32 000 requests per second on this machine.
- The encoders are flate2 with zlib-rs, and the brotli crate: with miniz_oxide, gzip served
  37 000 requests per second.

## Setup

PHP 8.6.0 with its embed SAPI, built twice: NTS (with php-fpm) and ZTS.

```sh
# in the php-8.6.0 sources, once with --prefix=/opt/php86-nts --enable-fpm,
# once with --prefix=/opt/php86-zts --enable-zts
./configure --prefix=... --disable-all --enable-embed=shared --disable-cgi --disable-phpdbg \
  --enable-ctype --with-iconv --enable-mbstring --disable-mbregex --enable-intl \
  --enable-tokenizer --enable-session --enable-filter --enable-dom --enable-xml \
  --enable-simplexml --with-libxml --enable-posix --enable-pcntl --with-zlib --enable-soap \
  --enable-pdo --with-pdo-mysql=mysqlnd --enable-mysqlnd
make -j && make install

# hyperphp linked to each: worker processes with the NTS PHP, PHP threads with the ZTS one
PHP_CONFIG=/opt/php86-nts/bin/php-config CARGO_TARGET_DIR=target/php86-nts \
RUSTFLAGS="-C link-arg=-Wl,-rpath,/opt/php86-nts/lib" cargo build --release
PHP_CONFIG=/opt/php86-zts/bin/php-config CARGO_TARGET_DIR=target/php86-zts \
RUSTFLAGS="-C link-arg=-Wl,-rpath,/opt/php86-zts/lib" cargo build --release --features threads

# FrankenPHP (its static build has PHP 8.6.0), the static file of micro/, the Symfony application
# and its database
PHP_CLI=/opt/php86-nts/bin/php bench/setup.sh
```

It needs `nginx`, `composer`, `oha`, `curl`, `taskset` and `docker` (MariaDB 11.8).

## Run

```sh
export PHP_FPM=/opt/php86-nts/sbin/php-fpm \
  HYPERPHP_PROCESS=$PWD/target/php86-nts/release/hyperphp \
  HYPERPHP_THREADS=$PWD/target/php86-zts/release/hyperphp

bench/symfony.sh                                   # every server, every route
SMOKE=1 bench/symfony.sh                           # same responses everywhere?
RUNTIME=1 bench/symfony.sh                         # PHP version, php.ini, opcache of each server
SERVERS="nginx-fpm hyperphp-process" WORKERS=24 DURATION=30s bench/micro.sh
```

| Variable | Default |
| --- | --- |
| `SERVERS` | `nginx-fpm frankenphp frankenphp-worker hyperphp-threads hyperphp-threads-worker hyperphp-process hyperphp-process-worker` |
| `SCENARIOS` | `route:concurrency` pairs, see the scripts |
| `WORKERS`, `DURATION`, `WARMUP` | `16`, `10s`, `2s` |
| `SERVER_CPUS`, `CLIENT_CPUS` | Symfony: `0-3,8-11`, `6-7,14-15`. micro: `0-5,8-13`, `6-7,14-15` |
| `DB_CPUS` | `4-5,12-13` (MariaDB) |
| `FRANKENPHP_ENV` | `GOMAXPROCS=<2 per server CPU> GOGC=400` |
| `PHP_FPM` | `php-fpm` |
| `HYPERPHP_THREADS`, `HYPERPHP_PROCESS`, `FRANKENPHP` | `target/zts/release/hyperphp`, `target/release/hyperphp`, `bench/.run/bin/frankenphp` |
| `HYPERPHP_ARGS` | more hyperphp options, as `-d opcache.jit=tracing` |
| `SWOOLE_PHP`, `SWOOLE_EXT` | `php`, none: the PHP CLI of the Swoole servers, and the path of its extension when its php.ini does not load it |

`SERVERS` also takes the Swoole servers, not run by default: `swoole` (`SWOOLE_BASE`, each worker
accepts its connections), `swoole-process` (a master hands the requests to the workers), and
`swoole-hook`, `swoole-process-hook` with the blocking functions as coroutines. Their scripts
(`micro/worker/swoole.php`, `symfony/public/swoole.php`) serve the same routes.

The results go to `bench/.run/*.csv`, the logs of the servers to `bench/.run/logs/`.

Before comparing numbers, check with `RUNTIME=1` that every server runs the same PHP: version,
php.ini, opcache, JIT.
