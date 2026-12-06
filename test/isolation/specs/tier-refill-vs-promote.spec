# A tiered TVIEW restored without its rows (TRUNCATE stands in for the restore)
# is refilled by its first write, every row landing hot as a write's do (ADR
# 0318), while another transaction's write reopens a settled row. The refill
# placed rows by their documents without the key locks a write takes, so the two
# met in different partitions and an identity ended with two rows; landing hot,
# they meet in __hot's primary key. Whichever waits for the other, every
# identity ends with one row, as its view computes it.

setup
{
  CREATE EXTENSION IF NOT EXISTS jsonb_delta;
  CREATE EXTENSION pg_tviews;
  CREATE TABLE tb_order (pk_order int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                         status text NOT NULL, total int);
  INSERT INTO tb_order VALUES (1, DEFAULT, 'closed', 10), (2, DEFAULT, 'closed', 20),
                              (3, DEFAULT, 'open', 30);
  SELECT tviews.pg_tviews_create('tv_order', $$
    SELECT o.pk_order, o.id, jsonb_build_object('status', o.status, 'total', o.total) AS data
    FROM tb_order o $$,
    jsonb_build_object('tiers', jsonb_build_object('cold_tablespace', 'pg_default', 'settled',
      jsonb_build_array(jsonb_build_object('path', 'status', 'in', jsonb_build_array('closed'))))));
  TRUNCATE tv_order;
}

teardown
{
  DROP TABLE tv_order;
  DROP EXTENSION pg_tviews CASCADE;
  DROP TABLE tb_order;
}

# Its write finds the TVIEW empty and refills it.
session filler
step f_begin  { BEGIN; }
step f_write  { UPDATE tb_order SET total = 31 WHERE pk_order = 3; }
step f_commit { COMMIT; }

# Reopens order 1.
session reopener
step r_begin  { BEGIN; }
step r_reopen { UPDATE tb_order SET status = 'open' WHERE pk_order = 1; }
step r_commit { COMMIT; }
step r_check
{
  SELECT coalesce(t.pk_order, v.pk_order) AS pk_order, t.tviews_tier AS tier,
         t.data = v.data AS fresh
  FROM tv_order t FULL JOIN tviews.public__tv_order v USING (pk_order) ORDER BY 1;
}

permutation f_begin f_write r_begin r_reopen f_commit r_commit r_check
permutation r_begin r_reopen f_begin f_write r_commit f_commit r_check
