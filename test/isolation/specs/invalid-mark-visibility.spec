# A mark committed by another session is seen at the next read: a session that
# read the TVIEW before (its cache warm) raises after, and so does one whose
# REPEATABLE READ snapshot was taken before the mark, then a new transaction.

setup
{
  CREATE EXTENSION IF NOT EXISTS jsonb_delta;
  CREATE EXTENSION pg_tviews;
  CREATE TABLE tb_x (pk_x int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(), v int);
  INSERT INTO tb_x (pk_x, v) VALUES (1, 1);
  SELECT tviews.pg_tviews_create('tv_x', $$
    SELECT pk_x, id, jsonb_build_object('v', v) AS data FROM tb_x $$);
}

teardown
{
  DROP TABLE tv_x;
  DROP EXTENSION pg_tviews CASCADE;
  DROP TABLE tb_x;
}

session reader
step a_read     { SELECT count(*) FROM tv_x; }
step a_rr       { BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT count(*) FROM tv_x; }
step a_rollback { ROLLBACK; }

session marker
step b_disable  { ALTER TABLE tb_x DISABLE TRIGGER USER; }

permutation a_read b_disable a_read
permutation a_rr b_disable a_read a_rollback a_read
