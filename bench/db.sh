# Sourced by symfony.sh and setup.sh: the MariaDB of the Symfony application, in Docker, on
# DB_CPUS. It keeps running after the benchmark: `docker rm -f hyperphp-bench-db`.

DB_CPUS=${DB_CPUS:-4-5,12-13}

start_db() {
  if [ -z "$(docker ps -q -f name=^hyperphp-bench-db$)" ]; then
    docker rm -f hyperphp-bench-db > /dev/null 2>&1
    docker run -d --name hyperphp-bench-db --network host --cpuset-cpus "$DB_CPUS" \
      -v hyperphp-bench-db:/var/lib/mysql \
      -e MARIADB_ROOT_PASSWORD=root -e MARIADB_DATABASE=app -e MARIADB_USER=app -e MARIADB_PASSWORD=app \
      mariadb:11.8 --port=18306 --bind-address=127.0.0.1 --max-connections=1000 > /dev/null || return 1
  fi
  docker update --cpuset-cpus "$DB_CPUS" hyperphp-bench-db > /dev/null
  for _ in $(seq 60); do
    docker exec hyperphp-bench-db mariadb-admin -uapp -papp -h127.0.0.1 -P18306 ping > /dev/null 2>&1 && return 0
    sleep 1
  done
  echo "MariaDB did not start" >&2
  return 1
}
