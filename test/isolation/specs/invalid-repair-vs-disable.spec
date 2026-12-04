# A repair of tv_x runs while another session disables the triggers on the
# table it reads. Either the DISABLE waits for the repair and its mark is set
# after it, or the repair waits for the DISABLE and refuses: never a repaired
# TVIEW with its triggers off.

setup
{
  CREATE EXTENSION IF NOT EXISTS jsonb_delta;
  CREATE EXTENSION pg_tviews;
  CREATE TABLE tb_x (pk_x int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(), v int);
  INSERT INTO tb_x (pk_x, v) VALUES (1, 1);
  SELECT tviews.pg_tviews_create('tv_x', $$
    SELECT pk_x, id, jsonb_build_object('v', v) AS data FROM tb_x $$);
  ALTER TABLE tb_x DISABLE TRIGGER USER;
  ALTER TABLE tb_x ENABLE TRIGGER USER;
}

teardown
{
  ALTER TABLE tb_x ENABLE TRIGGER USER;
  DROP TABLE tv_x;
  DROP EXTENSION pg_tviews CASCADE;
  DROP TABLE tb_x;
}

session repairer
step r_begin  { BEGIN; }
step r_repair { SELECT tviews.pg_tviews_refresh('tv_x') IS NOT NULL AS repaired; }
step r_commit { COMMIT; }

session disabler
step d_begin   { BEGIN; }
step d_disable { ALTER TABLE tb_x DISABLE TRIGGER USER; }
step d_commit  { COMMIT; }

session checker
step c_marks { SELECT invalid ? 'triggers_disabled:public.tb_x' AS marked FROM tviews.pg_tview_meta WHERE entity = 'x'; }

permutation r_begin r_repair d_disable r_commit c_marks
permutation d_begin d_disable r_repair d_commit c_marks
