# A READ COMMITTED transaction locks a tiered TVIEW's row FOR UPDATE while a
# promotion moves it from __cold to __hot (ADR 0318, T1). PostgreSQL's own
# cross-partition UPDATE would make the locker fail with 40001 ("tuple to be
# locked was already moved to another partition"); a DELETE + INSERT makes the
# row it waited for simply gone: the locker gets no row, and no error. Locked
# again in a new statement, it finds the row in __hot.

setup
{
  CREATE EXTENSION IF NOT EXISTS jsonb_delta;
  CREATE EXTENSION pg_tviews;
  CREATE TABLE tb_order (pk_order int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                         status text NOT NULL);
  INSERT INTO tb_order VALUES (1, DEFAULT, 'closed');
  SELECT tviews.pg_tviews_create('tv_order', $$
    SELECT o.pk_order, o.id, jsonb_build_object('status', o.status) AS data FROM tb_order o $$,
    jsonb_build_object('tiers', jsonb_build_object('cold_tablespace', 'pg_default', 'settled',
      jsonb_build_array(jsonb_build_object('path', 'status', 'in', jsonb_build_array('closed'))))));
}

teardown
{
  DROP TABLE tv_order;
  DROP EXTENSION pg_tviews CASCADE;
  DROP TABLE tb_order;
}

session promoter
step p_begin  { BEGIN; }
step p_reopen { UPDATE tb_order SET status = 'open' WHERE pk_order = 1; }
step p_commit { COMMIT; }

session locker
step l_begin  { BEGIN; }
step l_lock   { SELECT pk_order, tviews_tier, data->>'status' AS status FROM tv_order WHERE pk_order = 1 FOR UPDATE; }
step l_commit { COMMIT; }

permutation p_begin p_reopen l_begin l_lock p_commit l_lock l_commit
