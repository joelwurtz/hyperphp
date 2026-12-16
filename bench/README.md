# Benchmarks

Two benchmarks compare hyperphp with nginx + php-fpm and FrankenPHP, each in its classic and its
worker mode:

- `micro.sh`: small scripts (`micro/`), what a server costs around PHP.
- `symfony.sh`: a Symfony 8.2 application in production mode (`symfony/`): a `Response`, a JSON
  API and a Twig page.

Each server runs alone on `SERVER_CPUS` (0-11), [oha](https://github.com/hatoo/oha) loads it from
`CLIENT_CPUS` (12-15). Every server gets `WORKERS` PHP workers (16).

## Setup

```sh
# hyperphp linked to the PHP of php-fpm (`process` mode), in target/release
cargo build --release
# hyperphp linked to a ZTS PHP (`threads` mode), in target/zts/release
PHP_CONFIG=/opt/php-zts/bin/php-config CARGO_TARGET_DIR=target/zts \
RUSTFLAGS="-L /opt/php-zts/lib -C link-arg=-Wl,-rpath,/opt/php-zts/lib" \
cargo build --release

# FrankenPHP (static build), the static file of micro/, the Symfony application
bench/setup.sh
```

It needs `nginx`, `php-fpm`, `composer`, `oha`, `curl` and `taskset`.

## Run

```sh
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
| `HYPERPHP_THREADS`, `HYPERPHP_PROCESS`, `FRANKENPHP` | the paths above |
| `HYPERPHP_ARGS` | more hyperphp options, as `-d opcache.jit=tracing` |

The results go to `bench/.run/*.csv`, the logs of the servers to `bench/.run/logs/`.

Before comparing numbers, compare the PHP of the servers (`RUNTIME=1`): version, ZTS, php.ini,
opcache, JIT, extensions. php-fpm and `hyperphp-process` run the same PHP with the same php.ini.
FrankenPHP runs the PHP of its static build.

## Results

16 cores (12 for the server), PHP 8.5.13 (FrankenPHP 1.14.1: PHP 8.6.0), opcache on, JIT off, no
preload, 16 workers. Requests per second, p99 latency in brackets.

The `hyperphp process` columns of the Symfony and Micro tables are those of an earlier design of `process`
mode (one queue in the master, a socket per worker): see [the queue of `process`
mode](#the-queue-of-process-mode) for the current one.

### Symfony

| Route, concurrency | nginx + FPM | FrankenPHP | FrankenPHP worker | hyperphp threads | hyperphp process | hyperphp threads worker | hyperphp process worker |
|---|---|---|---|---|---|---|---|
| `/hello`, 16 | 15 645 | 13 560 | 32 856 | 14 206 | 14 941 | 48 904 | 41 681 |
| `/hello`, 128 | 16 219 (9.7 ms) | 15 085 (20 ms) | 34 279 (11 ms) | 15 301 | 16 634 | 68 606 (5.3 ms) | 57 651 (4.4 ms) |
| `/api/products`, 16 | 13 718 | 11 967 | 25 731 | 12 834 | 12 966 | 36 863 | 30 817 |
| `/api/products`, 128 | 14 142 | 13 256 | 27 198 (13 ms) | 14 165 | 14 764 | 48 689 (6.2 ms) | 40 247 (5.8 ms) |
| `/products` (Twig), 16 | 7 158 | 6 661 | 10 730 | 6 476 | 6 539 | 11 117 | 11 588 |
| `/products` (Twig), 128 | 7 293 (22 ms) | 6 998 (26 ms) | 11 732 (20 ms) | 6 978 | 7 429 | 12 394 (15 ms) | 12 701 (13 ms) |

Without a worker, booting the Symfony kernel on each request costs more than any server. In
worker mode, hyperphp serves about twice the requests of FrankenPHP on the light routes. Twig
rendering dominates the page: there the servers are close.

24 workers instead of 16 change nothing (±5 %): these routes only use the CPU, which 16 workers
already fill.

With the JIT (`HYPERPHP_ARGS="-d opcache.jit=tracing -d opcache.jit_buffer_size=128M"`), hyperphp
threads worker only:

| Route, concurrency | JIT off | JIT on |
|---|---|---|
| `/hello`, 16 | 48 904 | 54 788 (+12 %) |
| `/hello`, 128 | 68 606 (5.3 ms) | 81 158 (4.6 ms), +18 % |
| `/api/products`, 16 | 36 863 | 41 959 (+14 %) |
| `/api/products`, 128 | 48 689 (6.2 ms) | 56 623 (5.7 ms), +16 % |
| `/products` (Twig), 16 | 11 117 | 15 954 (+44 %) |
| `/products` (Twig), 128 | 12 394 (15 ms) | 17 344 (11 ms), +40 % |

### Micro

| Script, concurrency | nginx + FPM | FrankenPHP | FrankenPHP worker | hyperphp threads | hyperphp threads worker | hyperphp process | hyperphp process worker |
|---|---|---|---|---|---|---|---|
| `hello.php`, 16 | 79 534 | 55 067 | 68 394 | 123 272 | 167 909 | 86 830 | 106 883 |
| `hello.php`, 128 | 85 140 | 58 520 | 74 229 | 203 493 | 222 132 | 158 539 | 206 401 |
| `json.php`, 128 | 40 253 | 33 981 | 39 237 | 75 233 | 86 557 | 63 733 | 71 490 |
| `static.txt` (100 KB), 128 | 76 662 | 39 016 | 38 057 | 42 177 | 40 817 | 42 337 | 40 218 |
| `sleep.php` (10 ms), 256 | 1 576 | 1 603 | 1 607 | 1 585 | 1 588 | 1 580 | 1 583 |

`sleep.php` checks that every client gets served: 16 workers serve at most 1 600 requests of
10 ms per second, so 256 clients wait 256 / 1 600 = 160 ms (Little's law). Every server is at
162 ms (p50).

### The queue of `process` mode

The current `process` mode (16 workers, 4 HTTP threads), against two other designs measured the
same day: the earlier one (one queue in the master, a socket per worker) and a queue on a Linux
`SOCK_SEQPACKET` socket that every worker reads, with a reply socket per HTTP thread.

| Route, concurrency | current | `SOCK_SEQPACKET` | earlier | current, worker | `SOCK_SEQPACKET`, worker | earlier, worker |
|---|---|---|---|---|---|---|
| `hello.php`, 16 | 140 815 | 136 442 | 113 537 | 170 964 | 162 025 | 137 092 |
| `hello.php`, 128 | 210 311 | 186 378 | 153 968 | 222 067 | 200 117 | 179 044 |
| `json.php`, 128 | 76 450 | 71 861 | 63 913 | 83 849 | 79 184 | 72 699 |
| `sleep.php` (10 ms), 256, p99 | 162 ms | 162 ms | 217 ms | 163 ms | 162 ms | 213 ms |
| Symfony `/hello`, 128 | 18 192 | 18 289 | 17 125 | 69 755 | 65 200 | 58 166 |
| Symfony `/api/products`, 128 | 16 286 | 16 407 | 15 295 | 49 098 | 47 574 | 42 490 |
| Symfony `/products` (Twig), 128 | 8 034 | 7 992 | 7 864 | 14 520 | 14 746 | 13 868 |
