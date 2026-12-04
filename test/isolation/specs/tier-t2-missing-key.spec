# The move of settled rows (pg_tviews_move_settled, ADR 0318) holds a hot row
# it is about to move to __cold while a refresh of that row waits for it. Once
# the move commits, the row the refresher waited for is gone and its copy in
# __cold is not in the refresher's snapshot (T2): the refresher must find the
# copy and write it, whatever its engine. After both commit the TVIEW is fresh,
# with one row per identity, the moved row cold.

setup
{
  CREATE EXTENSION IF NOT EXISTS jsonb_delta;
  CREATE EXTENSION pg_tviews;
  CREATE TABLE tb_customer (pk_customer int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                            name text NOT NULL);
  CREATE TABLE tb_order (pk_order int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                         fk_customer int NOT NULL REFERENCES tb_customer, status text NOT NULL,
                         total int);
  INSERT INTO tb_customer VALUES (1, DEFAULT, 'ada');
  INSERT INTO tb_order VALUES (1, DEFAULT, 1, 'open', 10);
  SELECT tviews.pg_tviews_create('tv_order', $$
    SELECT o.pk_order, o.id, o.fk_customer,
           jsonb_build_object('status', o.status, 'total', o.total,
                              'customer', jsonb_build_object('name', c.name)) AS data
    FROM tb_order o JOIN tb_customer c ON c.pk_customer = o.fk_customer $$,
    jsonb_build_object('tiers', jsonb_build_object('cold_tablespace', 'pg_default', 'settled',
      jsonb_build_array(jsonb_build_object('path', 'status', 'in', jsonb_build_array('closed'))))));
  -- Settled, still hot: the move's to make.
  UPDATE tb_order SET status = 'closed' WHERE pk_order = 1;
}

teardown
{
  DROP TABLE tv_order;
  DROP EXTENSION pg_tviews CASCADE;
  DROP TABLE tb_order, tb_customer;
}

session mover
step m_begin  { BEGIN; }
step m_move   { SELECT tviews.pg_tviews_move_settled('tv_order'); }
step m_commit { COMMIT; }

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

# A fan-out patch waits for the moved row.
permutation m_begin m_move r_begin r_rename m_commit r_commit r_check
# An entity patch waits for it.
permutation m_begin m_move r_begin r_total m_commit r_commit r_check
# The recompute waits for it.
permutation m_begin m_move r_begin r_recompute r_total m_commit r_commit r_check
# The refresher first: the move skips the row it holds.
permutation r_begin r_total m_begin m_move r_commit m_commit r_check

# Mutant T04, the patches without the re-read: the moved row is left stale.
permutation m_begin m_move r_begin r_t04 r_rename m_commit r_commit r_check
permutation m_begin m_move r_begin r_t04 r_total m_commit r_commit r_check
