# Benchmarks

hyperphp against nginx + php-fpm and FrankenPHP, on the same PHP (8.6.0):

- `symfony.sh`: a Symfony 8.2 application in production mode (`symfony/`): a `Response`, a JSON
  API and a Twig page.
- `micro.sh`: small scripts and a static file (`micro/`): what the server itself costs.

## Results

Requests per second, 128 clients at once, 16 PHP workers. The server runs on 12 cores, the load
tool ([oha](https://github.com/hatoo/oha)) on 4 others. PHP 8.6.0 everywhere, without a php.ini:
opcache on, JIT off.

| | nginx + php-fpm | FrankenPHP | FrankenPHP worker | hyperphp process | hyperphp process worker | hyperphp threads | hyperphp threads worker |
|---|---|---|---|---|---|---|---|
| Symfony `/hello` | 18 033 | 16 143 | 33 505 | 17 812 | 71 885 | 16 573 | **76 389** |
| Symfony `/api/products` (JSON) | 15 296 | 14 224 | 29 120 | 16 187 | 49 559 | 15 604 | **54 156** |
| Symfony `/products` (Twig) | 8 239 | 7 587 | 12 822 | 8 075 | **14 451** | 7 561 | 14 040 |
| `hello.php` | 96 678 | 58 018 | 75 606 | 212 841 | 236 367 | 217 429 | **251 594** |
| `json.php` | 46 266 | 34 386 | 41 729 | 79 053 | 88 055 | 82 759 | **97 784** |
| `static.txt` (100 KB) | **136 318** | 42 004 | 46 166 | 106 619 | 106 428 | 106 184 | 105 041 |

How to read it:

- **Worker mode** keeps the application in memory between two requests. On Symfony, hyperphp
  then serves about twice the requests of FrankenPHP in worker mode. On the Twig page, rendering
  takes most of the time, so the servers are closer.
- **Without a worker**, Symfony boots on every request, and that costs more than any server: the
  three are close.
- **process** (NTS PHP, one process per worker) and **threads** (ZTS PHP, one thread per worker)
  are about 10 % apart at most.
- **Static files**: nginx stays ahead. It sends them with `sendfile` (the kernel copies the file
  to the socket). hyperphp reads them itself, which works the same with HTTP/2.

Every server serves all its clients: with a script that sleeps 10 ms (`sleep.php`, 256 clients),
each one answers about 1 600 requests per second, the most 16 workers can do.

## Setup

PHP 8.6.0 with its embed SAPI, built twice: NTS (with php-fpm) and ZTS.

```sh
# in the php-8.6.0 sources, once with --prefix=/opt/php86-nts --enable-fpm,
# once with --prefix=/opt/php86-zts --enable-zts
./configure --prefix=... --disable-all --enable-embed=shared --disable-cgi --disable-phpdbg \
  --enable-ctype --with-iconv --enable-mbstring --disable-mbregex --enable-intl \
  --enable-tokenizer --enable-session --enable-filter --enable-dom --enable-xml \
  --enable-simplexml --with-libxml --enable-posix --enable-pcntl
make -j && make install

# hyperphp linked to each: worker processes with the NTS PHP, PHP threads with the ZTS one
PHP_CONFIG=/opt/php86-nts/bin/php-config CARGO_TARGET_DIR=target/php86-nts \
RUSTFLAGS="-C link-arg=-Wl,-rpath,/opt/php86-nts/lib" cargo build --release
PHP_CONFIG=/opt/php86-zts/bin/php-config CARGO_TARGET_DIR=target/php86-zts \
RUSTFLAGS="-C link-arg=-Wl,-rpath,/opt/php86-zts/lib" cargo build --release --features threads

# FrankenPHP (its static build has PHP 8.6.0), the static file of micro/, the Symfony application
bench/setup.sh
```

It needs `nginx`, `composer`, `oha`, `curl` and `taskset`.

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
| `SERVER_CPUS`, `CLIENT_CPUS` | `0-11`, `12-15` |
| `PHP_FPM` | `php-fpm` |
| `HYPERPHP_THREADS`, `HYPERPHP_PROCESS`, `FRANKENPHP` | `target/zts/release/hyperphp`, `target/release/hyperphp`, `bench/.run/bin/frankenphp` |
| `HYPERPHP_ARGS` | more hyperphp options, as `-d opcache.jit=tracing` |

The results go to `bench/.run/*.csv`, the logs of the servers to `bench/.run/logs/`.

Before comparing numbers, check with `RUNTIME=1` that every server runs the same PHP: version,
php.ini, opcache, JIT.
