# A promotion moves a tiered TVIEW's row from __cold to __hot by DELETE +
# INSERT (ADR 0318, T1) while another transaction refreshes the same row: the
# refresher waits for the row the promotion holds, and once it commits the row
# it waited for is gone, its copy in __hot not in the refresher's snapshot. The
# refresher must find the copy (T2) and write it: after both commit the TVIEW is
# fresh, with one row per identity. Refreshers: a fan-out patch (a customer's
# name), an entity patch (an order's total, the order written by a third
# table's row), and the recompute.

setup
{
  CREATE EXTENSION IF NOT EXISTS jsonb_delta;
  CREATE EXTENSION pg_tviews;
  CREATE TABLE tb_customer (pk_customer int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                            name text NOT NULL, state text NOT NULL);
  CREATE TABLE tb_order (pk_order int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                         fk_customer int NOT NULL REFERENCES tb_customer, total int);
  CREATE TABLE tb_order_status (pk_order_status int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                                fk_order int NOT NULL UNIQUE REFERENCES tb_order, status text NOT NULL);
  INSERT INTO tb_customer VALUES (1, DEFAULT, 'ada', 'live');
  INSERT INTO tb_order VALUES (1, DEFAULT, 1, 10), (2, DEFAULT, 1, 20);
  INSERT INTO tb_order_status VALUES (1, DEFAULT, 1, 'closed'), (2, DEFAULT, 2, 'closed');
  SELECT tviews.pg_tviews_create('tv_order', $$
    SELECT o.pk_order, o.id, o.fk_customer,
           jsonb_build_object('total', o.total, 'status', s.status,
                              'customer', jsonb_build_object('name', c.name)) AS data
    FROM tb_order o JOIN tb_order_status s ON s.fk_order = o.pk_order
    JOIN tb_customer c ON c.pk_customer = o.fk_customer $$,
    jsonb_build_object('tiers', jsonb_build_object('cold_tablespace', 'pg_default', 'settled',
      jsonb_build_array(jsonb_build_object('path', 'status', 'in', jsonb_build_array('closed'))))));
}

teardown
{
  DROP TABLE tv_order;
  DROP EXTENSION pg_tviews CASCADE;
  DROP TABLE tb_order_status, tb_order, tb_customer;
}

# Reopens order 1: its row is promoted.
session promoter
step p_begin  { BEGIN; }
step p_reopen { UPDATE tb_order_status SET status = 'open' WHERE fk_order = 1; }
step p_commit { COMMIT; }

# Refreshes order 1 (and 2) another way.
session refresher
step r_begin     { BEGIN; }
step r_recompute { SET LOCAL pg_tviews.direct_patch_enabled = off; }
step r_t04       { SET LOCAL pg_tviews.test_mutant = 'T04'; }
step r_rename    { UPDATE tb_customer SET name = 'ada!' WHERE pk_customer = 1; }
step r_total     { UPDATE tb_order SET total = 11 WHERE pk_order = 1; }
step r_commit    { COMMIT; }
step r_check
{
  SELECT coalesce(t.pk_order, v.pk_order) AS pk_order, t.tviews_tier AS tier,
         t.data = v.data AS fresh
  FROM tv_order t FULL JOIN tviews.public__tv_order v USING (pk_order) ORDER BY 1;
}

# The fan-out waits for the promoted row.
permutation p_begin p_reopen r_begin r_rename p_commit r_commit r_check
# The entity patch waits for it.
permutation p_begin p_reopen r_begin r_total p_commit r_commit r_check
# The recompute waits for it.
permutation p_begin p_reopen r_begin r_recompute r_rename p_commit r_commit r_check
# The refresher first: the promotion waits, and writes what the refresher wrote.
permutation r_begin r_rename p_begin p_reopen r_commit p_commit r_check
permutation r_begin r_total p_begin p_reopen r_commit p_commit r_check

# Mutant T04, the patches without the re-read: the fan-out and the entity patch
# leave order 1 stale.
permutation p_begin p_reopen r_begin r_t04 r_rename p_commit r_commit r_check
permutation p_begin p_reopen r_begin r_t04 r_total p_commit r_commit r_check
