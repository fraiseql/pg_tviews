# ADR 0318: Storage tiers for TVIEW tables

- Status: **Accepted** (2026-12-02). Decision 1 (tablespace options) stands on its own.
  Decision 2 (hot and cold tiers) passed its [Gate](#gate) for scattered activity only
  ([Results](#results-2026-11-30-and-2026-12-01)) and is built after Decision 1.
  Measured again on the Rust build against Decision 1 (2026-12-05,
  [Results on the Rust build](#results-on-the-rust-build-2026-12-04-and-2026-12-05)): it ships.
  Proposed 2026-11-15, gated on measurement.
- Issue: #318
- Related: [ADR 0207](0207-concurrent-maintenance.md) (value and key locks),
  [ADR 0211](0211-api-surface.md) (read contract), [ADR 0220](0220-settings.md) (options),
  [ADR 0221](0221-observability.md) (stats), [ADR 0231](0231-publish-changes.md) (change feed),
  [ADR 0157](0157-cascade-key-mapping.md) (partitioned base tables).

## Context

FraiseQL backends run on a few dedicated servers with two kinds of disk: NVMe, small and
fast, and HDD, large and cheap. Most of a TVIEW's rows are written while their entity is
active (an open order, a running job) and then only read, often rarely, for years.

A read from a TVIEW is one index probe and one heap fetch: `data` is stored lz4-compressed
inline (`STORAGE MAIN`, [ddl.md, Storage of `data`](../reference/ddl.md#storage-of-data)), so
there is no TOAST lookup. From an HDD that is about one random read (~8 ms at 7,200 rpm) when
the index is on NVMe, and two when it is not. That is already faster than a request that
assembles the same document from joins and an ORM. It is the cold rows' share of the disk
that costs money on NVMe, not their reads.

What pg_tviews does today:

- `TABLESPACE` is refused on a TVIEW (`src/hooks/ctas.rs:138`, `docs/reference/ddl.md:32`),
  and so is partition DDL on its table. Every TVIEW lives in the database's default tablespace.
- TVIEWs are LOGGED by default ([ADR 0220](0220-settings.md) §4).
- A refresh writes in the writer's transaction: an upsert
  `INSERT … ON CONFLICT (<identity>) DO UPDATE` from the backing view (`refresh/recompute.rs`),
  in-place patches (`refresh/direct.rs`, the fan-out patch in `delta/mapping.rs`), and a
  reconcile of every row (`refresh/full.rs`).
- Writers serialize on the TVIEW's rows (`lock_rows`: `FOR UPDATE`) and on the keys of rows
  that do not exist yet (`concurrency::lock_new_keys`), then re-read the missing keys in a new
  statement ([ADR 0207](0207-concurrent-maintenance.md)).

What PostgreSQL already does with a LOGGED table on an HDD tablespace while `pg_wal` is on
NVMe: a commit waits for the WAL only. The changed heap and index pages are written later by
the checkpointer, sorted. So the HDD costs a writer only the pages it must **read** (a cache
miss on the row it updates and on the index pages it descends); it never waits for an HDD
write. Any tiering design has to beat that, not a naive "every write hits the HDD".

### Measured on PostgreSQL 18.1 (2026-11-15)

A table partitioned by `LIST (tier)`, partitions `hot` and `cold` in two tablespaces
(statements in the [Appendix](#appendix-the-probe)):

| # | Question | Result |
|---|---|---|
| Q1 | An UNLOGGED partition under a LOGGED parent, each in its own tablespace | Allowed |
| Q2 | `PRIMARY KEY (identity)` alone on the partitioned table | Refused: a unique constraint must include the partition key |
| Q3 | `PRIMARY KEY (identity, tier)`, then an insert of the same identity in the other tier | Accepted: **two rows for one identity**. Nothing in PostgreSQL prevents it |
| Q4 | `ON CONFLICT … DO UPDATE SET tier = …` moving the row to the other partition | Refused: "invalid ON UPDATE specification" |
| Q5 | A plain `UPDATE … SET tier = …` | Moves the row |
| T1 | Q5 while another READ COMMITTED transaction runs `SELECT … FOR UPDATE` on the row | The other transaction **fails**: "tuple to be locked was already moved to another partition due to concurrent update" (40001) |
| T2 | The move as `DELETE` + `INSERT` instead, same concurrent locker | The locker gets no row; a new statement finds the row in its new partition |
| Q10 | Where a partitioned index puts each partition's index | In the default tablespace, not the partition's; `ALTER INDEX <partition index> SET TABLESPACE` moves it |
| Q12 | A statement trigger with a transition table on the partitioned parent | Fires once with all rows |

T1 matters most. pg_tviews' writers run at READ COMMITTED and must not fail because of
maintenance; a cross-partition `UPDATE` makes any concurrent writer of the row fail. T2 is
exactly the case pg_tviews already handles: a row that is missing when locked, then found by
the re-read under the key lock.

## Options considered

1. **A tablespace per TVIEW.** The whole table, and separately its indexes, go where the
   options say. No change to the write path.
2. **Hot and cold tiers inside one TVIEW.** The table is partitioned by a tier column. New and
   changed rows go to the hot (NVMe) partition. Rows whose document says they are settled move
   to the cold (HDD) partition later, in batches.
3. **Tiers by identity range.** `PARTITION BY RANGE (pk_<entity>)`, old ranges on HDD. The
   primary key stays enforced (`pk_<entity>` is the partition key) and the upsert is unchanged.
   But age by key is not "settled": a long-running entity's row lands on HDD while it is still
   written, and moving a range rewrites a whole partition under an `ACCESS EXCLUSIVE` lock.
   Not chosen.
4. **A block cache below PostgreSQL** (`lvmcache` or `bcache` in writeback mode, ZFS special
   devices). No pg_tviews change at all. It caches by access, not by business state, and a
   writeback cache device that dies loses data unless it is mirrored. Outside pg_tviews; it is
   the baseline the gate measures against.

## Decision

### 1. Tablespace options

Two options, in PostgreSQL's words, like the storage options of `data`:

| Option | Default | Meaning |
|---|---|---|
| `tablespace` | the database's default | the TVIEW table's heap |
| `index_tablespace` | `tablespace` | its primary key, pg_tviews' managed indexes (`indexes`, `data_gin_index`) |

- The TVIEW's owner must have `CREATE` on the tablespaces; the check runs in the owner frame
  like every other DDL pg_tviews issues.
- `pg_tviews_create_or_replace` with a different tablespace moves the table
  (`ALTER TABLE … SET TABLESPACE`, which rewrites it under `ACCESS EXCLUSIVE`). The replace says
  so in its result, as it does for a rewrite of `data`'s storage.
- `CREATE TABLE tv_x … TABLESPACE t AS SELECT …` is still refused, pointing to the option, so
  one spelling holds the declaration (`registry.options`).
- A user's `ALTER TABLE tv_x SET TABLESPACE` or `ALTER INDEX … SET TABLESPACE` on a TVIEW's
  relation is refused like other DDL on it, naming the option.

This alone puts archive-only TVIEWs on HDD, and puts any TVIEW's indexes on NVMe in front of an
HDD heap: one HDD read per lookup.

### 2. Hot and cold tiers (only if the gate passes)

Declared with one option:

```sql fragment
SELECT tviews.pg_tviews_create_or_replace('app.tv_order', $$ … $$, options => '{
  "tablespace": "nvme",
  "index_tablespace": "nvme",
  "tiers": {
    "cold_tablespace": "hdd",
    "settled": [{"path": "status", "in": ["closed", "cancelled"]}]
  }}');
```

#### The table

- `tv_order` is partitioned by `LIST (tviews_tier)`, with two partitions, both named and owned
  by pg_tviews: `tv_order__hot` in `tablespace`, `tv_order__cold` in `cold_tablespace`. Every
  index of either partition is placed in `index_tablespace` explicitly (Q10).
- `tviews_tier` is a `"char"` column (`h` or `c`) that pg_tviews writes; the definition
  cannot output a column of that name. Readers never need it.
- The primary key is `(<identity>, tviews_tier)` (Q2). **One row per identity is an invariant
  of pg_tviews, not of PostgreSQL** (Q3). It holds because every statement that creates a row
  of a key, in either partition, holds that key's key lock (`lock_new_keys`). That is already
  true of the refresh's inserts; the moves below take it too. `pg_tviews_check_health()`
  checks for duplicates.
- Readers keep reading `tv_order`. A lookup by identity probes both partitions' indexes; the
  hot index is in memory, and the cold one is on NVMe.
- A tiered TVIEW must be LOGGED: `"tiers"` with `"logged": false` is refused. A crash then
  never empties one partition and leaves the other, and both partitions reach a standby.

#### Settled

`settled` is a list of conditions on `data`, all of which must hold, written with the path
syntax of `indexes`: `{"path": "status", "in": [...]}` compares `data->>'status'` as text.
It is declarative on purpose. pg_tviews renders it itself, so no user SQL runs in the owner
frame, and its paths are checked against the definition's output when the TVIEW is created.

A row's tier follows its document, with one delay:

| The document after a write | The row was hot | The row was cold |
|---|---|---|
| not settled | stays hot | **moves to hot** in the same transaction (promotion) |
| settled | stays hot; moves to cold later (demotion) | stays cold, written in place |

A settled row written again stays cold. The write reads its page from the HDD, which any
design pays because a patch needs the old document, and its heap write is deferred by the
checkpointer. A reopened entity goes back to NVMe at once. Rows never move back and forth for
a write that keeps them settled.

#### Writes

- **No statement of pg_tviews ever changes `tviews_tier` in an `UPDATE`** (T1). A row changes
  partition by `DELETE` + `INSERT`, in one transaction, under its row lock and its key lock. A
  concurrent writer then sees the T2 case: the row it waited for is gone, and its copy is not
  in the writer's snapshot. The recompute finds the copy by the missing-key re-read of
  `lock_rows`. An in-place `UPDATE` has no such re-read, and READ COMMITTED skips a row
  deleted under it: the entity patch sends a tiered TVIEW's rows it found but did not change
  to the recompute, and the fan-out patch runs again, in a new statement, until it writes
  nothing (its guard leaves alone every row it already wrote).
- **Every content write names the parent** `tv_x`, with `tviews_tier` in its predicate or its
  values; only the move (below) names the partitions. A TVIEW reading this one has its
  statement triggers on the parent, and a statement naming a partition fires none of them.
- The recompute upsert writes into the tier the table above gives it: its conflict target
  becomes `(<identity>, tviews_tier)`, and the rows `lock_rows` found cold and no longer
  settled are deleted through the parent (`WHERE tviews_tier = 'c'`) in the same statement
  (Q4: the upsert cannot move them). Its key locks cover the cold rows it finds.
- The in-place patches (direct, fan-out) update the row where it is, then promote the rows
  they wrote that are cold and no longer settled.
- `full` reconciles over the parent, both partitions at once: rows it updates in place are
  promoted as a patch's are, rows it creates take the column's default, hot.
- A fill of a table no other transaction can write meanwhile (the create fill, a rebuild
  under `TRUNCATE`'s lock) places each row by its document: settled rows cold. The refill
  of a TVIEW restored empty runs while writers create rows, so its rows land hot, as a
  write's do, and meet a concurrent write's in `__hot`'s primary key; the move demotes them.
- Deletes, `TRUNCATE` and the change feed act on the parent and do not care about tiers.

#### Demotion

`tviews.pg_tviews_move_settled(tview text DEFAULT NULL, max_rows int DEFAULT 10000)`
moves up to `max_rows` settled rows of each tiered TVIEW (or of one) from hot to cold and
returns how many it moved. One transaction per batch:

1. Select settled rows of `__hot` in identity order, `FOR UPDATE SKIP LOCKED`. A row a writer
   holds is skipped, never waited for.
2. Try-lock their keys (`lock_new_keys` with a try variant). Keys it can't lock are skipped
   too, so the move never waits and never deadlocks with a writer.
3. `DELETE` from `__hot` and `INSERT` into `__cold`, naming the partitions, in identity
   order, so the cold partition's pages and index fill nearly sequentially.

The move takes a refresh's intent lock on the TVIEW's relation, without waiting: a full
refresh (which holds it whole) makes the move skip the TVIEW, and one starting during a move
waits for it, so the reconcile never updates a row the move takes from under it.

A move does not change a row's content, so it is not a refresh. It fires no pg_tviews
trigger on the TVIEW's table (a TVIEW that reads this one as a base table would otherwise
recompute for nothing), publishes nothing on the change feed, adds no report rows and
counts as no write in `tviews.stats`.

Who calls it is the operator's choice (cron, `pg_cron`, a deploy hook). A background worker
that calls it can come later, alongside the rebuild launcher, if a deployment needs it.

#### Observability

`tviews.stats` gains, per tiered TVIEW: rows per tier (`rows_hot`, `rows_cold`, the
partitions' planner estimates), settled rows still hot (`settled_hot`, the backlog, counted
for the owner only), `promotions` and `demotions` (counted when the transaction commits). A
high promotion count means `settled` is wrong for the domain.
`pg_tviews_check_health()` reports duplicate identities across tiers, partitions or indexes
outside their declared tablespace, and a missing partition.

## Gate

Decision 2 is built only on numbers from hardware with both disk kinds (NVMe for `pg_wal` and
the hot tier, HDD for the cold tier), with the OS page cache dropped between runs. Compared:

| Setup | What it is |
|---|---|
| A | Everything on NVMe (the reference) |
| B | Decision 1: heap on HDD, indexes on NVMe |
| C | Decision 2, prototyped in plain SQL (partitioned table, the write rules above as functions, the move as a function) before any Rust |
| D | B's database on an `lvmcache` writeback volume (NVMe in front of the HDD) |

Workload: a FraiseQL-shaped TVIEW of about 4 kB documents, 10 M rows of which 2 % are
active; reads by identity (90 % active, 10 % settled rows), writes to active rows, a 1 %
reopen rate, at 1, 10 and 50 clients, 15 minutes each (three checkpoints); plus one
10,000-row bulk write and a demotion pass every 5 seconds during the reads. Two scenarios,
each loaded separately:

- **recent activity**: the active rows are the newest, as with orders, jobs and invoices;
- **scattered activity**: every 50th row is active, as with long-lived entities spread over
  the table. This is the case where the [Prediction](#prediction) says the tiers could win.

Decision 2 proceeds if C beats both B and D by 2× on p99 of reads or writes at 10 clients in
either scenario. A, the all-NVMe reference, prices what each layout gives up. Otherwise Decision 1 ships alone and this
ADR records the numbers.

### Amendment (2026-12-01, set before the clean rerun of scattered activity)

The first run of scattered activity (2026-12-01) is void: no table had been vacuumed after
loading, so autovacuum scanned the 76 GB tables during every run and was killed at each
restart between runs. The all-NVMe reference A had a p99 of 505 ms on active reads (6.6 ms in
the recent-activity scenario). Its numbers are kept apart and not used.

The rule above measures p99 at 10 clients. The [Prediction](#prediction) already says that
the p99 there is the HDD queue in every setup, so it cannot show what the tiers are for:
serving the active rows from fast storage when the load rises. For **scattered activity**,
Decision 2 also proceeds if, at **50 clients**, C against both B and D:

- serves at least **2× the transactions** in the measured 15 minutes, **or** has a p50 at
  least **2× lower** on both `read_active` and `write_active`;
- **and** its p99 on `read_active` and `write_active` is no more than 10 % above theirs.

The 10-client rule still applies; either rule passing is enough. Run conditions for the
rerun: every table is vacuumed (`VACUUM (ANALYZE)`) and checkpointed before the first run,
autovacuum is off on the benchmark tables for the duration, and the server log is checked
for autovacuum activity during the runs. The rows are not reloaded, so all setups start
from the state the void run left.

Reasons outside the benchmark (no root-level cache setup on rented machines, no writeback
cache device that loses data when it dies) are a product decision, recorded separately,
and do not change this gate.

### Prediction

Where each request of the gate's workload finds its data, at 10 clients:

| Request | Share | B (HDD heap) | C (tiers) |
|---|---|---|---|
| read of an active row | 72 % | memory | memory |
| read of a settled row | 8 % | HDD | HDD |
| write to an active row, close, new order | 19 % | memory + WAL on NVMe | memory + WAL on NVMe |
| reopen | 1 % | one HDD read + WAL | one HDD read + WAL |

The hot rows fit in memory in both setups (200,000 pages, ~1.6 GB). A ~3.8 kB document fills
a page at fillfactor 85, and nearly every update of it is HOT (measured: 1,998 of 2,000),
so a written row stays on its page. The settled reads and reopens make both setups HDD-bound
in the same way: about 0.09 HDD reads per request, so ~250 random reads per second cap
throughput near 2,800 requests per second, and p99 of reads is the HDD queue in both.

The setups differ in three ways only:

- B's checkpoints write the hot pages to the HDD. Activity follows insertion order, so these
  pages are contiguous at the end of the heap, and the checkpointer writes them sorted: about
  0.9 GB per 5-minute cycle, a few seconds of sequential HDD time, 2 to 10 % of the disk's
  time;
- C writes the moved rows to the HDD in key order: as cheap;
- C pays two index probes per lookup, about 1.5× on reads served from memory.

Expected ratio of C to B on p99: about 1.0 to 1.1. **The gate is expected to fail.**
PostgreSQL already does what tiering would add: it keeps writes in memory and in the WAL on
NVMe, and writes the HDD later, sorted. The tiers would only win 2× where B's checkpoint
writes are random and saturate the HDD. That needs roughly 40 % of the pages written per
cycle scattered across the cold region. But entities that settle (orders, jobs, invoices)
are mostly active while young, which keeps their pages together.

What could prove this wrong: an HDD that handles concurrent requests worse than assumed, pg_tviews
writes that also dirty base tables on the same disk, or long-lived active entities.

### Results (2026-11-30 and 2026-12-01)

Hardware: an i7-4770K with 16 GB of RAM, a Samsung 840 Pro 256 GB SATA SSD (no power-loss
protection) standing in for NVMe, and a WD Red 3 TB HDD at 5,400 rpm. PostgreSQL 18 limited
to 6 GB (`shared_buffers` 2 GB). The rows are ~8 kB each (one per page, 76 GB per setup).
D's `lvmcache`: 7.6 GB of SSD in front of 100 GB of HDD, `smq`, writeback, 64 kB chunks.
Indexes are on the SSD in B, C and D. One run per setup and client count.

**Recent activity** (2026-11-30), 10 clients, p50 / p99 in ms:

| | A | B | C | D |
|---|---|---|---|---|
| `read_active` | 0.15 / 6.6 | 0.17 / 163 | 0.18 / 45 | 0.15 / 40 |
| `read_settled` | 2.7 / 15 | 54 / 397 | 36 / 1,210 | 36 / 198 |
| `write_active` | 7.8 / 21 | 5.2 / 171 | 2.9 / 51 | 3.3 / 44 |
| bulk 10k (s) | 1.7 | 16.2 | 3.3 | 1.9 |
| transactions/s | 4,143 | 390 | 945 | 1,388 |

C does not beat D: **fails**. D and C were each vacuumed by autovacuum during their own
runs, which may make both slightly pessimistic.

**Scattered activity**, clean rerun (2026-12-01, after `VACUUM (ANALYZE)` of every table,
autovacuum off; the server log shows none during the runs). 10 clients:

| | A | B | C | D |
|---|---|---|---|---|
| `read_active` | 0.16 / 7.6 | 10 / 247 | 0.23 / **52** | 49 / 194 |
| `read_settled` | 1.9 / 260 | 32 / 313 | 31 / 186 | 64 / 228 |
| `write_active` | 7.2 / 440 | 13 / 260 | 5.4 / 347 | 51 / 192 |
| bulk 10k (s) | 17.9 | 5.0 | 9.8 | 2.2 |
| transactions/s | 980 | 311 | 791 | 205 |

50 clients:

| | A | B | C | D |
|---|---|---|---|---|
| `read_active` | 0.22 / 3.8 | 0.17 / 641 | 0.34 / 306 | 301 / 668 |
| `write_active` | 12 / 654 | 18 / 716 | 6.8 / 464 | 304 / 701 |
| transactions/s | 2,696 | 607 | 866 | 204 |

- **10-client rule: passes on reads.** C's p99 on `read_active` is 4.8× better than B's
  and 3.8× better than D's. On writes C is worse than both (347 against 260 and 192 ms).
- **50-client rule ([Amendment](#amendment-2026-12-01-set-before-the-clean-rerun-of-scattered-activity)):
  fails against B.** Against D it passes by far (4.2× the transactions); against B, 1.4× the
  transactions and a p50 on `read_active` 2× higher (0.34 against 0.17 ms).
- **The gate passes**, on the 10-client rule in the scattered scenario.

What the [Prediction](#prediction) got wrong: it assumed the active rows stay together. With
one active row in 50, B's active pages are spread over the whole heap and its cold-start
reads and checkpoint writes are random. D cannot hold the active set: covering 200,000
scattered rows takes ~12.5 GB of 64 kB chunks against a 7.6 GB cache, and it ends up slower
than B. A block cache is therefore not a safe substitute for the tiers when active entities
are spread over the table; when they are recent (the first scenario), it is.

Caveats: one run per cell; B's `read_active` p50 is 10 ms at 10 clients and 0.17 ms at 50,
which suggests run-to-run variance in HDD warm-up; the rows were not reloaded between the
void run and the rerun. The void first run is kept apart in `results-s2-void/`.

**Repeat of B and C at 10 clients** (2026-12-01, same conditions):

| | B, run 1 → repeat | C, run 1 → repeat |
|---|---|---|
| `read_active` p50 / p99 | 10 / 247 → 11 / 258 | 0.23 / 52 → 0.45 / 91 |
| `write_active` p50 / p99 | 13 / 260 → 13 / 269 | 5.4 / 347 → 6.4 / 257 |
| transactions/s | 311 → 295 | 791 → 640 |

D was repeated too (2026-12-02): `read_active` 45 / 201, `write_active` 50 / 279, 206
transactions/s, against 49 / 194, 51 / 192 and 205 in its first run.

B and D are stable. C's advantage holds but is smaller than the first run showed: on
`read_active` p99, 2.8× against B and 2.2× against D (repeat against repeat). On writes C
is level with B and D. **The gate passes**, on reads, in the scattered scenario only.

### Results on the Rust build (2026-12-04 and 2026-12-05)

The scattered scenario again, same machine and kit, PostgreSQL 18.7, with the tiers as
pg_tviews builds them. The documents come from base tables the way FraiseQL's do: `tb_order`
on the SSD (status, revision, the bulk flag) and a 1:1 `tb_order_body` on the HDD (customer,
lines). Setups, each run interleaved with its comparison, two runs per cell, 15 minutes each:

| Setup | What it is |
|---|---|
| C | the SQL prototype above: one partitioned table, writes go straight to it |
| C′ | a tiered TVIEW over the base tables (`tiers` option, hot on SSD, cold on HDD) |
| B′ | the same TVIEW untiered: heap on HDD, indexes on SSD (Decision 1) |

C against C′ (2026-12-04), median of two runs:

| | C, 10 clients | C′, 10 clients | C, 50 clients | C′, 50 clients |
|---|---|---|---|---|
| transactions/s | 865 | 427 | 1,159 | 727 |
| `read_active` p99 (ms) | 1.7–69 | 32–66 | 236–313 | 262–286 |
| `write_active` p50 (ms) | 3.2–3.7 | 10.5–13.9 | 6.4–11.8 | 12.4–44.4 |

C′ against B′ (2026-12-05), median of two runs:

| | C′, 10 clients | B′, 10 clients | C′, 50 clients | B′, 50 clients |
|---|---|---|---|---|
| transactions/s | 460 | 248 | 647 | 468 |
| `read_active` p50 / p99 (ms) | 0.22 / 106–155 | 13 / 213–215 | 0.26 / 424–566 | 0.48 / 675–718 |
| `write_active` p50 (ms) | 7.3–7.9 | 28–37 | 7.2–13 | 78–106 |

No transaction failed in any run.

- C′ is about half of C's throughput, outside the 10 % the rerun allowed. C has no base
  tables: each of its writes is one row of one table. C′ writes the base row, and pg_tviews
  then patches the TVIEW row: about three times the work per write, tiered or not.
- Against B′, which pays the same maintenance, the tiers give **1.85× the transactions at
  10 clients and 1.4× at 50**, active reads served from memory (p50 0.22 against 13 ms) and
  writes 4 to 10 times faster at p50. The prototype's gain carries over to the Rust build.
- One 10,000-row bulk write, alone and from a cold cache: C 2.2 s, C′ 7.3 s, B′ 6.4 s. In
  C′ and B′, 4.7 to 4.8 s of it is the base `UPDATE` itself: most rows cannot be updated in
  place (HOT), so each one adds an entry to the random `id` index: 9,081 cold reads, from
  the SSD, where `tb_order` and its indexes are (only `tb_order_body` is on the HDD; see
  [SSD and HDD servers](../operations/ssd-hdd-servers.md#bulk-updates-of-base-tables)).
  pg_tviews' set-based patch of the TVIEW takes 1.6 to 2.6 s. Under load the bulk write
  takes 55 to 155 s in C′ and B′ alike.

Decision 2 ships: the tiers keep their advantage over Decision 1 on the real write path.
The cost against the prototype is the cost of a TVIEW, which every pg_tviews table pays.

## Consequences

- Decision 1: two options, no new write path. `registry.options` reports them; confiture's
  drift check compares them like any other option (a confiture issue to file).
- Decision 2, if built:
  - every write engine learns the tiers: recompute, the two patch paths, `full`;
  - tiered TVIEWs are partitioned tables that pg_tviews owns, so its refusals of partition
    DDL keep applying to users but not to itself. Restore, rename and drop follow both
    partitions;
  - a lookup by identity reads two indexes instead of one. In a local run of the gate's
    workload with everything in memory (2026-11-15, 1/100 scale), that made reads about
    1.5× slower (p50 0.14 vs 0.09 ms) and writes about 10 % slower. The tiers have to win
    that back on real disks;
  - identity uniqueness depends on the key lock protocol. It needs isolation specs for every
    interleaving of a move with a refresh (T1 and T2 are the shapes to start from), and the
    health check backs it up.
- `architecture.md` still says TVIEWs are UNLOGGED by default. It is corrected with this ADR.

## Settled questions (2026-11-15)

1. **Gate hardware and margin.** A machine with an SSD and an HDD. A small SSD is enough:
   B, C and D need only indexes, the hot tier, `pg_wal` and the cache on it (about 20 GB at
   10 M rows), and A, the all-SSD reference, is run only if it fits. Decision 2 needs 2× on
   p99 at 10 clients against both B and D.
2. **The tier column's name.** `tviews_tier`, in pg_tviews' namespace.
3. **An age condition on `settled`.** None. A row settled a minute ago moves on the next
   pass; a settled row written again stays cold, so an early move costs one batched insert.
   An `"after"` condition (a column pg_tviews writes, or `track_commit_timestamp`) is added
   only if the gate shows early moves cost something.
4. **A worker for the move.** The function only, until a deployment needs a worker.

## Appendix: the probe

```sql fragment
CREATE TABLESPACE tp_hot  LOCATION '/tmp/tierprobe/hot';
CREATE TABLESPACE tp_cold LOCATION '/tmp/tierprobe/cold';

-- Q1
CREATE TABLE q1 (pk bigint, tier "char", data jsonb) PARTITION BY LIST (tier);
CREATE UNLOGGED TABLE q1_hot PARTITION OF q1 FOR VALUES IN ('h') TABLESPACE tp_hot;
CREATE TABLE q1_cold PARTITION OF q1 FOR VALUES IN ('c') TABLESPACE tp_cold;

-- Q2: ERROR: unique constraint on partitioned table must include all partitioning columns
CREATE TABLE q2 (pk bigint PRIMARY KEY, tier "char", data jsonb) PARTITION BY LIST (tier);

-- Q3: both rows are stored
CREATE TABLE q3 (pk bigint, tier "char" NOT NULL, data jsonb, PRIMARY KEY (pk, tier))
  PARTITION BY LIST (tier);
CREATE TABLE q3_hot  PARTITION OF q3 FOR VALUES IN ('h') TABLESPACE tp_hot;
CREATE TABLE q3_cold PARTITION OF q3 FOR VALUES IN ('c') TABLESPACE tp_cold;
INSERT INTO q3 VALUES (1, 'c', '{"v": 1}');
INSERT INTO q3 VALUES (1, 'h', '{"v": 2}')
  ON CONFLICT (pk, tier) DO UPDATE SET data = excluded.data;

-- Q4: ERROR: invalid ON UPDATE specification
INSERT INTO q3 VALUES (2, 'h', '{"v": 1}');
INSERT INTO q3 VALUES (2, 'h', '{"v": 9}')
  ON CONFLICT (pk, tier) DO UPDATE SET tier = 'c', data = excluded.data;

-- T1, session A:                         session B, while A sleeps:
BEGIN;                                    SELECT * FROM q3 WHERE pk = 3 FOR UPDATE;
UPDATE q3 SET tier = 'c' WHERE pk = 3;    -- ERROR: tuple to be locked was already moved
SELECT pg_sleep(2);                       -- to another partition due to concurrent update
COMMIT;

-- T2, session A:                         session B, while A sleeps:
BEGIN;                                    SELECT * FROM q3 WHERE pk = 4 FOR UPDATE;
WITH d AS (DELETE FROM q3                 -- 0 rows; the next statement finds (4, 'c')
           WHERE pk = 4 AND tier = 'h'
           RETURNING pk, data)
INSERT INTO q3 SELECT pk, 'c', data FROM d;
SELECT pg_sleep(2);
COMMIT;

-- Q10: the partitions' indexes are in the default tablespace
CREATE INDEX q3_data_idx ON q3 ((data->>'v'));
```
