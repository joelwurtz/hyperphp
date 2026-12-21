#!/usr/bin/env bash
# Usage: bench/symfony.sh
# A Symfony application in production mode. See bench/README.md.

# The server, MariaDB (DB_CPUS, see db.sh) and oha each on their own physical cores.
DEFAULT_SERVER_CPUS=0-3,8-11
DEFAULT_CLIENT_CPUS=6-7,14-15
source "$(dirname "$0")/lib.sh"
source "$BENCH/db.sh"

APP_ROOT=$BENCH/symfony/public
HP_WORKER=hyperphp.php
SW_SERVER=swoole.php
FP_WORKER=$BENCH/symfony/public/index.php
FP_WORKER_MATCH=
CHECK_ROUTE=/hello
RUNTIME_ROUTE=/runtime
SCENARIOS=${SCENARIOS:-/hello:16 /hello:128 /api/products:16 /api/products:128 /products:16 /products:128 /db/product/1234:16 /db/product/1234:128 /db/products:16 /db/products:128}
SMOKE_ROUTES='/hello /api/products?page=2 /products /db/product/1234 /db/products /missing'

[ -d "$BENCH/symfony/vendor" ] || { echo "run bench/setup.sh first" >&2; exit 1; }

start_db || exit 1
main symfony
