-- tv_child is read by tv_parent through fk_parent and by tv_tag through fk_tag.
-- A bulk write relabelling children of many parents escalates its locks on
-- tv_child's fk_parent values; saves of tags look tv_child up by fk_tag.
CREATE EXTENSION IF NOT EXISTS jsonb_delta;
CREATE EXTENSION IF NOT EXISTS pg_tviews;
CREATE TABLE tb_parent (pk_parent int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                        name text);
CREATE TABLE tb_tag (pk_tag int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                     name text);
CREATE TABLE tb_child (pk_child int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                       fk_parent int NOT NULL REFERENCES tb_parent,
                       fk_tag int NOT NULL REFERENCES tb_tag, label text);
CREATE INDEX ON tb_child (fk_parent);
CREATE INDEX ON tb_child (fk_tag);
INSERT INTO tb_parent (pk_parent, name) SELECT g, 'p' || g FROM generate_series(1, 2000) g;
INSERT INTO tb_tag (pk_tag, name) SELECT g, 't' || g FROM generate_series(1, 10) g;
INSERT INTO tb_child (pk_child, fk_parent, fk_tag, label)
  SELECT g, g, 1 + g % 10, 'c' || g FROM generate_series(1, 2000) g;
SELECT tviews.pg_tviews_create('tv_child', $$
  SELECT c.pk_child, c.id, c.fk_parent, c.fk_tag, jsonb_build_object('label', c.label) AS data
  FROM tb_child c $$);
CREATE INDEX ON tv_child (fk_parent);
CREATE INDEX ON tv_child (fk_tag);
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
