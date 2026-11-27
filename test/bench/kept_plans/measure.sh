#!/usr/bin/env bash
# #300: the memory one backend's kept plans take after one insert, update and
# delete in each of N single-table TVIEWs. Prints, per N, the plans the backend prepared and the
# memory of its plan contexts (pg_backend_memory_contexts: CachedPlan*, SPI Plan)
# and of all its contexts.
#
# Usage: ./measure.sh [N ...]   (default 100 1000; honors PGHOST/PGPORT/PGUSER)
# Environment: DB (bench_kept_plans).
set -euo pipefail
db="${DB:-bench_kept_plans}"
sizes=("$@")
[[ $# -gt 0 ]] || sizes=(100 1000)

for n in "${sizes[@]}"; do
  psql -X -q -d postgres -c "SET client_min_messages = warning" \
    -c "DROP DATABASE IF EXISTS $db" -c "CREATE DATABASE $db" >/dev/null
  psql -X -q -v ON_ERROR_STOP=1 -d "$db" >/dev/null <<SQL
SET client_min_messages = warning;
CREATE EXTENSION jsonb_delta;
CREATE EXTENSION pg_tviews;
DO \$\$ BEGIN
  FOR i IN 1..$n LOOP
    EXECUTE format('CREATE TABLE tb_e%s (pk_e%s int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(), name text)', i, i);
    EXECUTE format('INSERT INTO tb_e%s (pk_e%s, name) VALUES (1, %L)', i, i, 'n');
  END LOOP;
END \$\$;
SELECT count(tviews.pg_tviews_create(format('tv_e%s', i),
         format('SELECT pk_e%s, id, jsonb_build_object(''name'', name) AS data FROM tb_e%s', i, i)))
FROM generate_series(1, $n) i;
SQL
  psql -X -q -At -v ON_ERROR_STOP=1 -d "$db" <<SQL
SET client_min_messages = warning;
DO \$\$ BEGIN
  FOR i IN 1..$n LOOP
    EXECUTE format('INSERT INTO tb_e%s (pk_e%s, name) VALUES (2, ''m'')', i, i);
    EXECUTE format('UPDATE tb_e%s SET name = name || ''.'' WHERE pk_e%s = 1', i, i);
    EXECUTE format('DELETE FROM tb_e%s WHERE pk_e%s = 2', i, i);
  END LOOP;
END \$\$;
SELECT format('N=%s plans_prepared=%s kept=%s kept_bytes=%s MB plan_contexts=%s MB (%s contexts) all=%s MB',
       $n, tviews.pg_tviews_show_queue()->>'plans_prepared',
       tviews.pg_tviews_show_queue()->>'kept_plans',
       round((tviews.pg_tviews_show_queue()->>'kept_plan_bytes')::numeric / 1048576.0, 1),
       round(sum(total_bytes) FILTER (WHERE name LIKE 'CachedPlan%' OR name = 'SPI Plan') / 1048576.0, 1),
       count(*) FILTER (WHERE name LIKE 'CachedPlan%' OR name = 'SPI Plan'),
       round(sum(total_bytes) / 1048576.0, 1))
FROM pg_backend_memory_contexts;
SQL
done
psql -X -q -d postgres -c "DROP DATABASE IF EXISTS $db" >/dev/null
