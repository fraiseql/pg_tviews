-- 1,100 children of 1,100 parents (past 16 x the default threshold), held 2 s.
BEGIN;
UPDATE tb_child SET label = label || '.' WHERE pk_child <= 1100;
SELECT pg_sleep(2);
COMMIT;
