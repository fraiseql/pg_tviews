-- Concurrent differential fuzzer: what run.sh loads after the differential
-- harness (../../sql/differential/schema.sql). Adds the shapes of #263 (users who
-- comment on each other's posts, read by a join and by embedded TVIEWs), the
-- transaction generator the clients call, and the check the checker runs.

\set ON_ERROR_STOP on
SET client_min_messages TO WARNING;

-- ── #263: crossed fan-outs ──────────────────────────────────────────────────
CREATE TABLE tb_user (pk_user int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                      name text, bio text);
CREATE TABLE tb_post (pk_post int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                      fk_author int NOT NULL, title text);
CREATE TABLE tb_comment (pk_comment int GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
                         id uuid NOT NULL DEFAULT gen_random_uuid(),
                         fk_post int NOT NULL, fk_author int NOT NULL, content text);
INSERT INTO tb_user (pk_user, name, bio) SELECT g, 'u' || g, '' FROM generate_series(1, 8) g;
INSERT INTO tb_post (pk_post, fk_author, title) SELECT g, 1 + g % 8, 'p' || g FROM generate_series(1, 16) g;
-- every user comments on posts of the others
INSERT INTO tb_comment (fk_post, fk_author, content)
SELECT p, 1 + (p + a) % 8, 'c' || p || '_' || a FROM generate_series(1, 16) p, generate_series(1, 3) a;
CREATE INDEX ON tb_post (fk_author);
CREATE INDEX ON tb_comment (fk_post);
CREATE INDEX ON tb_comment (fk_author);

-- tv_post reads users twice through joins, grouped by its identity
SELECT harness_create('tv_post', 'pk_post', $$
  SELECT p.pk_post, p.id,
         jsonb_build_object('title', p.title,
           'author', jsonb_build_object('name', u.name, 'bio', u.bio),
           'comments', COALESCE(jsonb_agg(jsonb_build_object('content', c.content,
               'author', jsonb_build_object('name', cu.name, 'bio', cu.bio))
             ORDER BY c.pk_comment) FILTER (WHERE c.pk_comment IS NOT NULL), '[]')) AS data
  FROM tb_post p JOIN tb_user u ON u.pk_user = p.fk_author
  LEFT JOIN tb_comment c ON c.fk_post = p.pk_post
  LEFT JOIN tb_user cu ON cu.pk_user = c.fk_author
  GROUP BY p.pk_post, p.id, p.title, u.name, u.bio $$);
-- the same documents built from embedded TVIEWs
SELECT harness_create('tv_author', 'pk_author', $$
  SELECT u.pk_user AS pk_author, u.id, jsonb_build_object('name', u.name, 'bio', u.bio) AS data
  FROM tb_user u $$);
SELECT harness_create('tv_remark', 'pk_remark', $$
  SELECT c.pk_comment AS pk_remark, c.id, c.fk_post, c.fk_author AS fk_author,
         jsonb_build_object('content', c.content, 'author', a.data) AS data
  FROM tb_comment c JOIN tv_author a ON a.pk_author = c.fk_author $$);
SELECT harness_create('tv_article', 'pk_article', $$
  SELECT p.pk_post AS pk_article, p.id, p.fk_author,
         jsonb_build_object('title', p.title, 'author', a.data,
           'remarks', COALESCE((SELECT jsonb_agg(r.data ORDER BY r.pk_remark)
                                FROM tv_remark r WHERE r.fk_post = p.pk_post), '[]')) AS data
  FROM tb_post p JOIN tv_author a ON a.pk_author = p.fk_author $$);

-- A parent with no TVIEW of its own, its name copied into its members' rows: a
-- write to it queues fan-out patches only, no key and no patch of its own row (G3).
CREATE TABLE tb_fz_team (pk_fz_team int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                         name text);
CREATE TABLE tb_fz_member (pk_fz_member int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                           fk_fz_team int NOT NULL REFERENCES tb_fz_team, name text);
INSERT INTO tb_fz_team (pk_fz_team, name) SELECT g, 't' || g FROM generate_series(1, 4) g;
INSERT INTO tb_fz_member (pk_fz_member, fk_fz_team, name)
SELECT g, 1 + g % 4, 'm' || g FROM generate_series(1, 12) g;
CREATE INDEX ON tb_fz_member (fk_fz_team);
SELECT harness_create('tv_fz_member', 'pk_fz_member', $$
  SELECT m.pk_fz_member, m.id, m.fk_fz_team,
         jsonb_build_object('name', m.name, 'team', t.name) AS data
  FROM tb_fz_member m JOIN tb_fz_team t ON t.pk_fz_team = m.fk_fz_team $$);

-- A tiered TVIEW (ADR 0318): tickets of the teams, settled when closed, the
-- team's name copied in (a rename fans out into cold rows), and a TVIEW reading
-- it. Reopens promote rows, the move demotes them, both while others write.
CREATE TABLE tb_fz_ticket (pk_fz_ticket int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(),
                           fk_fz_team int NOT NULL REFERENCES tb_fz_team, status text NOT NULL,
                           points int NOT NULL);
INSERT INTO tb_fz_ticket (pk_fz_ticket, fk_fz_team, status, points)
SELECT g, 1 + g % 4, CASE WHEN g % 3 = 0 THEN 'open' ELSE 'closed' END, g FROM generate_series(1, 24) g;
CREATE INDEX ON tb_fz_ticket (fk_fz_team);
SELECT harness_create('tv_fz_ticket', 'pk_fz_ticket', $$
  SELECT k.pk_fz_ticket, k.id, k.fk_fz_team,
         jsonb_build_object('status', k.status, 'points', k.points, 'team', t.name) AS data
  FROM tb_fz_ticket k JOIN tb_fz_team t ON t.pk_fz_team = k.fk_fz_team $$,
  options => '{"tiers": {"cold_tablespace": "pg_default",
                         "settled": [{"path": "status", "in": ["closed"]}]}}');
SELECT harness_create('tv_fz_board', 'pk_fz_board', $$
  SELECT t.pk_fz_team AS pk_fz_board, t.id,
         jsonb_build_object('team', t.name, 'tickets',
           COALESCE((SELECT jsonb_agg(k.data ORDER BY k.pk_fz_ticket) FROM tv_fz_ticket k
                     WHERE k.fk_fz_team = t.pk_fz_team), '[]')) AS data
  FROM tb_fz_team t $$);

-- ── generator ───────────────────────────────────────────────────────────────
-- One statement of the #263 schema and of the team members: single-row
-- value-only writes (`links` false) or any.
CREATE FUNCTION fuzz_crossed(links boolean) RETURNS text LANGUAGE plpgsql AS $$
DECLARE r int := floor(random() * CASE WHEN links THEN 13 ELSE 3 END)::int;
BEGIN
    RETURN CASE r
    WHEN 0 THEN format('UPDATE tb_user SET bio = %L WHERE pk_user = %s', md5(random()::text), harness_i(8))
    WHEN 1 THEN format('UPDATE tb_post SET title = %L WHERE pk_post = %s', md5(random()::text), harness_i(16))
    -- one row: two statements updating several base rows lock them in their scan
    -- orders, which deadlocks without pg_tviews too
    WHEN 2 THEN format('UPDATE tb_comment SET content = %L WHERE pk_comment IN %s', md5(random()::text),
                       harness_pick('tb_comment', 'pk_comment', CASE WHEN links THEN harness_n() ELSE 1 END))
    WHEN 3 THEN format('INSERT INTO tb_comment (fk_post, fk_author, content) VALUES (%s, %s, ''n'')', harness_i(16), harness_i(8))
    WHEN 4 THEN format('UPDATE tb_comment SET fk_post = %s WHERE pk_comment IN %s', harness_i(16),
                       harness_pick('tb_comment', 'pk_comment', 1))
    WHEN 5 THEN format('DELETE FROM tb_comment WHERE pk_comment IN %s', harness_pick('tb_comment', 'pk_comment', 1))
    WHEN 6 THEN format('UPDATE tb_post SET fk_author = %s WHERE pk_post = %s', harness_i(8), harness_i(16))
    WHEN 7 THEN format('UPDATE tb_fz_team SET name = %L WHERE pk_fz_team = %s', md5(random()::text), harness_i(4))
    -- the tiered TVIEW: reopens and closes (one in ten statements reopens),
    -- in-place writes, a ticket moved to another team, and the move
    WHEN 9 THEN format('UPDATE tb_fz_ticket SET status = %L WHERE pk_fz_ticket = %s',
                       CASE WHEN random() < 0.5 THEN 'open' ELSE 'closed' END, harness_i(24))
    WHEN 10 THEN format('UPDATE tb_fz_ticket SET points = points + 1 WHERE pk_fz_ticket = %s', harness_i(24))
    WHEN 11 THEN format('UPDATE tb_fz_ticket SET fk_fz_team = %s, status = ''open'' WHERE pk_fz_ticket = %s',
                        harness_i(4), harness_i(24))
    WHEN 12 THEN 'SELECT tviews.pg_tviews_move_settled(''tv_fz_ticket'', 8)'
    ELSE format('UPDATE tb_user SET name = name || ''.'' WHERE pk_user = %s', harness_i(8))
    END;
END $$;

-- Run `stmt` in a subtransaction: a constraint it violates (rows another client
-- deleted or created meanwhile) only undoes it; `undo` rolls it back on purpose
-- (ROLLBACK TO SAVEPOINT). Anything else, a serialization failure or a deadlock
-- included, fails the transaction.
CREATE FUNCTION fuzz_exec(stmt text, undo boolean) RETURNS void LANGUAGE plpgsql AS $$
BEGIN
    EXECUTE stmt;
    IF undo THEN
        RAISE EXCEPTION USING ERRCODE = 'P0004', MESSAGE = 'undo';
    END IF;
EXCEPTION
    WHEN integrity_constraint_violation OR assert_failure THEN NULL;
END $$;

-- A read of one TVIEW in the middle of a mutation (#286): the TVIEW refreshes
-- what the transaction queued before the read, so the read sees its table equal
-- to its definition. A TVIEW over a materialized view is left out, as in
-- fuzz_check. A difference fails the run (P0042: not a statement fuzz_exec undoes).
CREATE FUNCTION fuzz_read_back() RETURNS void LANGUAGE plpgsql AS $$
DECLARE
    s record;
    diff text;
BEGIN
    -- The prober skips every flush (I2): nothing is refreshed to read back.
    IF current_setting('pg_tviews.test_skip_flush', true) = 'on' THEN
        RETURN;
    END IF;
    SELECT h.tv, h.key INTO s FROM harness_shape h
    WHERE NOT EXISTS (
        SELECT 1 FROM tviews.pg_tview_meta m, pg_catalog.pg_depend d
        JOIN pg_catalog.pg_rewrite rw ON d.classid = 'pg_catalog.pg_rewrite'::regclass AND rw.oid = d.objid
        JOIN pg_catalog.pg_class c ON c.oid = d.refobjid
        WHERE m.table_oid::oid = h.tv::oid AND rw.ev_class = m.view_oid::oid AND c.relkind = 'm')
    ORDER BY random() LIMIT 1;
    IF s.tv IS NULL THEN
        RETURN;
    END IF;
    diff := fresh_diff(s.tv, s.key);
    IF diff IS NOT NULL THEN
        RAISE EXCEPTION USING ERRCODE = 'P0042',
            MESSAGE = 'stale read inside a mutation: ' || diff || fuzz_rows(s.tv, s.key);
    END IF;
END $$;

-- The class of a deadlock that failed statement `n` of a transaction, from the
-- report's `detail` (its first line: what this backend waited for): `multi-statement`
-- after earlier statements, `base rows` when no pg_tviews lock is in the cycle
-- (rows locked in two scan orders, without pg_tviews too), else `statement` (a
-- single statement waiting on pg_tviews' locks: rows found by the second lookup
-- only, or its flush). Lock tags: field4 21622 value, 21623 relation, 21624
-- registration, 21625 time boundary.
CREATE FUNCTION fuzz_deadlock_class(n int, detail text) RETURNS text LANGUAGE sql AS $$
    SELECT CASE
        WHEN n > 1 THEN 'multi-statement'
        WHEN detail !~ ',2162[2-5]\]' THEN 'base rows'
        ELSE 'statement'
    END || ', waits on ' || CASE
        WHEN split_part(detail, E'\n', 1) ~ ',21622\]' THEN 'a value lock'
        WHEN split_part(detail, E'\n', 1) ~ ',2162[345]\]' THEN 'a relation lock'
        WHEN split_part(detail, E'\n', 1) ~ 'on (transaction|tuple)' THEN 'a row'
        ELSE 'other'
    END
$$;

-- One transaction's statements, seeded by `seed`: 1 to 4 of the differential
-- harness's (`harness` percent of them) or the #263 schema's, one in five rolled
-- back to its savepoint, each followed one time in four by a read of a TVIEW.
-- They run inside one outer statement, as a mutation function's do: the TVIEWs
-- are refreshed at those reads and when it ends.
CREATE FUNCTION fuzz_txn(seed int, harness int) RETURNS void LANGUAGE plpgsql AS $$
DECLARE
    n int := 0;
    detail text;
BEGIN
    PERFORM setseed(seed / 2147483648.0);
    FOR i IN 1..1 + floor(random() * 4)::int LOOP
        n := i;
        PERFORM fuzz_exec(CASE WHEN random() * 100 < harness THEN harness_statement(seed % 100000)
                               ELSE fuzz_crossed(true) END,
                          random() < 0.2);
        IF random() < 0.25 THEN
            PERFORM fuzz_read_back();
        END IF;
    END LOOP;
EXCEPTION
    -- A deadlock inside the function is tagged with its class (I4, ADR 0207 "What
    -- can still deadlock"); one in the flush at the end of the outer statement
    -- reaches the client untagged.
    WHEN deadlock_detected THEN
        GET STACKED DIAGNOSTICS detail = PG_EXCEPTION_DETAIL;
        RAISE EXCEPTION USING ERRCODE = 'deadlock_detected', DETAIL = detail,
            MESSAGE = 'deadlock detected [' || fuzz_deadlock_class(n, detail) || ']';
END $$;

-- One transaction at REPEATABLE READ or SERIALIZABLE, seeded by `seed`: a write
-- pg_tviews maintains is refused with 0A000 before it writes (writers run at READ
-- COMMITTED); a statement no TVIEW sees goes through. Any other error fails the
-- run, as in fuzz_txn.
CREATE FUNCTION fuzz_refused(seed int, harness int) RETURNS void LANGUAGE plpgsql AS $$
BEGIN
    PERFORM setseed(seed / 2147483648.0);
    PERFORM fuzz_exec(CASE WHEN random() * 100 < harness THEN harness_statement(seed % 100000)
                           ELSE fuzz_crossed(true) END, false);
EXCEPTION
    WHEN feature_not_supported THEN NULL;
END $$;

-- The table's and the view's version of the first row they disagree on.
CREATE FUNCTION fuzz_rows(tv regclass, key text) RETURNS text LANGUAGE plpgsql AS $$
DECLARE
    v regclass;
    out text;
BEGIN
    SELECT m.view_oid::oid::regclass INTO v FROM tviews.pg_tview_meta m WHERE m.table_oid::oid = tv::oid;
    EXECUTE format('SELECT format(E''\n    table: %%s\n    view:  %%s'', t.data, w.data)
                    FROM %1$s t FULL JOIN %2$s w USING (%3$I)
                    WHERE t.data IS DISTINCT FROM w.data ORDER BY 1 LIMIT 1', tv, v, key) INTO out;
    RETURN coalesce(out, '');
END $$;

-- What the checker runs, in one REPEATABLE READ snapshot: every TVIEW equals its
-- view, since every committed transaction maintained its rows. While writers run
-- (`during`), a TVIEW over a materialized view is skipped: REFRESH MATERIALIZED
-- VIEW writes its new rows frozen, so a snapshot older than the REFRESH reads them
-- next to the TVIEW rows of before it (PostgreSQL's MVCC-unsafe rewrite).
CREATE FUNCTION fuzz_check(during boolean) RETURNS text LANGUAGE plpgsql AS $$
DECLARE
    s record;
    diff text;
    failures text := '';
BEGIN
    FOR s IN SELECT h.tv, h.key FROM harness_shape h
             WHERE NOT (during AND EXISTS (
                 SELECT 1 FROM tviews.pg_tview_meta m, pg_catalog.pg_depend d
                 JOIN pg_catalog.pg_rewrite rw ON d.classid = 'pg_catalog.pg_rewrite'::regclass AND rw.oid = d.objid
                 JOIN pg_catalog.pg_class c ON c.oid = d.refobjid
                 WHERE m.table_oid::oid = h.tv::oid AND rw.ev_class = m.view_oid::oid AND c.relkind = 'm'))
             ORDER BY h.tv::text LOOP
        diff := fresh_diff(s.tv, s.key);
        IF diff IS NOT NULL THEN
            failures := failures || E'\n  ' || diff || fuzz_rows(s.tv, s.key);
        END IF;
    END LOOP;
    -- A tiered TVIEW holds one row per identity (ADR 0318).
    IF EXISTS (SELECT FROM tv_fz_ticket GROUP BY pk_fz_ticket HAVING count(*) > 1) THEN
        failures := failures || E'\n  tv_fz_ticket: an identity with a row in both tiers';
    END IF;
    RETURN nullif(failures, '');
END $$;
