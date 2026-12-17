#!/usr/bin/env bash
# Starts Owlee, then the rest once .env has the token of its telemetry source.
set -euo pipefail
cd "$(dirname "$0")"

[ -x ../../dist/hyperphp-linux-x86_64 ] || { echo "build the static binary first: ./build-static.sh" >&2; exit 1; }
[ -d ../../bench/symfony/vendor ] || { echo "install the Symfony application first: composer install in bench/symfony" >&2; exit 1; }

touch .env
grep -q '^OWLEE_APP_KEY=' .env || echo "OWLEE_APP_KEY=$(openssl rand -base64 32)" >> .env
export UID GID=$(id -g)

if ! grep -q '^OWLEE_TOKEN=.' .env; then
  export OWLEE_TOKEN=unset
  docker compose up -d owlee
  sleep 2
  echo
  docker compose logs owlee 2>&1 | grep -o 'http://localhost:8080/setup?token=[^ ]*' | tail -1 || true
  cat <<'HELP'

1. Open the setup URL above (or http://localhost:8080 if the owner exists) and create the owner.
2. Create a project, then a telemetry source in it: Owlee shows its token once.
3. Add it to examples/traces/.env: OWLEE_TOKEN=<token>
4. Run ./start.sh again.
HELP
  exit 0
fi

docker compose up -d --build
echo "Symfony on http://127.0.0.1:8000 (/hello, /products, /db/product/1234, /db/products), traces on http://localhost:8080"
