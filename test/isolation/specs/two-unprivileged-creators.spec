# Two roles without CREATE on the extension's schema create TVIEWs at the same
# time (#329). Each is granted CREATE there for its statement, which updates the
# schema's pg_namespace row: a second grant, waiting for the first transaction,
# failed with XX000 "tuple concurrently updated". Grants are serialized by an
# advisory lock on the schema: the second creator waits, then succeeds. The
# same role in two sessions waits the same way. A create rolled back inside an
# EXCEPTION block releases the lock with its subtransaction: the other creator
# does not wait for the outer transaction.

setup
{
  CREATE EXTENSION IF NOT EXISTS jsonb_delta;
  CREATE EXTENSION pg_tviews;
  CREATE ROLE regress_tuc_a;
  CREATE ROLE regress_tuc_b;
  GRANT CREATE ON SCHEMA public TO regress_tuc_a, regress_tuc_b;
  CREATE TABLE tb_a (pk_a int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(), v int);
  CREATE TABLE tb_b (pk_b int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(), v int);
  CREATE TABLE tb_c (pk_c int PRIMARY KEY, id uuid NOT NULL DEFAULT gen_random_uuid(), v int);
  ALTER TABLE tb_a OWNER TO regress_tuc_a;
  ALTER TABLE tb_c OWNER TO regress_tuc_a;
  ALTER TABLE tb_b OWNER TO regress_tuc_b;
}

teardown
{
  DROP EXTENSION pg_tviews CASCADE;
  DROP TABLE IF EXISTS tv_a, tv_b, tv_c;
  DROP TABLE tb_a, tb_b, tb_c;
  REVOKE CREATE ON SCHEMA public FROM regress_tuc_a, regress_tuc_b;
  DROP ROLE regress_tuc_a;
  DROP ROLE regress_tuc_b;
}

session a
setup         { SET ROLE regress_tuc_a; }
step a_begin  { BEGIN; }
step a_create { SELECT tviews.pg_tviews_create('public.tv_a', 'SELECT pk_a, id, v FROM public.tb_a'); }
step a_create_undone
{
  DO $$
  BEGIN
    PERFORM tviews.pg_tviews_create('public.tv_a', 'SELECT pk_a, id, v FROM public.tb_a');
    RAISE EXCEPTION 'undo';
  EXCEPTION WHEN raise_exception THEN
    NULL;
  END $$;
}
step a_commit { COMMIT; }

session b
setup         { SET ROLE regress_tuc_b; }
step b_create { SELECT tviews.pg_tviews_create('public.tv_b', 'SELECT pk_b, id, v FROM public.tb_b'); }
step b_count  { SELECT count(*) AS tviews FROM tviews.registry; }

session a2
setup          { SET ROLE regress_tuc_a; }
step a2_create { SELECT tviews.pg_tviews_create('public.tv_c', 'SELECT pk_c, id, v FROM public.tb_c'); }

# The second creator waits for the first, then succeeds.
permutation a_begin a_create b_create a_commit b_count
# The same role in two sessions.
permutation a_begin a_create a2_create a_commit b_count
# A create undone by its subtransaction holds nothing: b goes on at once.
permutation a_begin a_create_undone b_create a_commit b_count
