#!/usr/bin/env bash
# Usage: bench/micro.sh
# Small PHP scripts: what the servers cost around PHP. See bench/README.md.

DEFAULT_SERVER_CPUS=0-5,8-13
DEFAULT_CLIENT_CPUS=6-7,14-15
source "$(dirname "$0")/lib.sh"

APP_ROOT=$BENCH/micro
HP_WORKER=worker/hyperphp.php
SW_SERVER=worker/swoole.php
FP_WORKER=$BENCH/micro/worker/frankenphp.php
FP_WORKER_MATCH='*.php'
CHECK_ROUTE=/hello.php
RUNTIME_ROUTE=/info.php
SCENARIOS=${SCENARIOS:-/hello.php:16 /hello.php:128 /json.php:16 /json.php:128 /static.txt:16 /static.txt:128 /sleep.php:256}
SMOKE_ROUTES='/hello.php /json.php /static.txt /sleep.php'

main micro
