\set p random(1, 20000)
SELECT data::text FROM bench.tv_post WHERE pk_post = :p;
