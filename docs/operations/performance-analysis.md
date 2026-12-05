# Performance Analysis

This guide covers tools and techniques for analyzing and optimizing pg_tviews performance.

The examples run in order in a fresh database, on two TVIEWs: `tv_user`, and `tv_post`,
which embeds it. The examples call the functions unqualified, with `tviews` on the
`search_path`:

```sql
CREATE EXTENSION jsonb_delta;
CREATE EXTENSION pg_tviews;
SET search_path = "$user", public, tviews;

CREATE TABLE tb_user (
    pk_user bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    id      uuid NOT NULL DEFAULT gen_random_uuid(),
    name    text NOT NULL
);
CREATE TABLE tb_post (
    pk_post bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    id      uuid NOT NULL DEFAULT gen_random_uuid(),
    fk_user bigint NOT NULL REFERENCES tb_user,
    title   text NOT NULL,
    status  text NOT NULL DEFAULT 'draft'
);
CREATE INDEX ON tb_post (fk_user);
INSERT INTO tb_user (name) VALUES ('Alice'), ('Bob');
INSERT INTO tb_post (fk_user, title, status)
SELECT 1 + i % 2, 'Post ' || i, CASE WHEN i % 3 = 0 THEN 'published' ELSE 'draft' END
FROM generate_series(1, 1000) AS i;

SELECT pg_tviews_create('tv_user', $$
    SELECT pk_user, id, jsonb_build_object('id', id, 'name', name) AS data
    FROM tb_user
$$);
SELECT pg_tviews_create('tv_post', $$
    SELECT p.pk_post, p.id, p.fk_user,
           jsonb_build_object('id', p.id, 'title', p.title, 'status', p.status,
                              'author', u.data) AS data
    FROM tb_post p JOIN tv_user u ON u.pk_user = p.fk_user
$$);
```

---

## Quick Performance Check

```sql
-- Physical overview of all TVIEWs
SELECT entity, persistence, rows_estimate,
       pg_size_pretty(heap_bytes) AS heap, pg_size_pretty(index_bytes) AS indexes,
       round(hot_ratio::numeric, 2) AS hot_ratio, fanout, warnings
FROM pg_tviews_profile();

-- Refresh work per TVIEW since the server started (needs shared_preload_libraries)
SELECT entity, view_recomputes, rows_written, full_refreshes,
       round(refresh_ms::numeric, 1) AS refresh_ms
FROM tviews.stats;
```

---

## Cascade Dependency Analysis

### View Dependency Chain

```sql
-- Show what depends on 'user' entity
-- Trinity pattern: Entities are singular (user, not users)
SELECT * FROM pg_tviews_show_cascade_path('user');

-- Sample output:
--  depth | entity       | depends_on
-- -------+--------------+------------
--      0 | user        | user
--      1 | post        | user
--      2 | comment     | post
--      3 | notification| comment
```

**Interpretation**:
- Depth 0: The root entity (user)
- Depth 1: Direct dependents (post depends on user)
- Depth 2: Second-level (comment depends on post)
- Depth 3+: Deeper cascade levels

**Use Cases**:
- Identify cascade bottlenecks
- Plan index strategies
- Understand update propagation
- Optimize TVIEW structure

### Analyze Cascade Impact

```sql
-- Count total cascade impact when updating an entity: the TVIEWs reading
-- tv_user, then those reading them, by depth
WITH RECURSIVE cascade AS (
    SELECT entity, 0 as depth
    FROM tviews.registry
    WHERE entity = 'user'

    UNION ALL

    SELECT r.entity, c.depth + 1
    FROM cascade c
    JOIN tviews.registry r ON ('tv_' || c.entity)::regclass = ANY(r.base_tables)
    WHERE c.depth < 10
)
SELECT
    cascade.depth,
    COUNT(*) as entities_at_depth,
    array_agg(cascade.entity) as entities
FROM cascade
GROUP BY cascade.depth
ORDER BY cascade.depth;

-- Trinity pattern: All entities use singular names
```

---

## Query Plan Analysis

### Manual EXPLAIN Analysis

```sql
-- Analyze a TVIEW refresh query
-- Trinity pattern: tv_post's backing view has pk_post (int), id (UUID), data (JSONB)
EXPLAIN (ANALYZE, BUFFERS)
SELECT v.pk_post, v.id, v.data
FROM tviews.public__tv_post v
WHERE v.pk_post = 123;

-- Look for:
-- - Seq Scan (bad for large tables) vs Index Scan (good)
-- - Buffers: shared hit (good) vs read (disk I/O, slow)
-- - Execution Time vs Planning Time ratio
```

### Identify Missing Indexes

```sql
-- Find sequential scans on large TVIEWs
SELECT
    pg_stat_user_tables.schemaname,
    pg_stat_user_tables.relname,
    pg_stat_user_tables.seq_scan,
    pg_stat_user_tables.seq_tup_read,
    pg_stat_user_tables.idx_scan,
    pg_size_pretty(pg_relation_size(pg_stat_user_tables.relid)) as table_size
FROM pg_stat_user_tables
WHERE pg_stat_user_tables.relname LIKE 'tv_%'
  AND pg_stat_user_tables.seq_scan > 1000  -- High seq scan count
  AND pg_relation_size(pg_stat_user_tables.relid) > 10*1024*1024  -- >10MB
ORDER BY pg_stat_user_tables.seq_tup_read DESC;
```

---

## Performance Bottleneck Identification

### Slowest TVIEWs by Size

```sql
-- Trinity pattern: All TVIEWs named tv_{entity} (singular)
SELECT
    pg_class.relname,
    pg_size_pretty(pg_relation_size(pg_class.oid)) as table_size,
    pg_size_pretty(pg_total_relation_size(pg_class.oid)) as total_size,
    (pg_total_relation_size(pg_class.oid) - pg_relation_size(pg_class.oid))::bigint as index_size_bytes,
    ROUND(100.0 * (pg_total_relation_size(pg_class.oid) - pg_relation_size(pg_class.oid)) / NULLIF(pg_relation_size(pg_class.oid), 0), 2) as index_overhead_percent
FROM pg_class
WHERE pg_class.relname LIKE 'tv_%'
  AND pg_class.relkind = 'r'
ORDER BY pg_relation_size(pg_class.oid) DESC
LIMIT 10;
```

### Check JSONB Column Sizes

```sql
-- Find TVIEWs with large JSONB documents
-- Trinity pattern: All TVIEWs have 'data' column (JSONB)
SELECT entity,
       data_avg_width AS avg_jsonb_bytes,       -- average width of data, from statistics
       pg_size_pretty(toast_bytes) AS toast,    -- large documents are stored out of line
       rows_estimate
FROM pg_tviews_profile()
ORDER BY data_avg_width DESC NULLS LAST;
```

### Identify Cascade Hotspots

```sql
-- Find entities that trigger the most cascades
SELECT
    r.entity,
    cardinality(r.base_tables) as direct_dependencies,
    (
        SELECT COUNT(*)
        FROM tviews.registry r2
        WHERE (quote_ident(r.schema) || '.' || quote_ident(r.name))::regclass
              = ANY(r2.base_tables)
    ) as dependent_tviews
FROM tviews.registry r
ORDER BY dependent_tviews DESC, direct_dependencies DESC;
```

---

## Real-Time Performance Monitoring

### Active Cascade Operations

```sql
-- Show currently running pg_tviews operations
SELECT
    pg_stat_activity.pid,
    pg_stat_activity.usename,
    pg_stat_activity.application_name,
    pg_stat_activity.state,
    NOW() - pg_stat_activity.query_start as duration,
    pg_stat_activity.query
FROM pg_stat_activity
WHERE pg_stat_activity.query LIKE '%tv_%'
  AND pg_stat_activity.state != 'idle'
  AND pg_stat_activity.pid != pg_backend_pid()
ORDER BY pg_stat_activity.query_start;
```

### Cache Hit Rates

```sql
-- Check buffer cache effectiveness for TVIEWs
SELECT
    pg_statio_user_tables.relname,
    pg_statio_user_tables.heap_blks_read as disk_reads,
    pg_statio_user_tables.heap_blks_hit as cache_hits,
    ROUND(100.0 * pg_statio_user_tables.heap_blks_hit / NULLIF(pg_statio_user_tables.heap_blks_hit + pg_statio_user_tables.heap_blks_read, 0), 2) as cache_hit_ratio
FROM pg_statio_user_tables
WHERE pg_statio_user_tables.relname LIKE 'tv_%'
ORDER BY cache_hit_ratio ASC;

-- Aim for >95% cache hit ratio
-- <90% indicates insufficient shared_buffers
```

---

## Optimization Recommendations

### Based on the Profile

```sql
-- TVIEWs that call for attention
SELECT entity, pg_size_pretty(heap_bytes) AS heap, pg_size_pretty(index_bytes) AS indexes,
       unused_indexes, missing_propagation_indexes, warnings
FROM pg_tviews_profile()
WHERE cardinality(warnings) > 0
   OR cardinality(missing_propagation_indexes) > 0
   OR index_bytes > heap_bytes;  -- index size exceeds table size: review unused indexes
```

---

## Performance Tuning Checklist

### ✅ For All TVIEWs

- [ ] `pk_{entity}` column has PRIMARY KEY (automatic)
- [ ] `fk_{parent}` columns have indexes
- [ ] `id` column (UUID) has index for API queries
- [ ] ANALYZE run after bulk loading

### ✅ For Large TVIEWs (>100K rows)

- [ ] GIN index on `data` column (JSONB)
- [ ] Specific path indexes for hot queries
- [ ] Vacuum regularly (autovacuum configured)
- [ ] Monitor cache hit ratio (>95%)

### ✅ For Very Large TVIEWs (>1M rows)

- [ ] Consider partitioning by date or hash
- [ ] Composite indexes for multi-column queries
- [ ] Increase `work_mem` for sorts
- [ ] Test with EXPLAIN ANALYZE

### ✅ For Deep Cascades (>3 levels)

- [ ] Verify all fk_* columns indexed
- [ ] Consider flattening if possible
- [ ] Monitor cascade execution time
- [ ] Use statement-level triggers for bulk ops

---

## Benchmarking

### Cascade Update Benchmark

```sql
-- Benchmark a cascade update
-- Trinity pattern: pk_user is integer, id is UUID
BEGIN;

-- Capture start time
\timing on

-- Perform update
UPDATE tb_user
SET name = tb_user.name || ' (updated)'
WHERE tb_user.pk_user = 1;

-- Commit triggers cascade
COMMIT;

\timing off

-- Analyze what happened
SELECT * FROM pg_tviews_show_cascade_path('user');
```

### Bulk Update Benchmark

```sql
-- Benchmark bulk cascade
\timing on

BEGIN;

-- Update 1000 rows
UPDATE tb_post
SET title = tb_post.title || ' [bulk]'
WHERE tb_post.pk_post BETWEEN 1 AND 1000;

COMMIT;

\timing off

-- Calculate rows/second
-- Compare with and without indexes
```

---

## Common Performance Issues

### Issue 1: Slow Cascades

**Symptoms**: Updates take >1 second

**Diagnosis**:
```sql
-- Check for missing indexes
SELECT * FROM pg_tviews_show_cascade_path('post');

-- Verify fk_* indexes exist
SELECT
    pg_indexes.tablename,
    pg_indexes.indexname,
    pg_indexes.indexdef
FROM pg_indexes
WHERE pg_indexes.tablename LIKE 'tv_%'
  AND pg_indexes.indexdef LIKE '%fk_%';
```

**Solutions**:
1. Create indexes on fk_* columns
2. Install jsonb_delta extension (1.5-3× speedup)
3. Use statement-level triggers for bulk ops

### Issue 2: High Memory Usage

**Symptoms**: OOM errors during cascades

**Diagnosis**:
```sql
-- Check work_mem
SHOW work_mem;

-- Check TVIEW sizes and fan-out
SELECT entity, rows_estimate, heap_bytes, fanout FROM pg_tviews_profile();
```

**Solutions**:
1. Increase `work_mem` (session or global)
2. Batch large updates
3. Add indexes to reduce sort memory

### Issue 3: Poor JSONB Query Performance

**Symptoms**: Queries on `data` column are slow

**Diagnosis**:
```sql
EXPLAIN ANALYZE
SELECT * FROM tv_post
WHERE data @> '{"status": "published"}';
```

**Solutions**:
1. Create GIN index: `CREATE INDEX ... USING GIN(data)`
2. Create specific path index: `CREATE INDEX ... USING GIN((data -> 'status'))`
3. Use B-tree for equality: `CREATE INDEX ...((data->>'status'))`

---

## See Also

- [Index Optimization](index-optimization.md) - Detailed index strategies
- [Resource Limits](../reference/limits.md) - Capacity planning
- [Monitoring](monitoring.md) - Production monitoring
- [Troubleshooting](troubleshooting.md) - Debug performance issues
