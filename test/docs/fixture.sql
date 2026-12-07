-- The setup a page marked <!-- doc-sql: fixture --> works on (test/docs/run_doc_sql.sh):
-- pg_tviews installed, its schema on the search path, and the quickstart's two
-- TVIEWs, tv_user and tv_post, over tb_user and tb_post, with a few rows.
CREATE EXTENSION IF NOT EXISTS pg_tviews CASCADE;
SET search_path = "$user", public, tviews;

CREATE TABLE tb_user (
    pk_user BIGSERIAL PRIMARY KEY,
    id UUID NOT NULL DEFAULT gen_random_uuid(),
    identifier TEXT UNIQUE,
    name TEXT NOT NULL,
    email TEXT UNIQUE,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE TABLE tb_post (
    pk_post BIGSERIAL PRIMARY KEY,
    id UUID NOT NULL DEFAULT gen_random_uuid(),
    identifier TEXT UNIQUE,
    title TEXT NOT NULL,
    content TEXT,
    fk_user BIGINT NOT NULL REFERENCES tb_user (pk_user),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX ON tb_post (fk_user);

INSERT INTO tb_user (identifier, name, email)
VALUES ('alice', 'Alice Johnson', 'alice@example.com'),
       ('bob', 'Bob Smith', 'bob@example.com');
INSERT INTO tb_post (identifier, title, content, fk_user)
VALUES ('hello-world', 'Hello World', 'Welcome to my blog!', 1),
       ('bobs-first-post', 'Bob''s First Post', 'Hello from Bob!', 2);

CREATE TABLE tv_user AS
SELECT u.pk_user, u.id, u.identifier,
       jsonb_build_object('id', u.id, 'identifier', u.identifier, 'name', u.name,
                          'email', u.email) AS data
FROM tb_user u;

CREATE TABLE tv_post AS
SELECT p.pk_post, p.id, p.identifier, p.fk_user, u.id AS user_id,
       jsonb_build_object('id', p.id, 'identifier', p.identifier, 'title', p.title,
                          'content', p.content,
                          'author', jsonb_build_object('id', u.id, 'name', u.name)) AS data
FROM tb_post p
JOIN tb_user u ON p.fk_user = u.pk_user;
