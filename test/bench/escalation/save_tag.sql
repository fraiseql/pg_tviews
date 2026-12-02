-- A new tag (a link change: its refresh locks the fk_tag values it reads), then gone.
\set k random(1000000, 1999999999)
BEGIN;
INSERT INTO tb_tag (pk_tag, name) VALUES (:k, 'n') ON CONFLICT DO NOTHING;
DELETE FROM tb_tag WHERE pk_tag = :k;
COMMIT;
