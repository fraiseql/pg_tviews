-- Two copies of one schema: tb_ev_part is partitioned (4 range partitions),
-- tb_ev_plain is not. A TVIEW over the categories reads each event table
-- through tb_item, so a write to an event table is mapped to category keys
-- by a query (`mapped`): on a partitioned table, one row at a time.
SET client_min_messages TO WARNING;
CREATE EXTENSION IF NOT EXISTS jsonb_delta;
CREATE EXTENSION IF NOT EXISTS pg_tviews;
CREATE TABLE tb_cat (pk_cat int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(), name text);
INSERT INTO tb_cat (pk_cat, name) SELECT g, 'cat ' || g FROM generate_series(1, 100) g;
CREATE TABLE tb_item (pk_item int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                      fk_cat int NOT NULL REFERENCES tb_cat);
INSERT INTO tb_item (pk_item, fk_cat) SELECT g, 1 + g % 100 FROM generate_series(1, 1000) g;
CREATE INDEX ON tb_item (fk_cat);

CREATE TABLE tb_ev_part (pk_ev_part int NOT NULL, id uuid NOT NULL DEFAULT gen_random_uuid(),
                         fk_item int NOT NULL REFERENCES tb_item, v int, PRIMARY KEY (pk_ev_part))
    PARTITION BY RANGE (pk_ev_part);
CREATE TABLE tb_ev_part_1 PARTITION OF tb_ev_part FOR VALUES FROM (0) TO (25000);
CREATE TABLE tb_ev_part_2 PARTITION OF tb_ev_part FOR VALUES FROM (25000) TO (50000);
CREATE TABLE tb_ev_part_3 PARTITION OF tb_ev_part FOR VALUES FROM (50000) TO (75000);
CREATE TABLE tb_ev_part_4 PARTITION OF tb_ev_part FOR VALUES FROM (75000) TO (100000);
CREATE INDEX ON tb_ev_part (fk_item);
CREATE TABLE tb_ev_plain (pk_ev_plain int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                          fk_item int NOT NULL REFERENCES tb_item, v int);
CREATE INDEX ON tb_ev_plain (fk_item);

SELECT tviews.pg_tviews_create('tv_catpart', $d$
    SELECT c.pk_cat AS pk_catpart, c.id, jsonb_build_object('name', c.name, 'events',
        (SELECT jsonb_agg(e.v ORDER BY e.pk_ev_part) FROM tb_ev_part e
         JOIN tb_item i ON i.pk_item = e.fk_item WHERE i.fk_cat = c.pk_cat)) AS data
    FROM tb_cat c $d$);
SELECT tviews.pg_tviews_create('tv_catplain', $d$
    SELECT c.pk_cat AS pk_catplain, c.id, jsonb_build_object('name', c.name, 'events',
        (SELECT jsonb_agg(e.v ORDER BY e.pk_ev_plain) FROM tb_ev_plain e
         JOIN tb_item i ON i.pk_item = e.fk_item WHERE i.fk_cat = c.pk_cat)) AS data
    FROM tb_cat c $d$);
