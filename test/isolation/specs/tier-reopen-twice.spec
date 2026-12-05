# Two transactions each make the same cold row of a tiered TVIEW unsettled, one
# through the order's status, one through its customer's state, so both promote
# it (ADR 0318: DELETE + INSERT under the row and key locks). The second waits
# for the first and must then find the row in __hot, not move it twice: after
# both commit the TVIEW is fresh, every row of one identity once, in __hot.

setup
{
  CREATE EXTENSION IF NOT EXISTS jsonb_delta;
  CREATE EXTENSION pg_tviews;
  CREATE TABLE tb_customer (pk_customer int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                            name text NOT NULL, state text NOT NULL);
  CREATE TABLE tb_order (pk_order int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                         fk_customer int NOT NULL REFERENCES tb_customer, status text NOT NULL);
  INSERT INTO tb_customer VALUES (1, DEFAULT, 'ada', 'archived');
  INSERT INTO tb_order VALUES (1, DEFAULT, 1, 'closed'), (2, DEFAULT, 1, 'closed');
  SELECT tviews.pg_tviews_create('tv_order', $$
    SELECT o.pk_order, o.id, o.fk_customer,
           jsonb_build_object('status', o.status,
                              'customer', jsonb_build_object('name', c.name, 'state', c.state)) AS data
    FROM tb_order o JOIN tb_customer c ON c.pk_customer = o.fk_customer $$,
    jsonb_build_object('tiers', jsonb_build_object('cold_tablespace', 'pg_default', 'settled',
      jsonb_build_array(jsonb_build_object('path', 'status', 'in', jsonb_build_array('closed')),
                        jsonb_build_object('path', 'customer.state', 'in', jsonb_build_array('archived'))))));
}

teardown
{
  DROP TABLE tv_order;
  DROP EXTENSION pg_tviews CASCADE;
  DROP TABLE tb_order, tb_customer;
}

# Reopens order 1.
session order
step o_begin     { BEGIN; }
step o_recompute { SET LOCAL pg_tviews.direct_patch_enabled = off; }
step o_reopen    { UPDATE tb_order SET status = 'open' WHERE pk_order = 1; }
step o_commit    { COMMIT; }

# Brings customer 1 back: both orders unsettled.
session customer
step c_begin     { BEGIN; }
step c_recompute { SET LOCAL pg_tviews.direct_patch_enabled = off; }
step c_revive    { UPDATE tb_customer SET state = 'live' WHERE pk_customer = 1; }
step c_commit    { COMMIT; }
step c_check
{
  SELECT coalesce(t.pk_order, v.pk_order) AS pk_order, t.tviews_tier AS tier,
         t.data = v.data AS fresh
  FROM tv_order t FULL JOIN tviews.public__tv_order v USING (pk_order) ORDER BY 1;
}

permutation o_begin o_reopen c_begin c_revive o_commit c_commit c_check
permutation c_begin c_revive o_begin o_reopen c_commit o_commit c_check
permutation o_begin o_recompute o_reopen c_begin c_recompute c_revive o_commit c_commit c_check
permutation c_begin c_recompute c_revive o_begin o_recompute o_reopen c_commit o_commit c_check
