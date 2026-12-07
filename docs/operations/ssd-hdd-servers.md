# SSD and HDD servers

<!-- doc-sql: fixture -->

A server with fast disks (NVMe or SATA SSD) and slow ones (HDD) can hold more TVIEW rows
than its fast disks alone. pg_tviews offers two placements
([ADR 0318](../adr/0318-storage-tiers.md)); which one pays depends on where a domain's
active rows are.

## Whole TVIEWs on one kind of disk

`tablespace` and `index_tablespace` place a TVIEW's table and its indexes
([DDL reference](../reference/ddl.md#tablespaces)). Put archive-only TVIEWs on the HDD, or
any TVIEW's indexes on the SSD in front of a heap on the HDD. Nothing else changes: no
extra write work, no maintenance.

## Hot and cold rows of one TVIEW

`tiers` splits one TVIEW into a hot partition on the SSD and a cold one on the HDD, by a
condition on each row's document ([Storage tiers](../reference/ddl.md#storage-tiers)): rows
of open orders hot, closed ones cold. A write that reopens a cold row moves it hot in the
same transaction; `tviews.pg_tviews_move_settled()` moves settled rows cold, run by a
scheduler:

```sql fragment
-- Every 10 minutes, as a role granted EXECUTE on it and owning the TVIEWs:
SELECT tviews.pg_tviews_move_settled();
```

`tviews.stats` shows each tiered TVIEW's `rows_hot`, `rows_cold`, `settled_hot` (what the
next move has to do), `promotions` and `demotions`. Many promotions mean the `settled`
condition does not match the domain: rows called settled are written again.

### When tiers pay, and when they don't

Measured on an SSD + HDD machine (ADR 0318, "Results"):

- **The active rows are spread over the table** (one open order in fifty, anywhere in the
  history): tiers keep the active rows together on the SSD. Reads of active rows had a p99
  2.8× better than the plain table on the HDD and 2.2× better than a block cache; writes
  were level.
- **The active rows are the recent ones** (the last rows inserted): the plain table already
  keeps them together, and a block cache in front of the HDD did as well as the tiers.
  Tiers then only cost: a lookup by identity reads two indexes, and writes do a little more.

So use tiers for domains whose active entities are spread over the table. A block cache
(`lvmcache`, `bcache`) is **not** a safe substitute there: covering scattered active rows
takes far more cache than the rows themselves (whole chunks for one row each), and the
measured cache ended up slower than the plain HDD table. For domains whose activity is
recent, prefer the plain table, with a block cache if the HDD's latency matters.

### Operating a tiered TVIEW

- It is LOGGED: both partitions are crash-safe and reach a standby.
- `pg_tviews_check_health()` reports an identity with a row in both partitions
  (`tier_identity`), a partition or index off its declared tablespace (`tier_placement`) and
  a missing or detached partition (`tier_partitions`).
- The partitions are pg_tviews' own: DDL that adds, removes, renames, moves or grants on one
  is refused. Change the placement with `pg_tviews_create_or_replace`, which rebuilds the
  TVIEW.
- `pg_dump` and `pg_restore` keep both partitions and their tablespaces; the tablespaces must
  exist on the target server.

## Bulk updates of base tables

A TVIEW's own table keeps its refreshes in place ([HOT updates](hot-updates.md)). The
`tb_*` tables it reads are yours, at PostgreSQL's default fillfactor of 100: a table loaded
in bulk has no free space on its pages. An `UPDATE` of many of its rows then cannot put a
row's new version on the row's page. The version goes to another page, and every index of
the table gets a new entry for it, the random `id uuid` index included. Entries of a random
index land on random pages: from a cold cache, about one index page read per row.

Give a fillfactor below 100 to the `tb_*` tables whose rows are updated after they are
inserted, above all in bulk, when the updated columns are not indexed. Narrow rows gain
most: more new versions fit in the space left free. The setting applies to pages written
afterwards; `VACUUM FULL` rewrites the existing ones, under an `ACCESS EXCLUSIVE` lock:

```sql
ALTER TABLE tb_post SET (fillfactor = 80);
VACUUM FULL tb_post;
```

Then watch the share of updates made in place:

```sql
SELECT relname, n_tup_upd, n_tup_hot_upd,
       round(100.0 * n_tup_hot_upd / nullif(n_tup_upd, 0), 1) AS hot_pct
FROM pg_stat_user_tables
WHERE relname LIKE 'tb\_%'
ORDER BY n_tup_upd DESC;
```

Measured on PostgreSQL 18.7, a cloud server with an SSD: `tb_order` of 5 million rows
(about 150 bytes each, a `pk_order` and an `id uuid` index), one TVIEW over it, an `UPDATE`
of 10,000 consecutive rows setting an unindexed column, from a cold cache, three runs each:

| | fillfactor 100 | fillfactor 80 |
|---|---|---|
| updates in place (HOT) | 0 % | 25 % |
| index entries added | 20,000 | 14,980 |
| blocks read by the `UPDATE` | 8,115 | 6,574 |
| WAL written | 63.4 MB | 50.9 MB |
| the base `UPDATE` | 1.03 s | 0.82 s |
| pg_tviews' patch of the TVIEW | 1.04 s | 1.06 s |
| table size | 745 MB | 931 MB |
| cold sequential scan of the table | 0.51 s | 0.59 s |

At fillfactor 80 a quarter of the rows found room: once a page's free space is used, its
other rows move. The base `UPDATE` took a fifth less time and wrote a fifth less WAL; the
table is a quarter larger, and a cold scan of all of it took 15 % longer.

The same update in the [storage tiers](../adr/0318-storage-tiers.md#results-on-the-rust-build-2026-12-04-and-2026-12-05)
measurement took 4.7 to 4.8 s for its base `UPDATE`, 4.3 s of it in 9,081 cold reads,
about 0.48 ms each. Those reads were from a SATA SSD: `tb_order` and its indexes were on the SSD
tablespace there. On an HDD, at 5 to 10 ms a random read, the same 9,081 reads would take 45
to 90 s; that is a conversion, not a measurement. On a server with both kinds of disk, keep
the indexes of base tables updated in bulk on the SSD
(`ALTER INDEX … SET TABLESPACE`).
