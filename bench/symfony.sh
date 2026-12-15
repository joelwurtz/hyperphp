#!/usr/bin/env bash
# Usage: bench/symfony.sh
# A Symfony application in production mode. See bench/README.md.

source "$(dirname "$0")/lib.sh"

APP_ROOT=$BENCH/symfony/public
HP_WORKER=hyperphp.php
FP_WORKER=$BENCH/symfony/public/index.php
FP_WORKER_MATCH=
CHECK_ROUTE=/hello
RUNTIME_ROUTE=/runtime
SCENARIOS=${SCENARIOS:-/hello:16 /hello:128 /api/products:16 /api/products:128 /products:16 /products:128}
SMOKE_ROUTES='/hello /api/products?page=2 /products /missing'

[ -d "$BENCH/symfony/vendor" ] || { echo "run bench/setup.sh first" >&2; exit 1; }

main symfony
