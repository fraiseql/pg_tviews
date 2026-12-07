#!/usr/bin/env bash
# pg_upgrade from one PostgreSQL major to the next with pg_tviews installed: the
# same pg_tviews release built for each. TVIEWs created and written on the old
# server are, on the new one, healthy, equal to their definitions
# (pg_tviews_verify), and still maintained: a write refreshes them.
#
# Runs two throwaway clusters in a temporary directory (pg_tviews preloaded in
# both); pg_tviews and jsonb_delta must be installed for both bin directories.
#
#   OLD_BIN=/usr/lib/postgresql/18/bin NEW_BIN=/usr/lib/postgresql/19/bin \
#     test/pg_upgrade/run.sh
#
# UPGRADE_PORT picks the port both servers use in turn (default 5497); KEEP=1
# keeps the directory.

set -euo pipefail
OLD_BIN="${OLD_BIN:?set OLD_BIN to the old PostgreSQL bin directory}"
NEW_BIN="${NEW_BIN:?set NEW_BIN to the new PostgreSQL bin directory}"
PORT="${UPGRADE_PORT:-5497}"
dir="$(mktemp -d)"
fail() {
    echo "FAIL: $*"
    for log in "$dir"/*.log; do [[ -f "$log" ]] && { echo "== $log"; tail -30 "$log"; }; done
    while IFS= read -r log; do echo "== $log"; tail -30 "$log"; done \
        < <(find "$dir/new/pg_upgrade_output.d" -name '*.log' 2>/dev/null)
    exit 1
}
cleanup() {
    "$OLD_BIN/pg_ctl" -D "$dir/old" -m immediate stop >/dev/null 2>&1 || true
    "$NEW_BIN/pg_ctl" -D "$dir/new" -m immediate stop >/dev/null 2>&1 || true
    if [[ -n "${KEEP:-}" ]]; then echo "kept $dir"; else rm -rf "$dir"; fi
}
trap cleanup EXIT

for side in old new; do
    bin="$OLD_BIN"; [[ $side == new ]] && bin="$NEW_BIN"
    "$bin/initdb" -D "$dir/$side" -U postgres -A trust --locale=C -E UTF8 >/dev/null
    cat >> "$dir/$side/postgresql.conf" <<CONF
shared_preload_libraries = 'pg_tviews'
port = $PORT
listen_addresses = ''
unix_socket_directories = '$dir'
CONF
done
sql() { "$1/psql" -X -h "$dir" -p "$PORT" -U postgres -qAt -v ON_ERROR_STOP=1 -d app "${@:2}"; }

"$OLD_BIN/pg_ctl" -D "$dir/old" -l "$dir/old.log" -w start >/dev/null || fail "old start"
"$OLD_BIN/psql" -X -h "$dir" -p "$PORT" -U postgres -qAt -d postgres -c "CREATE DATABASE app"
sql "$OLD_BIN" <<'SQL' >/dev/null || fail "the TVIEWs on the old server"
SET client_min_messages = warning;
CREATE EXTENSION pg_tviews CASCADE;
SET search_path = public, tviews;
CREATE TABLE tb_user (pk_user int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                      name text NOT NULL);
CREATE TABLE tb_post (pk_post int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                      fk_user int NOT NULL REFERENCES tb_user, title text NOT NULL);
INSERT INTO tb_user (pk_user, name) VALUES (1, 'ada'), (2, 'grace');
INSERT INTO tb_post (pk_post, fk_user, title) VALUES (1, 1, 'p1'), (2, 2, 'p2');
CREATE TABLE tv_user AS
SELECT u.pk_user, u.id, jsonb_build_object('id', u.id, 'name', u.name) AS data FROM tb_user u;
CREATE TABLE tv_post AS
SELECT p.pk_post, p.id, p.fk_user,
       jsonb_build_object('id', p.id, 'title', p.title, 'author', v.data) AS data
FROM tb_post p JOIN tv_user v ON v.pk_user = p.fk_user;
UPDATE tb_user SET name = 'lovelace' WHERE pk_user = 1;
SQL
[[ "$(sql "$OLD_BIN" -c "SELECT data->'author'->>'name' FROM tv_post WHERE pk_post = 1")" == lovelace ]] \
    || fail "the cascade on the old server"
"$OLD_BIN/pg_ctl" -D "$dir/old" -w stop >/dev/null || fail "old stop"

# pg_upgrade writes its output in the current directory.
cd "$dir"
upgrade=("$NEW_BIN/pg_upgrade" -b "$OLD_BIN" -B "$NEW_BIN" -d "$dir/old" -D "$dir/new"
         -U postgres -p "$PORT" -P "$PORT" -s "$dir")
"${upgrade[@]}" --check >"$dir/check.log" 2>&1 || fail "pg_upgrade --check"
"${upgrade[@]}" >"$dir/upgrade.log" 2>&1 || fail "pg_upgrade"

"$NEW_BIN/pg_ctl" -D "$dir/new" -l "$dir/new.log" -w start >/dev/null || fail "new start"
unhealthy="$(sql "$NEW_BIN" -c "SELECT count(*) FROM tviews.pg_tviews_check_health()
                                 WHERE severity <> 'info'")"
[[ "$unhealthy" == 0 ]] || fail "health after the upgrade: $(sql "$NEW_BIN" -c \
    "SELECT string_agg(component || ': ' || message, '; ') FROM tviews.pg_tviews_check_health() WHERE severity <> 'info'")"
for tv in tv_user tv_post; do
    [[ "$(sql "$NEW_BIN" -c "SELECT count(*) FROM tviews.pg_tviews_verify('$tv')")" == 0 ]] \
        || fail "$tv differs from its definition after the upgrade"
done
sql "$NEW_BIN" -c "UPDATE tb_user SET name = 'hopper' WHERE pk_user = 2" \
    -c "INSERT INTO tb_post (pk_post, fk_user, title) VALUES (3, 1, 'p3')" || fail "a write"
[[ "$(sql "$NEW_BIN" -c "SELECT data->'author'->>'name' FROM tv_post WHERE pk_post = 2")" == hopper ]] \
    || fail "a write after the upgrade did not cascade"
[[ "$(sql "$NEW_BIN" -c "SELECT data->>'title' FROM tv_post WHERE pk_post = 3")" == p3 ]] \
    || fail "an insert after the upgrade did not reach the TVIEW"
for tv in tv_user tv_post; do
    [[ "$(sql "$NEW_BIN" -c "SELECT count(*) FROM tviews.pg_tviews_verify('$tv')")" == 0 ]] \
        || fail "$tv differs from its definition after a write"
done
echo "pg_upgrade $("$OLD_BIN/pg_config" --version) -> $("$NEW_BIN/pg_config" --version): PASS"
