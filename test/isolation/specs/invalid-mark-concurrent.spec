# Two sessions disable the triggers of two tables both tv_x and tv_y read (in
# opposite join orders): each marks both TVIEWs. Both marks end on both, and
# neither session deadlocks.

setup
{
  CREATE EXTENSION IF NOT EXISTS jsonb_delta;
  CREATE EXTENSION pg_tviews;
  CREATE TABLE tb_a (pk_a int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(), v int);
  CREATE TABLE tb_b (pk_b int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                     fk_a int REFERENCES tb_a);
  INSERT INTO tb_a (pk_a, v) VALUES (1, 1);
  INSERT INTO tb_b (pk_b, fk_a) VALUES (1, 1);
  SELECT tviews.pg_tviews_create('tv_x', $$
    SELECT a.pk_a AS pk_x, a.id, jsonb_build_object('n', (SELECT count(*) FROM tb_b b WHERE b.fk_a = a.pk_a)) AS data
    FROM tb_a a $$);
  SELECT tviews.pg_tviews_create('tv_y', $$
    SELECT b.pk_b AS pk_y, b.id, jsonb_build_object('v', a.v) AS data
    FROM tb_b b JOIN tb_a a ON a.pk_a = b.fk_a $$);
}

teardown
{
  ALTER TABLE tb_a ENABLE TRIGGER USER;
  ALTER TABLE tb_b ENABLE TRIGGER USER;
  DROP TABLE tv_y;
  DROP TABLE tv_x;
  DROP EXTENSION pg_tviews CASCADE;
  DROP TABLE tb_b;
  DROP TABLE tb_a;
}

session s1
step s1_begin  { BEGIN; }
step s1_a      { ALTER TABLE tb_a DISABLE TRIGGER USER; }
step s1_commit { COMMIT; }

session s2
step s2_begin  { BEGIN; }
step s2_b      { ALTER TABLE tb_b DISABLE TRIGGER USER; }
step s2_commit { COMMIT; }

session checker
step c_marks
{
  SELECT entity, (SELECT string_agg(k, ', ' ORDER BY k) FROM jsonb_object_keys(invalid) k) AS marks
  FROM tviews.pg_tview_meta ORDER BY entity;
}

permutation s1_begin s2_begin s1_a s2_b s1_commit s2_commit c_marks
permutation s1_begin s2_begin s2_b s1_a s2_commit s1_commit c_marks
