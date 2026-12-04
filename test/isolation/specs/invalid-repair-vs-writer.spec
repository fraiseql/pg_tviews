# tv_x is marked refused, so writes skip it; a re-registration repairs it while
# a writer changes a table it reads. Whichever commits first, tv_x ends holding
# the committed rows.

setup
{
  CREATE EXTENSION IF NOT EXISTS jsonb_delta;
  CREATE EXTENSION pg_tviews;
  CREATE TABLE tb_x (pk_x int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(), v int);
  INSERT INTO tb_x (pk_x, v) VALUES (1, 1), (2, 2);
  SELECT tviews.pg_tviews_create('tv_x', $$
    SELECT pk_x, id, jsonb_build_object('v', v) AS data FROM tb_x $$);
  UPDATE tviews.pg_tview_meta
     SET invalid = jsonb_build_object('refused:public.tv_x', jsonb_build_object('sqlstate', '0A000'))
   WHERE entity = 'x';
}

teardown
{
  DROP TABLE tv_x;
  DROP EXTENSION pg_tviews CASCADE;
  DROP TABLE tb_x;
}

session writer
step w_begin  { BEGIN; }
step w_write  { UPDATE tb_x SET v = v + 10 WHERE pk_x = 1; INSERT INTO tb_x (pk_x, v) VALUES (3, 3); }
step w_commit { COMMIT; }

session repairer
step r_begin  { BEGIN; }
step r_rereg  { SELECT tviews.pg_tviews_reregister('tv_x'); }
step r_commit { COMMIT; }

session checker
step c_check
{
  SELECT t.pk_x, t.data = v.data AS fresh, (SELECT invalid::text FROM tviews.pg_tview_meta WHERE entity = 'x') AS marks
  FROM tviews.public__tv_x v FULL JOIN tv_x t USING (pk_x) ORDER BY 1;
}

permutation r_begin r_rereg w_begin w_write r_commit w_commit c_check
permutation w_begin w_write r_begin r_rereg w_commit r_commit c_check
