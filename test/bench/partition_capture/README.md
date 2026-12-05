# Partitioned capture

What a write to a partitioned base table costs when a TVIEW reaches it through a join
(`mapped`), against the same write to a plain table (#331.4). Until #341 the row trigger
PostgreSQL copies onto each partition mapped each changed row on its own; since, every
member of the tree maps a statement's rows at once, as a plain table does.

```sh
./bench.sh            # ROUNDS=5 ROWS=20000; CPUS=2-3 pins the client with taskset
```

`setup.sql` builds the same schema twice, the event table partitioned (4 range
partitions) and plain; a TVIEW over the categories reads the events through `tb_item`.
Each round inserts `ROWS` events, updates them all and deletes them, on each table in
turn (the order alternating). The script prints the median times and the ratios.

| Run | Plain INSERT | Partitioned INSERT | Plain UPDATE | Partitioned UPDATE |
|---|---|---|---|---|
| 2026-12-04, dev box (not quiet, debug build) | 616 ms | 5766 ms (×9.4) | 443 ms | 2794 ms (×6.3) |
| 2026-12-04, Hetzner CCX33 (quiet), fc162d88 | 257 ms | 870 ms (×3.39) | 269 ms | 468 ms (×1.74) |
| 2026-12-06, dev box (not quiet, release builds, 7 rounds), before #341 (1a562d06) | 1458 ms | 3610 ms (×2.48) | 451 ms | 1673 ms (×3.71) |
| 2026-12-06, same session, #341 (statements mapped) | 561 ms | 563 ms (×1.00) | 338 ms | 337 ms (×1.00) |

The dev box was loaded (1-minute load 5 to 10); compare the ratios within a row, not the
times across rows.
