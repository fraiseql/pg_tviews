# SSD and HDD servers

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
