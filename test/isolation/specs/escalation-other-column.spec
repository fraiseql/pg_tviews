# An escalated value lock covers the column it escalated on, not the relation:
# a bulk write that changes the children of many parents locks tv_child's
# fk_parent values whole, and a refresh that looks tv_child rows up by fk_tag
# (a tag created meanwhile) goes on. A refresh by fk_parent waits for it, and
# a full refresh of a TVIEW reading tv_child still waits for every column.

setup
{
  CREATE EXTENSION IF NOT EXISTS jsonb_delta;
  CREATE EXTENSION pg_tviews;
  CREATE TABLE tb_parent (pk_parent int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                          name text);
  CREATE TABLE tb_tag (pk_tag int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                       name text);
  CREATE TABLE tb_child (pk_child int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                         fk_parent int NOT NULL REFERENCES tb_parent,
                         fk_tag int NOT NULL REFERENCES tb_tag, label text);
  INSERT INTO tb_parent (pk_parent, name) SELECT g, 'p' || g FROM generate_series(1, 20) g;
  INSERT INTO tb_tag (pk_tag, name) VALUES (1, 't1');
  INSERT INTO tb_child (pk_child, fk_parent, fk_tag, label)
    SELECT g, g, 1, 'c' || g FROM generate_series(1, 20) g;
  SELECT tviews.pg_tviews_create('tv_child', $$
    SELECT c.pk_child, c.id, c.fk_parent, c.fk_tag, jsonb_build_object('label', c.label) AS data
    FROM tb_child c $$);
  SELECT tviews.pg_tviews_create('tv_parent', $$
    SELECT p.pk_parent, p.id, jsonb_build_object('name', p.name,
           'children', coalesce((SELECT jsonb_agg(c.data ORDER BY c.pk_child) FROM tv_child c
                                 WHERE c.fk_parent = p.pk_parent), '[]'::jsonb)) AS data
    FROM tb_parent p $$);
  SELECT tviews.pg_tviews_create('tv_tag', $$
    SELECT t.pk_tag, t.id, jsonb_build_object('name', t.name,
           'children', coalesce((SELECT jsonb_agg(c.data ORDER BY c.pk_child) FROM tv_child c
                                 WHERE c.fk_tag = t.pk_tag), '[]'::jsonb)) AS data
    FROM tb_tag t $$);
}

teardown
{
  DROP TABLE tv_tag, tv_parent, tv_child;
  DROP EXTENSION pg_tviews CASCADE;
  DROP TABLE tb_child, tb_tag, tb_parent;
}

session bulk
setup             { SET pg_tviews.lock_escalation_threshold = 4; }
step b_begin      { BEGIN; }
step b_relabel    { UPDATE tb_child SET label = label || '!' WHERE pk_child <= 10; }
step b_commit     { COMMIT; }

session other
setup             { SET lock_timeout = '3s'; }
step o_new_tag    { INSERT INTO tb_tag (pk_tag, name) VALUES (2, 't2'); }
step o_new_parent { INSERT INTO tb_parent (pk_parent, name) VALUES (21, 'p21'); }
step o_rebuild    { SELECT tviews.pg_tviews_refresh('tv_tag'); }

# By another column: no wait.
permutation b_begin b_relabel o_new_tag b_commit
# By the escalated column: waits, as before.
permutation b_begin b_relabel o_new_parent b_commit
# A full refresh reading tv_child waits for the bulk write's every column.
permutation b_begin b_relabel o_rebuild b_commit
