# Upgrading to PostgreSQL 19

<!-- doc-sql: fixture -->

## Scope
pg_tviews runs on PostgreSQL 18 and 19 from `0.1.0-beta.44` on; no earlier release has a
build for 19. This page moves a PostgreSQL 18 server that runs pg_tviews to 19.
`test/pg_upgrade/run.sh` checks the pg_upgrade path below every night.

## Approach
Change one thing at a time:

1. On PostgreSQL 18, update pg_tviews to `0.1.0-beta.44` or later
   ([Upgrading pg_tviews](../../upgrade.md)).
2. Then move PostgreSQL to 19, keeping that release.

## Prerequisites
- A verified backup (`pg_dump -Fc` of each database)
- PostgreSQL 19 installed next to 18
- **The pg_tviews release you run on 18, built for PostgreSQL 19**, installed into the
  19 installation (the release's `-pg19` tarball, or `cargo pgrx install --release
  --no-default-features --features pg19 --pg-config /usr/lib/postgresql/19/bin/pg_config`
  from its tag), plus `jsonb_delta` 0.4.0 or later for 19 (the first with a build for 19)
- `shared_preload_libraries = 'pg_tviews'` in the new cluster's `postgresql.conf`
- A test run of the whole procedure on a copy of production

## Pre-Upgrade Checks
On PostgreSQL 18, in each database with pg_tviews:
```sql
SELECT version();
SELECT extversion FROM pg_extension WHERE extname = 'pg_tviews';
SELECT status, component, severity, message
FROM tviews.pg_tviews_check_health()
WHERE severity <> 'info';
```
`extversion` is the release whose build you installed for 19.

## Method 1: pg_upgrade
pg_upgrade copies the data files and keeps object OIDs, so the extension, its catalog
and the TVIEWs come over as they are; pg_tviews leaves the restore of the schema alone.

```bash
# On a stopped 18 cluster and a fresh, stopped PostgreSQL 19 cluster
/usr/lib/postgresql/19/bin/pg_upgrade \
    --old-datadir=/var/lib/postgresql/18/main \
    --new-datadir=/var/lib/postgresql/19/main \
    --old-bindir=/usr/lib/postgresql/18/bin \
    --new-bindir=/usr/lib/postgresql/19/bin \
    --check
```
`--check` fails with `Your installation references loadable libraries that are missing
from the new installation` when pg_tviews (or jsonb_delta) is not installed for 19.
Run without `--check` once it passes, start the 19 cluster, then run the validation
below. If an UNLOGGED TVIEW comes back empty, rebuild it (validation step 3).

## Method 2: pg_dump / pg_restore
```bash
pg_dump -Fc -h old-host -f /backups/mydb.dump mydb          # with the 19 client
createdb -h new-host mydb
pg_restore -h new-host --exit-on-error --dbname=mydb /backups/mydb.dump
```
The dump carries the TVIEW registrations (the catalog is dumped with
`pg_extension_config_dump`).

## Validation
On PostgreSQL 19, in each database:

1. Versions and health:
   ```sql
   SELECT version();
   SELECT extversion FROM pg_extension WHERE extname = 'pg_tviews';
   SELECT status, component, severity, message
   FROM tviews.pg_tviews_check_health()
   WHERE severity <> 'info';
   ```
2. TVIEWs and their contents:
   ```bash
   psql -X -v ON_ERROR_STOP=1 -d mydb -f docs/operations/runbooks/scripts/health-check.sql
   ```
3. Emptied UNLOGGED TVIEWs:
   ```sql
   SELECT * FROM tviews.pg_tviews_show_replication();
   SELECT * FROM tviews.pg_tviews_rebuild_all();
   ```
4. A write propagates:
   ```sql
   BEGIN;
   UPDATE public.tb_post SET title = title || ' (upgrade check)' WHERE pk_post = 1;
   SELECT data->>'title' FROM public.tv_post WHERE pk_post = 1;
   ROLLBACK;
   ```
5. Statistics: pg_upgrade does not carry planner statistics over. Run
   `vacuumdb --all --analyze-in-stages`.

## Rollback
- pg_upgrade (without `--link`): the 18 cluster is untouched until you start 19 and
  remove it; start the 18 cluster again.
- pg_upgrade with `--link`: once the 19 cluster has started, the 18 cluster can no
  longer be used safely; restore from backup.
- pg_dump / pg_restore: the source server is untouched; point applications back to it.

## Related Guides
- [To PostgreSQL 18](to-pg18.md)
- [PostgreSQL Minor Upgrade](minor-version-upgrade.md)
- [Upgrading pg_tviews](../../upgrade.md)
- [Troubleshooting Upgrades](troubleshooting-upgrades.md)
