#!/usr/bin/env bash
# TVIEWs over tables a logical replication subscription writes. The apply worker
# runs under session_replication_role = replica (triggers enabled for the origin,
# the default, do not fire) and fires row triggers only, never statement
# triggers: with pg_tviews' triggers enabled ALWAYS its commits fail on the
# unflushed queue and the subscription retries forever; enabled for the origin,
# the TVIEW goes silently stale. Neither may happen: creating a TVIEW over a
# subscribed table fails (0A000, naming the table), so does a subscription
# refresh that would subscribe a table a TVIEW reads, and CREATE SUBSCRIPTION of
# one marks the TVIEW invalid until it is repaired. A TVIEW on the publisher, its
# table published, replicates like any table.
#
# Runs a throwaway cluster (wal_level = logical, pg_tviews preloaded) with a
# publishing database without pg_tviews and a subscribing one with it
# (pg_tviews and jsonb_delta must be installed for $PGBIN).
#
#   PGBIN=/usr/lib/postgresql/18/bin test/replication/logical_subscriber.sh
#
# LOGICAL_PORT picks the port (default 5496).

set -euo pipefail
PGBIN="${PGBIN:?set PGBIN to the PostgreSQL bin directory}"
PORT="${LOGICAL_PORT:-5496}"
dir="$(mktemp -d)"
fail() { echo "FAIL: $*"; tail -30 "$dir/server.log" 2>/dev/null || true; exit 1; }
cleanup() {
    "$PGBIN/pg_ctl" -D "$dir/data" -m immediate stop >/dev/null 2>&1 || true
    rm -rf "$dir"
}
trap cleanup EXIT

"$PGBIN/initdb" -D "$dir/data" -U postgres -A trust >/dev/null
cat >> "$dir/data/postgresql.conf" <<CONF
shared_preload_libraries = 'pg_tviews'
wal_level = logical
port = $PORT
listen_addresses = ''
unix_socket_directories = '$dir'
CONF
"$PGBIN/pg_ctl" -D "$dir/data" -l "$dir/server.log" -w start >/dev/null || fail "start"
sql() { "$PGBIN/psql" -X -h "$dir" -p "$PORT" -U postgres -qAt -v ON_ERROR_STOP=1 "$@"; }

schema="CREATE TABLE tb_user (pk_user int PRIMARY KEY, id uuid NOT NULL, name text);
        CREATE TABLE tb_post (pk_post int PRIMARY KEY, id uuid NOT NULL,
                              fk_user int NOT NULL REFERENCES tb_user, title text);"
sql -d postgres -c "CREATE DATABASE pub" -c "CREATE DATABASE sub"
sql -d pub -c "$schema" -c "INSERT INTO tb_user VALUES (1, gen_random_uuid(), 'ada')" \
    -c "INSERT INTO tb_post VALUES (1, gen_random_uuid(), 1, 'p1')" \
    -c "CREATE PUBLICATION tviews_pub FOR TABLE tb_user, tb_post" \
    -c "SELECT pg_create_logical_replication_slot('tviews_sub', 'pgoutput')" >/dev/null
sql -d sub -c "$schema" -c "SET client_min_messages = warning" \
    -c "CREATE EXTENSION jsonb_delta" -c "CREATE EXTENSION pg_tviews" \
    -c "CREATE SUBSCRIPTION tviews_sub CONNECTION 'host=$dir port=$PORT dbname=pub user=postgres'
        PUBLICATION tviews_pub WITH (create_slot = false, slot_name = 'tviews_sub')" >/dev/null

# The initial copy.
for _ in $(seq 100); do
    [[ "$(sql -d sub -c "SELECT count(*) FROM pg_subscription_rel WHERE srsubstate <> 'r'")" == 0 ]] && break
    sleep 0.1
done
[[ "$(sql -d sub -c "SELECT count(*) FROM tb_post")" == 1 ]] || fail "the initial copy did not arrive"

if out="$(sql -d sub 2>&1 <<'SQL'
SELECT tviews.pg_tviews_create('tv_post', $$
    SELECT p.pk_post, p.id, p.fk_user, jsonb_build_object('title', p.title, 'author', u.name) AS data
    FROM tb_post p JOIN tb_user u ON u.pk_user = p.fk_user $$);
SQL
)"; then
    fail "a TVIEW over subscribed tables was created"
fi
grep -q 'logical replication subscription writes' <<<"$out" \
    || fail "the refusal does not say why: $out"

# A TVIEW created before its table is subscribed: ALTER SUBSCRIPTION … REFRESH
# PUBLICATION that would subscribe it is refused, naming the TVIEW.
sql -d sub -c "CREATE TABLE tb_note (pk_note int PRIMARY KEY, id uuid NOT NULL, body text)" \
    -c "SELECT tviews.pg_tviews_create('tv_note', 'SELECT pk_note, id, jsonb_build_object(''body'', body) AS data FROM tb_note')" >/dev/null
sql -d pub -c "CREATE TABLE tb_note (pk_note int PRIMARY KEY, id uuid NOT NULL, body text)" \
    -c "ALTER PUBLICATION tviews_pub ADD TABLE tb_note"
if out="$(sql -d sub -c "ALTER SUBSCRIPTION tviews_sub REFRESH PUBLICATION" 2>&1)"; then
    fail "a refresh subscribing a table a TVIEW reads went through"
fi
grep -q 'tv_note' <<<"$out" || fail "the refusal does not name the TVIEW: $out"
[[ "$(sql -d sub -c "SELECT count(*) FROM pg_subscription_rel WHERE srrelid = 'tb_note'::regclass")" == 0 ]] \
    || fail "the refused refresh subscribed tb_note"

# PostgreSQL 19's REFRESH SEQUENCES copies no table row: it goes through, while
# tb_note waits in the publication.
if [[ "$(sql -d sub -c "SHOW server_version_num")" -ge 190000 ]]; then
    sql -d sub -c "ALTER SUBSCRIPTION tviews_sub REFRESH SEQUENCES" \
        || fail "REFRESH SEQUENCES was refused"
    [[ "$(sql -d sub -c "SELECT count(*) FROM pg_subscription_rel WHERE srrelid = 'tb_note'::regclass")" == 0 ]] \
        || fail "REFRESH SEQUENCES subscribed tb_note"
fi

# CREATE SUBSCRIPTION is not rolled back (its remote slot would be left): the
# TVIEW reading the table is marked invalid, its reads raise until the table
# leaves the subscription and pg_tviews_refresh repairs it.
sql -d pub -c "CREATE PUBLICATION notes_pub FOR TABLE tb_note" \
    -c "SELECT pg_create_logical_replication_slot('notes_sub', 'pgoutput')" >/dev/null
sql -d sub -c "CREATE SUBSCRIPTION notes_sub CONNECTION 'host=$dir port=$PORT dbname=pub user=postgres'
        PUBLICATION notes_pub WITH (create_slot = false, slot_name = 'notes_sub', enabled = false)" >/dev/null
marks="$(sql -d sub -c "SELECT invalid::text FROM tviews.registry WHERE entity = 'note'")"
grep -q 'subscribed:public.tb_note' <<<"$marks" || fail "CREATE SUBSCRIPTION did not mark tv_note: $marks"
if out="$(sql -d sub -c "SELECT count(*) FROM tv_note" 2>&1)"; then
    fail "a TVIEW over a subscribed table was read"
fi
grep -q 'subscribed' <<<"$out" || fail "the read refusal does not say why: $out"
if sql -d sub -c "SELECT tviews.pg_tviews_refresh('tv_note')" >/dev/null 2>&1; then
    fail "a refresh repaired a TVIEW whose table is still subscribed"
fi
sql -d sub -c "DROP SUBSCRIPTION notes_sub" >/dev/null
sql -d sub -c "SELECT tviews.pg_tviews_refresh('tv_note')" >/dev/null
[[ "$(sql -d sub -c "SELECT count(*) FROM tv_note")" == 0 ]] || fail "tv_note after its repair"

sql -d sub -c "DROP SUBSCRIPTION tviews_sub" >/dev/null
echo "logical subscriber: PASS"
