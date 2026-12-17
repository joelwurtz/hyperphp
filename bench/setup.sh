#!/usr/bin/env bash
# Usage: bench/setup.sh
# Downloads FrankenPHP, writes the static file of the micro benchmark and installs the Symfony
# application in production mode, with its MariaDB in Docker. Build hyperphp first (see
# bench/README.md). PHP_CLI: a PHP with pdo_mysql for the console of Symfony.
set -euo pipefail

BENCH=$(cd "$(dirname "$0")" && pwd)
PHP_CLI=${PHP_CLI:-php}
source "$BENCH/db.sh"
FRANKENPHP_VERSION=${FRANKENPHP_VERSION:-v1.14.1}

mkdir -p "$BENCH/.run/bin"
if [ ! -x "$BENCH/.run/bin/frankenphp" ]; then
  curl -fsSL -o "$BENCH/.run/bin/frankenphp" \
    "https://github.com/php/frankenphp/releases/download/$FRANKENPHP_VERSION/frankenphp-linux-x86_64-gnu"
  chmod +x "$BENCH/.run/bin/frankenphp"
fi

# 100 KB, not compressible.
[ -f "$BENCH/micro/static.txt" ] || head -c 75000 /dev/urandom | base64 > "$BENCH/micro/static.txt"

cd "$BENCH/symfony"
printf 'APP_ENV=prod\nAPP_DEBUG=0\n' > .env.local
composer install --no-interaction --no-progress --classmap-authoritative
composer dump-env prod
rm -rf var/cache
"$PHP_CLI" bin/console cache:warmup
start_db
"$PHP_CLI" bin/console app:seed
