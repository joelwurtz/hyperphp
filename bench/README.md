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
| Symfony `/hello` | 11 922 | 11 181 | 31 113 | 11 583 | 48 959 | 11 555 | **51 181** |
| Symfony `/api/products` (JSON) | 10 254 | 9 699 | 23 729 | 10 200 | 33 074 | 10 231 | **35 206** |
| Symfony `/products` (Twig) | 5 081 | 4 701 | 8 063 | 4 841 | **8 700** | 4 698 | 8 461 |
| Symfony + MariaDB: one product | 5 526 | 5 637 | 20 416 | 4 801 | 21 045 | 5 206 | **24 730** |
| Symfony + MariaDB: a page of products | 3 030 | 3 109 | **6 024** | 2 762 | 5 712 | 2 802 | 5 526 |
| `hello.php` | 100 575 | 77 189 | 141 363 | 206 965 | 230 749 | 203 679 | **233 849** |
| `json.php` | 43 602 | 45 655 | 63 672 | 73 549 | 80 360 | 75 878 | **86 309** |
| `static.txt` (100 KB) | **115 563** | 58 904 | 62 954 | 57 402 | 56 088 | 56 887 | 58 644 |

How to read it:

- **Worker mode** keeps the application in memory between two requests. On Symfony, hyperphp
  then serves 1.5 to 1.6 times the requests of FrankenPHP in worker mode. On the Twig page,
  rendering takes most of the time, so the servers are closer.
- **With a database**, worker mode also keeps the connection: about 4 times the requests for one
  product. On the page of products, Doctrine and Twig take most of the time, and MariaDB is almost
  busy too: the three servers in worker mode are within the noise of each other (about 10 %
  between two runs).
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

The results go to `bench/.run/*.csv`, the logs of the servers to `bench/.run/logs/`.

Before comparing numbers, check with `RUNTIME=1` that every server runs the same PHP: version,
php.ini, opcache, JIT.
