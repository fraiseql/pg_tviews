\set p random(1, 2000)
SELECT data::text FROM bench.tv_product WHERE pk_product = :p;
