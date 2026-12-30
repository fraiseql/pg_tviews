# A TVIEW filtered by the document of the one it embeds: the posts of active
# users. Their status changes against posts inserted or re-pointed meanwhile. The
# rows a status change makes appear are not stored, so they are found through
# tb_post; the two sessions must still wait for each other, and leave no post of
# an active user missing and none of a banned one.

setup
{
  CREATE EXTENSION IF NOT EXISTS jsonb_delta;
  CREATE EXTENSION pg_tviews;
  CREATE TABLE tb_user (pk_user bigint PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                        status text);
  CREATE TABLE tb_post (pk_post bigint PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                        fk_user bigint NOT NULL REFERENCES tb_user);
  CREATE INDEX ON tb_post (fk_user);
  INSERT INTO tb_user (pk_user, status) VALUES (1, 'active'), (2, 'banned');
  INSERT INTO tb_post (pk_post, fk_user) VALUES (10, 1), (20, 2);
  SELECT tviews.pg_tviews_create('tv_user', $$
    SELECT u.pk_user, u.id, jsonb_build_object('status', u.status) AS data FROM tb_user u $$);
  SELECT tviews.pg_tviews_create('tv_post', $$
    SELECT p.pk_post, p.id, p.fk_user, jsonb_build_object('user', u.data) AS data
    FROM tb_post p JOIN tv_user u ON u.pk_user = p.fk_user
    WHERE u.data->>'status' = 'active' $$);
}

teardown
{
  DROP TABLE tv_post, tv_user;
  DROP EXTENSION pg_tviews CASCADE;
  DROP TABLE tb_post, tb_user;
}

session users
step u_begin   { BEGIN; }
step u_ban     { UPDATE tb_user SET status = 'banned' WHERE pk_user = 1; }
step u_unban   { UPDATE tb_user SET status = 'active' WHERE pk_user = 2; }
step u_commit  { COMMIT; }

session posts
step p_begin   { BEGIN; }
step p_insert  { INSERT INTO tb_post (pk_post, fk_user) VALUES (11, 1), (21, 2); }
step p_move    { UPDATE tb_post SET fk_user = 3 - fk_user; }
step p_commit  { COMMIT; }

session check
step c_check
{
  SELECT pk_post, t.data AS stored, v.data AS computed, t.data IS NOT DISTINCT FROM v.data AS fresh
  FROM tv_post t FULL JOIN tviews.public__tv_post v USING (pk_post) ORDER BY 1;
}

permutation u_begin u_ban p_insert u_commit c_check
permutation u_begin u_unban p_insert u_commit c_check
permutation p_begin p_insert u_unban p_commit c_check
permutation p_begin p_insert u_ban p_commit c_check
permutation u_begin u_unban p_move u_commit c_check
permutation p_begin p_move u_unban p_commit c_check
permutation p_begin p_move u_ban p_commit c_check
