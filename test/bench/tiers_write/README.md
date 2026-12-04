# Tiered writes

What writes cost on a tiered TVIEW ([ADR 0318](../../../docs/adr/0318-storage-tiers.md))
against the same writes on a plain one, each read by a customer TVIEW that summarizes
its orders.

```sh
./bench.sh            # ROUNDS=5
```

`setup.sql` builds one database per copy (`-v tiered=true|false`): 100,000 orders, 90 %
closed (the settled status), 1,000 customers. Each round, on each copy in turn (the
order alternating), times one `UPDATE` of 10,000 orders' totals (hot and cold rows, no
tier change) and a burst of 1,000 one-row `UPDATE`s reopening closed orders in one
transaction (promotions on the tiered copy); then closes them again and, on the tiered
copy, moves them back (not timed). It prints the medians and the tiered/plain ratios.

| Run | Plain bulk | Tiered bulk | Plain reopen burst | Tiered reopen burst |
|---|---|---|---|---|
| 2026-12-04, Hetzner CCX33 (quiet), fc162d88 | 258 ms | 287 ms (×1.11) | 350 ms | 503 ms (×1.44) |
