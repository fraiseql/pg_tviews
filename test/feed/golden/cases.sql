-- Golden change-feed payloads (docs/user-guides/change-feed.md#golden-payloads).
--
-- Everything above the first `-- case:` line is the setup, run once on a fresh
-- database. Each case then runs in a session of its own that LISTENs on
-- tviews_changes with `pg_tviews.publish_changes = rows`, in file order, and
-- payloads.jsonl records the messages it received. Cases build on the rows the
-- earlier ones left.
--
-- Ids are fixed: uid('p1') is post 1's id, 00000000-0000-0000-0000-b00000000001
-- (a user's ids start with a, a post's with b, a comment's with c, a note's with d,
-- a blog post's with e, an account's with f).

CREATE FUNCTION uid(name text) RETURNS uuid LANGUAGE sql IMMUTABLE AS $$
    SELECT ('00000000-0000-0000-0000-' || translate(left(name, 1), 'upcnba', 'abcdef')
            || lpad(substr(name, 2), 11, '0'))::uuid $$;

-- Users, their posts, and comments on the posts: Comment has two references
-- (fk_post, fk_author), Post one (fk_author).
CREATE TABLE tb_user (pk_user int PRIMARY KEY, id uuid NOT NULL UNIQUE, name text NOT NULL);
CREATE TABLE tb_post (pk_post int PRIMARY KEY, id uuid NOT NULL UNIQUE,
                      fk_author int NOT NULL REFERENCES tb_user, title text NOT NULL);
CREATE TABLE tb_comment (pk_comment int PRIMARY KEY, id uuid NOT NULL UNIQUE,
                         fk_post int NOT NULL REFERENCES tb_post ON DELETE CASCADE,
                         fk_author int NOT NULL REFERENCES tb_user, body text NOT NULL);
INSERT INTO tb_user VALUES (1, uid('u1'), 'ann'), (2, uid('u2'), 'bob');
INSERT INTO tb_post VALUES (1, uid('p1'), 1, 'one'), (2, uid('p2'), 2, 'two');
INSERT INTO tb_comment VALUES (1, uid('c1'), 1, 2, 'first'), (2, uid('c2'), 1, 1, 'second');

SELECT tviews.pg_tviews_create('tv_user', $$
    SELECT u.pk_user, u.id, jsonb_build_object('id', u.id, 'name', u.name) AS data
    FROM tb_user u $$);
SELECT tviews.pg_tviews_create('tv_post', $$
    SELECT p.pk_post, p.id, p.fk_author,
           jsonb_build_object('id', p.id, 'title', p.title, 'author', u.data) AS data
    FROM tb_post p JOIN tv_user u ON u.pk_user = p.fk_author $$);
SELECT tviews.pg_tviews_create('tv_comment', $$
    SELECT c.pk_comment, c.id, c.fk_post, c.fk_author,
           jsonb_build_object('id', c.id, 'body', c.body,
                              'author', jsonb_build_object('name', u.name)) AS data
    FROM tb_comment c JOIN tb_user u ON u.pk_user = c.fk_author $$);

-- A two-word entity: its type is BlogPost.
CREATE TABLE tb_blog_post (pk_blog_post int PRIMARY KEY, id uuid NOT NULL UNIQUE,
                           title text NOT NULL);
SELECT tviews.pg_tviews_create('tv_blog_post', $$
    SELECT b.pk_blog_post, b.id, jsonb_build_object('id', b.id, 'title', b.title) AS data
    FROM tb_blog_post b $$);

-- A TVIEW whose `typename` option names its type.
CREATE TABLE tb_account (pk_account int PRIMARY KEY, id uuid NOT NULL UNIQUE,
                         handle text NOT NULL);
SELECT tviews.pg_tviews_create('tv_account', $$
    SELECT a.pk_account, a.id, jsonb_build_object('id', a.id, 'handle', a.handle) AS data
    FROM tb_account a $$, '{"typename": "Member"}');

-- A TVIEW without an id column: its rows cannot be listed.
CREATE TABLE tb_audit (pk_audit int PRIMARY KEY, what text NOT NULL);
INSERT INTO tb_audit VALUES (1, 'created');
SELECT tviews.pg_tviews_create('tv_audit', $$
    SELECT a.pk_audit, jsonb_build_object('what', a.what) AS data FROM tb_audit a $$);

-- A child of a TVIEW without an id column: its collection's parents cannot be listed.
CREATE TABLE tb_tag (pk_tag int PRIMARY KEY, label text NOT NULL);
CREATE TABLE tb_note (pk_note int PRIMARY KEY, id uuid NOT NULL UNIQUE,
                      fk_tag int NOT NULL REFERENCES tb_tag, body text NOT NULL);
INSERT INTO tb_tag VALUES (1, 'x');
INSERT INTO tb_note VALUES (1, uid('n1'), 1, 'b');
SELECT tviews.pg_tviews_create('tv_tag', $$
    SELECT t.pk_tag, jsonb_build_object('label', t.label) AS data FROM tb_tag t $$);
SELECT tviews.pg_tviews_create('tv_note', $$
    SELECT n.pk_note, n.id, n.fk_tag, jsonb_build_object('id', n.id, 'body', n.body) AS data
    FROM tb_note n $$);

-- case: u_insert
-- A row inserted: its id in `u`.
INSERT INTO tb_user VALUES (3, uid('u3'), 'cy');

-- case: u_update
-- A row updated: its id in `u`, as for an insert.
UPDATE tb_user SET name = 'cyd' WHERE pk_user = 3;

-- case: d_delete
-- A row deleted: its id in `d`.
DELETE FROM tb_user WHERE pk_user = 3;

-- case: type_pascal_case
-- The type of entity blog_post is BlogPost.
INSERT INTO tb_blog_post VALUES (1, uid('b1'), 'hello');

-- case: type_option
-- The `typename` option names the type.
INSERT INTO tb_account VALUES (1, uid('a1'), 'ann');

-- case: c_insert
-- A comment added to post 1: its collections, though no row of post 1 changed.
INSERT INTO tb_comment VALUES (3, uid('c3'), 1, 1, 'third');

-- case: c_move
-- A comment moved from post 1 to post 2: both collections, the new parent first.
UPDATE tb_comment SET fk_post = 2 WHERE pk_comment = 1;

-- case: c_edit
-- A comment edited: the collections it is in.
UPDATE tb_comment SET body = 'edited' WHERE pk_comment = 1;

-- case: c_delete
-- A comment deleted: the collections it was in.
DELETE FROM tb_comment WHERE pk_comment = 2;

-- case: c_fan_out
-- An author renamed: the user, the post and the comments that embed the name, and
-- the collections of each of those rows.
UPDATE tb_user SET name = 'bobby' WHERE pk_user = 2;

-- case: c_new_parent
-- A post and its first comment in one transaction: the new post is named once the
-- flush has it.
BEGIN;
INSERT INTO tb_post VALUES (3, uid('p3'), 1, 'three');
INSERT INTO tb_comment VALUES (4, uid('c4'), 3, 1, 'fourth');
COMMIT;

-- case: c_parent_deleted
-- A post deleted with its comments: the comments name its collection; its own row
-- tag evicts its results anyway.
DELETE FROM tb_post WHERE pk_post = 3;

-- case: net_insert_delete
-- Inserted and deleted in one transaction: nothing to publish, no message.
BEGIN;
INSERT INTO tb_user VALUES (4, uid('u4'), 'dee');
DELETE FROM tb_user WHERE pk_user = 4;
COMMIT;

-- case: net_delete_insert
-- Deleted and inserted again in one transaction: in `u`.
BEGIN;
DELETE FROM tb_blog_post WHERE pk_blog_post = 1;
INSERT INTO tb_blog_post VALUES (1, uid('b1'), 'hello again');
COMMIT;

-- case: net_written_twice
-- Written twice in one transaction: listed once.
BEGIN;
UPDATE tb_blog_post SET title = 'one' WHERE pk_blog_post = 1;
UPDATE tb_blog_post SET title = 'two' WHERE pk_blog_post = 1;
COMMIT;

-- case: savepoint_rolled_back
-- A savepoint rolled back publishes nothing for its rows.
BEGIN;
INSERT INTO tb_blog_post VALUES (2, uid('b2'), 'kept');
SAVEPOINT s;
INSERT INTO tb_blog_post VALUES (3, uid('b3'), 'rolled back');
ROLLBACK TO SAVEPOINT s;
COMMIT;

-- case: t_no_id
-- A TVIEW without an id column: its type in `t`.
UPDATE tb_audit SET what = 'changed' WHERE pk_audit = 1;

-- case: t_parent_not_listable
-- A child whose parent has no id column: the child type in `t`, no `c`.
UPDATE tb_note SET body = 'c' WHERE pk_note = 1;

-- case: t_rebuilt
-- A TVIEW rebuilt whole: its type in `t`, its rows not listed.
SELECT tviews.pg_tviews_refresh('blog_post');

-- case: t_past_the_cap
-- 2,000 rows in one transaction: 8 messages carry ids, as many as fit, and the
-- type of the ids left over is named in `t` of the last one. One row per statement:
-- the rows of one statement are listed in no set order, and here which ids fit
-- depends on it.
DO $$
BEGIN
    FOR g IN 1000..2999 LOOP
        INSERT INTO tb_blog_post VALUES (g, uid('b' || g), 'bulk');
    END LOOP;
END $$;

-- case: types_mode
-- `types`: the changed types only, in `t`.
SET pg_tviews.publish_changes = types;
UPDATE tb_comment SET body = 'again' WHERE pk_comment = 1;

-- case: off
-- `off`: no message.
SET pg_tviews.publish_changes = off;
UPDATE tb_comment SET body = 'unpublished' WHERE pk_comment = 1;
