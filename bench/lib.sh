# Sourced by micro.sh and symfony.sh, which set:
#   APP_ROOT        document root of the application
#   HP_WORKER       worker script of hyperphp, relative to APP_ROOT
#   FP_WORKER       worker script of FrankenPHP, absolute
#   FP_WORKER_MATCH requests FrankenPHP sends to its worker (empty: the front controller ones)
#   SW_SERVER       Swoole server script, relative to APP_ROOT
#   CHECK_ROUTE     a route that answers 200 once the server is up
#   SCENARIOS       "route:concurrency" pairs
#   SMOKE_ROUTES    routes compared between the servers in smoke mode
#
#   SERVER_CPUS, CLIENT_CPUS defaults of the script, whole physical cores (CPU n and n+8 are one)
#
# Each server runs alone on SERVER_CPUS, oha on CLIENT_CPUS, with WORKERS PHP workers.

set -uo pipefail

BENCH=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
REPO=$(dirname "$BENCH")
RUN=$BENCH/.run

DURATION=${DURATION:-10s}
WARMUP=${WARMUP:-2s}
WORKERS=${WORKERS:-16}
SERVER_CPUS=${SERVER_CPUS:-$DEFAULT_SERVER_CPUS}
CLIENT_CPUS=${CLIENT_CPUS:-$DEFAULT_CLIENT_CPUS}
NGINX_WORKERS=${NGINX_WORKERS:-16}
PORT=${PORT:-18300}

# hyperphp linked to a ZTS PHP for `threads` mode, and to the PHP of php-fpm for `process` mode.
HYPERPHP_THREADS=${HYPERPHP_THREADS:-$REPO/target/zts/release/hyperphp}
HYPERPHP_PROCESS=${HYPERPHP_PROCESS:-$REPO/target/release/hyperphp}
FRANKENPHP=${FRANKENPHP:-$RUN/bin/frankenphp}
PHP_FPM=${PHP_FPM:-php-fpm}
# The PHP CLI that runs Swoole, and its extension when it is not in that PHP's php.ini.
SWOOLE_PHP=${SWOOLE_PHP:-php}
SWOOLE_EXT=${SWOOLE_EXT:-}
# The Go runtime of FrankenPHP: by default it leaves the server CPUs about 15 % idle. Two Go
# threads per CPU and a less frequent GC keep them busy (+15 to +30 % requests).
FRANKENPHP_ENV=${FRANKENPHP_ENV:-GOMAXPROCS=$((2 * $(taskset -c "$SERVER_CPUS" nproc))) GOGC=400}
read -r -a FRANKENPHP_ENV <<< "$FRANKENPHP_ENV"
# More hyperphp options, as `-d opcache.jit=tracing`.
read -r -a HYPERPHP_ARGS <<< "${HYPERPHP_ARGS:-}"
# COMPRESS=1: every server compresses its responses, and the client accepts brotli and gzip.
COMPRESS=${COMPRESS:-}
if [ -n "$COMPRESS" ]; then
  HYPERPHP_ARGS+=(--compress)
  NGINX_GZIP="gzip on; gzip_comp_level 1; gzip_types application/json text/plain;"
  CADDY_ENCODE="encode zstd br gzip"
else
  NGINX_GZIP=""
  CADDY_ENCODE=""
fi
NGINX_CONF_DIR=${NGINX_CONF_DIR:-/etc/nginx}

SERVERS=${SERVERS:-nginx-fpm frankenphp frankenphp-worker hyperphp-threads hyperphp-threads-worker hyperphp-process hyperphp-process-worker}

mkdir -p "$RUN/logs" "$RUN/nginx"

write_configs() {
  cat > "$RUN/php-fpm.conf" <<EOF
[global]
pid = $RUN/php-fpm.pid
error_log = $RUN/logs/php-fpm.log
daemonize = no

[www]
listen = $RUN/php-fpm.sock
pm = static
pm.max_children = $WORKERS
EOF

  cat > "$RUN/nginx.conf" <<EOF
worker_processes $NGINX_WORKERS;
pid $RUN/nginx.pid;
error_log $RUN/logs/nginx-error.log;
events { worker_connections 4096; }
http {
    access_log off;
    include $NGINX_CONF_DIR/mime.types;
    $NGINX_GZIP
    client_body_temp_path $RUN/nginx/body;
    fastcgi_temp_path $RUN/nginx/fastcgi;
    proxy_temp_path $RUN/nginx/proxy;
    uwsgi_temp_path $RUN/nginx/uwsgi;
    scgi_temp_path $RUN/nginx/scgi;
    server {
        listen 127.0.0.1:$PORT;
        root $APP_ROOT;
        location / { try_files \$uri /index.php\$is_args\$args; }
        location ~ \.php$ {
            include $NGINX_CONF_DIR/fastcgi_params;
            fastcgi_param SCRIPT_FILENAME \$document_root\$fastcgi_script_name;
            fastcgi_pass unix:$RUN/php-fpm.sock;
        }
    }
}
EOF

  cat > "$RUN/Caddyfile" <<EOF
{
	auto_https off
	admin off
	frankenphp {
		num_threads $WORKERS
		max_threads $WORKERS
	}
}

http://127.0.0.1:$PORT {
	root * $APP_ROOT
	$CADDY_ENCODE
	php_server
}
EOF

  # FrankenPHP wants a regular thread besides the worker threads.
  cat > "$RUN/Caddyfile.worker" <<EOF
{
	auto_https off
	admin off
	frankenphp {
		num_threads 1
		max_threads $((WORKERS + 1))
	}
}

http://127.0.0.1:$PORT {
	root * $APP_ROOT
	$CADDY_ENCODE
	php_server {
		worker {
			file $FP_WORKER
			num $WORKERS
			${FP_WORKER_MATCH:+match $FP_WORKER_MATCH}
		}
	}
}
EOF
}

port_in_use() {
  ss -ltn | grep -qE "127.0.0.1:$PORT |\*:$PORT |:::$PORT "
}

start_server() {
  local server=$1
  # FrankenPHP listens with SO_REUSEPORT: a server left running would silently share the port.
  if port_in_use; then
    echo "port $PORT is in use, not starting $server" >&2
    return 1
  fi

  local log=$RUN/logs/$server.log
  local cpus=(taskset -c "$SERVER_CPUS")
  case "$server" in
    nginx-fpm)
      "${cpus[@]}" "$PHP_FPM" -y "$RUN/php-fpm.conf" > "$log" 2>&1 &
      "${cpus[@]}" nginx -c "$RUN/nginx.conf" -p "$RUN/nginx" -g 'daemon off;' >> "$log" 2>&1 & ;;
    frankenphp)
      "${cpus[@]}" env "${FRANKENPHP_ENV[@]}" "$FRANKENPHP" run --config "$RUN/Caddyfile" --adapter caddyfile > "$log" 2>&1 & ;;
    frankenphp-worker)
      "${cpus[@]}" env "${FRANKENPHP_ENV[@]}" "$FRANKENPHP" run --config "$RUN/Caddyfile.worker" --adapter caddyfile > "$log" 2>&1 & ;;
    hyperphp-threads)
      "${cpus[@]}" "$HYPERPHP_THREADS" "$APP_ROOT" -l "127.0.0.1:$PORT" --mode threads -w "$WORKERS" --io-threads 4 "${HYPERPHP_ARGS[@]}" > "$log" 2>&1 & ;;
    hyperphp-threads-worker)
      "${cpus[@]}" "$HYPERPHP_THREADS" "$APP_ROOT" -l "127.0.0.1:$PORT" --mode threads -w "$WORKERS" --io-threads 4 --worker "$HP_WORKER" "${HYPERPHP_ARGS[@]}" > "$log" 2>&1 & ;;
    hyperphp-process)
      "${cpus[@]}" "$HYPERPHP_PROCESS" "$APP_ROOT" -l "127.0.0.1:$PORT" --mode process -w "$WORKERS" --io-threads 4 "${HYPERPHP_ARGS[@]}" > "$log" 2>&1 & ;;
    hyperphp-process-worker)
      "${cpus[@]}" "$HYPERPHP_PROCESS" "$APP_ROOT" -l "127.0.0.1:$PORT" --mode process -w "$WORKERS" --io-threads 4 --worker "$HP_WORKER" "${HYPERPHP_ARGS[@]}" > "$log" 2>&1 & ;;
    swoole|swoole-hook|swoole-process|swoole-process-hook)
      # The CLI SAPI leaves opcache off unless opcache.enable_cli is set.
      local mode=base hook=0
      [[ $server == *-process* ]] && mode=process
      [[ $server == *-hook ]] && hook=1
      "${cpus[@]}" env PORT="$PORT" WORKERS="$WORKERS" PID_FILE="$RUN/swoole.pid" SWOOLE_MODE=$mode SWOOLE_HOOK=$hook \
        "$SWOOLE_PHP" -n ${SWOOLE_EXT:+-d extension="$SWOOLE_EXT"} -d opcache.enable_cli=1 "$APP_ROOT/$SW_SERVER" > "$log" 2>&1 & ;;
    *)
      echo "unknown server $server" >&2
      return 1 ;;
  esac

  for _ in $(seq 100); do
    curl -sf -o /dev/null "http://127.0.0.1:$PORT$CHECK_ROUTE" && return 0
    sleep 0.1
  done
  echo "$server did not start, see $log" >&2
  stop_server
  return 1
}

stop_server() {
  # The kernel cuts process names to 15 characters: `frankenphp-linux-x86_64-gnu` is `frankenphp-linu`.
  [ -f "$RUN/swoole.pid" ] && { kill "$(cat "$RUN/swoole.pid")" 2> /dev/null; rm -f "$RUN/swoole.pid"; }
  pkill -x frankenphp-linu; pkill -x frankenphp; pkill -x hyperphp; pkill -x nginx; pkill -x php-fpm
  for _ in $(seq 100); do
    port_in_use || return 0
    sleep 0.1
  done
  echo "port $PORT still in use after the stop" >&2
  return 1
}

measure() {
  local server=$1 route=$2 concurrency=$3
  local url="http://127.0.0.1:$PORT$route"
  local client=(taskset -c "$CLIENT_CPUS" oha --no-tui -c "$concurrency")
  [ -n "$COMPRESS" ] && client+=(-H "Accept-Encoding: ${ACCEPT_ENCODING:-br, gzip}")

  "${client[@]}" -z "$WARMUP" --output-format quiet "$url" > /dev/null 2>&1
  "${client[@]}" -z "$DURATION" --output-format json "$url" | python3 -I -c '
import json, sys
d = json.load(sys.stdin)
s, p = d["summary"], d["latencyPercentiles"]
ms = lambda v: "%.3f" % (v * 1000) if v is not None else "-"
non_200 = sum(n for code, n in d["statusCodeDistribution"].items() if code != "200")
print("%s,%s,%s,%.0f,%s,%s,%d" % (*sys.argv[1:4], s["requestsPerSec"], ms(p["p50"]), ms(p["p99"]), non_200))
' "$server" "$route" "$concurrency"
}

# Modes: the benchmark (default), SMOKE=1 compares the responses of the servers, RUNTIME=1 shows
# what PHP each server runs with.
main() {
  local name=$1
  local results=${RESULTS:-$RUN/$name-$(date +%Y%m%d-%H%M%S).csv}

  command -v oha > /dev/null || { echo "oha is needed" >&2; return 1; }
  write_configs
  stop_server || return 1

  [ -z "${SMOKE:-}${RUNTIME:-}" ] && echo "server,route,concurrency,rps,p50_ms,p99_ms,non_200" | tee "$results"

  for server in $SERVERS; do
    start_server "$server" || continue

    if [ -n "${RUNTIME:-}" ]; then
      printf '%-24s %s\n' "$server" "$(curl -s "http://127.0.0.1:$PORT$RUNTIME_ROUTE")"
    elif [ -n "${SMOKE:-}" ]; then
      for route in $SMOKE_ROUTES; do
        local status sum
        status=$(curl -s -o "$RUN/smoke.out" -w '%{http_code}' "http://127.0.0.1:$PORT$route")
        sum=$(md5sum < "$RUN/smoke.out" | cut -c1-12)
        printf '%-24s %-28s %s %s\n' "$server" "$route" "$status" "$sum"
      done
    else
      for scenario in $SCENARIOS; do
        measure "$server" "${scenario%:*}" "${scenario##*:}" | tee -a "$results"
      done
    fi

    stop_server || return 1
  done

  [ -z "${SMOKE:-}${RUNTIME:-}" ] && echo "results: $results" >&2
  return 0
}
