# A transaction whose snapshot was taken while tv_x was marked still raises
# after another session repaired it and committed: the snapshot sees the rows
# the repair replaced (REPEATABLE READ and SERIALIZABLE). A snapshot taken after
# the repair reads.

setup
{
  CREATE EXTENSION IF NOT EXISTS jsonb_delta;
  CREATE EXTENSION pg_tviews;
  CREATE TABLE tb_x (pk_x int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(), v int);
  INSERT INTO tb_x (pk_x, v) VALUES (1, 1);
  SELECT tviews.pg_tviews_create('tv_x', $$
    SELECT pk_x, id, jsonb_build_object('v', v) AS data FROM tb_x $$);
  ALTER TABLE tb_x DISABLE TRIGGER USER;
  UPDATE tb_x SET v = 2;
  ALTER TABLE tb_x ENABLE TRIGGER USER;
}

teardown
{
  DROP TABLE tv_x;
  DROP EXTENSION pg_tviews CASCADE;
  DROP TABLE tb_x;
}

session reader
step a_rr     { BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1 AS snapshot; }
step a_ser    { BEGIN ISOLATION LEVEL SERIALIZABLE; SELECT 1 AS snapshot; }
step a_read   { SELECT data->>'v' AS v FROM tv_x; }
step a_commit { COMMIT; }

session repairer
step r_repair { SELECT tviews.pg_tviews_refresh('tv_x') IS NOT NULL AS repaired; }

permutation a_rr r_repair a_read a_commit a_read
permutation a_ser r_repair a_read a_commit a_read
permutation r_repair a_rr a_read a_commit
