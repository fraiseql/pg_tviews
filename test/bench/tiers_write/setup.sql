-- Orders (90 % closed, the settled status) under a TVIEW read by a customer TVIEW
-- that summarizes its orders (ADR 0318: a reader of a tiered TVIEW). Run with
-- -v tiered=true for the tiered copy, -v tiered=false for the plain one.
SET client_min_messages TO warning;
CREATE EXTENSION IF NOT EXISTS jsonb_delta;
CREATE EXTENSION IF NOT EXISTS pg_tviews;
CREATE TABLE tb_customer (pk_customer int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                          name text NOT NULL);
CREATE TABLE tb_order (pk_order int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                       fk_customer int NOT NULL REFERENCES tb_customer, status text NOT NULL,
                       total int NOT NULL, note text NOT NULL);
CREATE INDEX ON tb_order (fk_customer);
INSERT INTO tb_customer (pk_customer, name) SELECT g, 'customer ' || g FROM generate_series(1, 1000) g;
INSERT INTO tb_order (pk_order, fk_customer, status, total, note)
SELECT g, 1 + g % 1000, CASE WHEN g % 10 = 0 THEN 'open' ELSE 'closed' END, g % 500, repeat('note ', 20)
FROM generate_series(1, 100000) g;
SELECT tviews.pg_tviews_create('tv_order', $$
    SELECT o.pk_order, o.id, o.fk_customer,
           jsonb_build_object('status', o.status, 'total', o.total, 'note', o.note) AS data
    FROM tb_order o $$,
    CASE WHEN :tiered THEN jsonb_build_object('tiers', jsonb_build_object(
        'cold_tablespace', 'pg_default', 'settled',
        jsonb_build_array(jsonb_build_object('path', 'status', 'in', jsonb_build_array('closed')))))
    ELSE '{}' END);
SELECT tviews.pg_tviews_create('tv_customer', $$
    SELECT c.pk_customer, c.id,
           jsonb_build_object('name', c.name,
               'open', (SELECT count(*) FROM tv_order o
                        WHERE o.fk_customer = c.pk_customer AND o.data->>'status' = 'open'),
               'total', (SELECT sum((o.data->>'total')::int) FROM tv_order o
                         WHERE o.fk_customer = c.pk_customer)) AS data
    FROM tb_customer c $$);
VACUUM ANALYZE;
