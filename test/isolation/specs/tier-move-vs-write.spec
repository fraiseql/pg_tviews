# The move of settled rows (pg_tviews_move_settled, ADR 0318) against the other
# transactions that touch the same rows: a write of the moved order (each
# order), a reopen of it (a promotion), the delete of the order, a full refresh
# of the TVIEW, and a second move. The move never waits: a row another
# transaction holds is skipped. Every interleaving ends with the TVIEW fresh and
# one row per identity.

setup
{
  CREATE EXTENSION IF NOT EXISTS jsonb_delta;
  CREATE EXTENSION pg_tviews;
  CREATE TABLE tb_order (pk_order int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                         status text NOT NULL, total int);
  INSERT INTO tb_order VALUES (1, DEFAULT, 'open', 10), (2, DEFAULT, 'open', 20);
  SELECT tviews.pg_tviews_create('tv_order', $$
    SELECT o.pk_order, o.id, jsonb_build_object('status', o.status, 'total', o.total) AS data
    FROM tb_order o $$,
    jsonb_build_object('tiers', jsonb_build_object('cold_tablespace', 'pg_default', 'settled',
      jsonb_build_array(jsonb_build_object('path', 'status', 'in', jsonb_build_array('closed'))))));
  -- Settled, still hot: the move's to make.
  UPDATE tb_order SET status = 'closed';
}

teardown
{
  DROP TABLE tv_order;
  DROP EXTENSION pg_tviews CASCADE;
  DROP TABLE tb_order;
}

session mover
step m_begin  { BEGIN; }
step m_move   { SELECT tviews.pg_tviews_move_settled('tv_order'); }
step m_commit { COMMIT; }

session other
step o_begin   { BEGIN; }
step o_total   { UPDATE tb_order SET total = total + 1 WHERE pk_order = 1; }
step o_reopen  { UPDATE tb_order SET status = 'open' WHERE pk_order = 1; }
step o_delete  { DELETE FROM tb_order WHERE pk_order = 1; }
step o_refresh { SELECT tviews.pg_tviews_refresh('tv_order'); }
step o_move    { SELECT tviews.pg_tviews_move_settled('tv_order'); }
step o_commit  { COMMIT; }
step o_check
{
  SELECT coalesce(t.pk_order, v.pk_order) AS pk_order, t.tviews_tier AS tier,
         t.data = v.data AS fresh
  FROM tv_order t FULL JOIN tviews.public__tv_order v USING (pk_order) ORDER BY 1;
}

# A write after the move took the row: it waits, then finds the cold copy.
permutation m_begin m_move o_begin o_total m_commit o_commit o_check
# A write first: the move skips the row it holds.
permutation o_begin o_total m_begin m_move o_commit m_commit o_check
# A reopen after the move took the row, and before.
permutation m_begin m_move o_begin o_reopen m_commit o_commit o_check
permutation o_begin o_reopen m_begin m_move o_commit m_commit o_check
# The delete of the order, after and before.
permutation m_begin m_move o_begin o_delete m_commit o_commit o_check
permutation o_begin o_delete m_begin m_move o_commit m_commit o_check
# A full refresh: it waits for the move, or the move skips the TVIEW.
permutation m_begin m_move o_begin o_refresh m_commit o_commit o_check
permutation o_begin o_refresh m_begin m_move o_commit m_commit o_check
# Two moves: the second skips what the first holds.
permutation m_begin m_move o_begin o_move m_commit o_commit o_check
