# Traces and logs of a Symfony application in Owlee

hyperphp serves the Symfony application of the benchmarks (`bench/symfony`) in worker mode, with
`--trace` and `--export-logs`, and sends its traces and its logs to [Owlee](https://owlee.io). MariaDB holds its 10 000 products.

Needs the static binary (`./build-static.sh`), the application installed (`composer install` in
`bench/symfony`) and Docker. Ports 8000 (Symfony), 8080 (Owlee) and 18306 (MariaDB) on 127.0.0.1.

1. `./start.sh` starts Owlee and prints its setup URL.
2. Open it, at `localhost` and not `127.0.0.1` (another origin for Owlee), and create the owner.
   The URL works 30 minutes. For a new one:
   `docker compose stop owlee && docker compose run --rm --no-deps owlee setup-token rotate && docker compose up -d owlee`.
   Then create a project and a telemetry source in it. Owlee shows the token
   of the source once: add it to `.env`, `OWLEE_TOKEN=<token>`.
3. `./start.sh` again starts MariaDB, fills it, and starts hyperphp on http://127.0.0.1:8000.

Some traffic:

```sh
oha -z 30s -q 50 http://127.0.0.1:8000/products
oha -z 30s -q 50 'http://127.0.0.1:8000/db/products?page=2'
curl http://127.0.0.1:8000/db/product/1234
curl http://127.0.0.1:8000/db/product/99999   # a 404
```

The service `symfony` in Owlee has an operation per route (`GET products`, `GET db_product`...).
A trace shows the wait for a worker, the request in PHP, `HttpKernel::handle`, the SQL of each
query and the rendering of Twig.

The logs of Symfony (`SHELL_VERBOSITY=2`: from `info` on) belong to the trace of their request:
`Matched route "products".` for each, and a warning for a 404.

`docker compose down` stops everything, `docker compose down -v` deletes the data as well.
