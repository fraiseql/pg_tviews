# A write whose TVIEW refreshes in full (a table no cascade reaches, under the
# full_refresh policy) locks every table the TVIEW joins as a whole. A writer
# that may not write one of them is refused (42501) before any lock: it cannot
# block that table's writers for its transaction. A writer allowed to write it,
# and the owner, go on as before.

setup
{
  CREATE EXTENSION IF NOT EXISTS jsonb_delta;
  CREATE EXTENSION pg_tviews;
  CREATE ROLE regress_full_writer;
  CREATE ROLE regress_full_user_writer;
  CREATE TABLE tb_flag (pk_flag int PRIMARY KEY, on_off boolean NOT NULL);
  CREATE TABLE tb_user (pk_user int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                        name text);
  CREATE TABLE tb_item (pk_item int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                        fk_user int NOT NULL REFERENCES tb_user, name text);
  INSERT INTO tb_flag VALUES (1, true);
  INSERT INTO tb_user (pk_user, name) VALUES (1, 'u');
  INSERT INTO tb_item (pk_item, fk_user, name) VALUES (1, 1, 'a'), (2, 1, 'b');
  SELECT tviews.pg_tviews_create_or_replace('tv_item', $$
    SELECT i.pk_item, i.id, i.fk_user, jsonb_build_object('name', i.name, 'user', u.name,
           'flags', (SELECT count(*) FROM tb_flag WHERE on_off)) AS data
    FROM tb_item i JOIN tb_user u ON u.pk_user = i.fk_user $$,
    jsonb_build_object('uncascaded_policy', 'full_refresh'));
  GRANT INSERT ON tb_flag TO regress_full_writer, regress_full_user_writer;
  GRANT INSERT ON tb_user TO regress_full_user_writer;
}

teardown
{
  DROP TABLE tv_item;
  DROP EXTENSION pg_tviews CASCADE;
  DROP TABLE tb_item, tb_user, tb_flag;
  DROP ROLE regress_full_writer, regress_full_user_writer;
}

session writer
setup             { SET ROLE regress_full_writer; }
step w_begin      { BEGIN; }
step w_flag       { INSERT INTO tb_flag VALUES (2, true); }
step w_rollback   { ROLLBACK; }

session user_writer
setup             { SET ROLE regress_full_user_writer; }
step u_begin      { BEGIN; }
step u_flag       { INSERT INTO tb_flag VALUES (4, true); }
step u_commit     { COMMIT; }

session owner
setup             { SET lock_timeout = '2s'; }
step o_begin      { BEGIN; }
step o_flag       { INSERT INTO tb_flag VALUES (3, true); }
step o_user       { INSERT INTO tb_user (pk_user, name) VALUES (9, 'new'); }
step o_commit     { COMMIT; }
step o_count      { SELECT data->>'flags' AS flags FROM tv_item WHERE pk_item = 1; }

# Refused, so the owner's write of a user no item reads never waits.
permutation w_begin w_flag o_user w_rollback o_count
# A writer that may write tb_user locks it whole, as before: the insert waits.
permutation u_begin u_flag o_user u_commit o_count
# The owner's own full refresh.
permutation o_begin o_flag o_commit o_count
