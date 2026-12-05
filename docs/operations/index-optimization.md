# Index Optimization Guide

> **Naming Convention**:
> - pk_{entity} = INTEGER (SERIAL) - Internal database primary key
> - id = UUID - External API identifier
> - fk_{parent} = INTEGER - Foreign key references (always to pk_ columns)

The examples on this page run in order in a fresh database, on two TVIEWs:

```sql
CREATE EXTENSION jsonb_delta;
CREATE EXTENSION pg_tviews;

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
CREATE TABLE tb_customer (
    pk_customer bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    id          uuid NOT NULL DEFAULT gen_random_uuid(),
    name        text NOT NULL
);
CREATE TABLE tb_order (
    pk_order    bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    id          uuid NOT NULL DEFAULT gen_random_uuid(),
    fk_customer bigint NOT NULL REFERENCES tb_customer,
    status      text NOT NULL DEFAULT 'open',
    created_at  timestamptz NOT NULL DEFAULT now()
);
INSERT INTO tb_user (name) VALUES ('Alice');
INSERT INTO tb_post (fk_user, title, status) VALUES (1, 'Hello', 'published');
INSERT INTO tb_customer (name) VALUES ('Acme');
INSERT INTO tb_order (fk_customer) VALUES (1);

SELECT tviews.pg_tviews_create('tv_post', $$
    SELECT p.pk_post, p.id, p.fk_user,
           jsonb_build_object('id', p.id, 'title', p.title, 'status', p.status) AS data
    FROM tb_post p
$$);
SELECT tviews.pg_tviews_create('tv_order', $$
    SELECT o.pk_order, o.id, o.fk_customer,
           jsonb_build_object('id', o.id, 'status', o.status,
                              'created_at', o.created_at) AS data
    FROM tb_order o
$$);
```

---

## Automatic Indexes

pg_tviews automatically creates, on every new TVIEW:
- **PRIMARY KEY** on `pk_<entity>`
- a B-tree on `id` and on each UUID FK column
- a **required** `(fk_<x>, pk_<entity>)` B-tree per integer FK column: cascade
  propagation looks parent rows up by it (don't drop these; add missing ones to
  older TVIEWs with `pg_tviews_ensure_propagation_indexes_all()`)

None of them is on a column that refreshes rewrite, so refreshes stay HOT. There is
**no** index on `data` unless the `data_gin_index` option is on. See
[HOT Updates and TVIEW Storage](hot-updates.md) before adding any index on `data`.

These indexes are pg_tviews': `tviews.registry.managed_indexes` lists them, and their
names (`idx_<tv>_id`, `idx_<tv>_<fk>_<pk>`, `idx_<tv>_data_gin`…) are reserved, so a
`CREATE INDEX` of your own under one of them is refused (`42939`). Any other index you
add is yours: `pg_tviews_create_or_replace()` carries it over when it rebuilds the
TVIEW, and never drops it.

---

## Recommended Manual Indexes

### 1. Foreign Key Indexes

Created automatically (see above). Nothing to do unless the TVIEW predates them:

```sql
SELECT * FROM tviews.pg_tviews_ensure_propagation_indexes_all();
```

### 2. JSONB GIN Indexes

> **HOT cost**: any index on `data` (GIN or expression) makes **every** refresh of
> that TVIEW a non-HOT update: every index gets a new entry and a dead tuple is left
> for VACUUM. Add one only for queries that measurably use it
> (`pg_stat_user_indexes.idx_scan`). See [HOT Updates and TVIEW Storage](hot-updates.md).

**Why**: Enable fast JSONB queries (`WHERE data @> '{}'`)

```sql
-- GIN index for JSONB containment queries: pg_tviews' own, through the option
-- (the options passed are the whole declaration: start from the current ones)
SELECT tviews.pg_tviews_create_or_replace(format('%I.%I', schema, name), query,
    options || '{"data_gin_index": true}')
FROM tviews.registry WHERE entity = 'post';

-- Specific JSONB path index (PostgreSQL 14+): your own, under a name of yours
-- Trinity pattern: JSONB keys use snake_case (FraiseQL auto-converts to camelCase)
CREATE INDEX idx_tv_post_data_title
ON tv_post USING GIN((data -> 'title'));

CREATE INDEX idx_tv_post_data_status
ON tv_post USING GIN((data -> 'status'));
```

**When to Create**: If you query JSONB data frequently

**Performance Impact**:
- JSONB query speedup: 10-100×
- Creation time (1M rows): ~2 minutes
- Size overhead: +30%

**Example Queries That Benefit**:
```sql
-- Containment query (needs GIN index)
SELECT * FROM tv_post
WHERE data @> '{"status": "published"}';

-- Path existence query (needs GIN index)
SELECT * FROM tv_post
WHERE data ? 'tags';

-- Path value query (needs specific path index or full GIN)
SELECT * FROM tv_post
WHERE data->>'status' = 'published';
```

### 3. UUID Filtering Indexes

**Why**: Speed up GraphQL queries by UUID

Created with every TVIEW: `idx_<tv>_id` on `id`, and one on each UUID FK column
(see [Automatic Indexes](#automatic-indexes)). Nothing to do.

**Performance Impact**:
- UUID lookup speedup: 50-500×
- Creation time (1M rows): ~45 seconds
- Size overhead: +20%

**⚠️ Important**:
- Index the `id` column (UUID), NOT the fk_* columns
- Foreign keys in Trinity pattern are integers (fk_user, fk_post), not UUIDs
- For foreign key lookups, use the integer indexes (see section 1)

### 4. Composite Indexes

**Why**: Optimize multi-column queries

```sql
-- For queries filtering by both fk_user and status
-- Trinity pattern: fk_user is integer, status is in JSONB
CREATE INDEX idx_tv_post_user_status
ON tv_post(fk_user, (data->>'status'));

-- For queries filtering by foreign key and date range
CREATE INDEX idx_tv_order_customer_date
ON tv_order(fk_customer, (data->>'created_at'));
```

**When to Create**: Based on actual query patterns (use EXPLAIN ANALYZE)

**Performance Impact**:
- Multi-column query speedup: 50-200×
- Creation time: Similar to single-column indexes
- Size overhead: +25-35%

---

## Index Strategy by Use Case

### Small TVIEWs (<10K rows)

**Recommended Indexes**:
- PRIMARY KEY (automatic)
- fk_* columns (if used in cascades)

**Skip**:
- JSONB indexes (table scan is fast enough)
- UUID indexes (unless heavily queried)

**Rationale**: For small tables, sequential scans are often faster than index lookups.

### Medium TVIEWs (10K-1M rows)

**Recommended Indexes**:
- PRIMARY KEY (automatic)
- fk_* columns (always)
- GIN index on data column
- UUID id column

The PRIMARY KEY, `fk_*` and `id` indexes are created with the TVIEW; the GIN index
on `data` is the `data_gin_index` option (above).

### Large TVIEWs (>1M rows)

**Recommended Indexes**:
- PRIMARY KEY (automatic)
- fk_* columns (always)
- GIN index on data column
- UUID id column
- Specific JSONB path indexes for frequent queries
- Consider partitioning (see [limits.md](../reference/limits.md))

**Creation Script** (the PRIMARY KEY, `fk_*`, `id` and, with `data_gin_index`, GIN
indexes come with the TVIEW):
```sql
-- Specific path indexes for hot queries
-- Trinity pattern: JSONB keys use snake_case (FraiseQL auto-converts to camelCase)
CREATE INDEX idx_tv_order_data_status
ON tv_order USING GIN((data -> 'status'));

CREATE INDEX idx_tv_order_data_created
ON tv_order((data->>'created_at'));
```

---

## Index Maintenance

### Check Index Usage

```sql
-- Find indexes ordered by usage (least used first)
SELECT
    pg_stat_user_indexes.schemaname,
    pg_stat_user_indexes.relname,
    pg_stat_user_indexes.indexrelname,
    pg_stat_user_indexes.idx_scan as scans,
    pg_size_pretty(pg_relation_size(pg_stat_user_indexes.indexrelid)) as size
FROM pg_stat_user_indexes
WHERE pg_stat_user_indexes.relname LIKE 'tv_%'
ORDER BY pg_stat_user_indexes.idx_scan ASC;
```

### Find Unused Indexes

```sql
-- Find indexes that have never been used (idx_scan = 0)
-- After significant runtime, these can be dropped
SELECT
    pg_stat_user_indexes.schemaname,
    pg_stat_user_indexes.relname,
    pg_stat_user_indexes.indexrelname,
    pg_size_pretty(pg_relation_size(pg_stat_user_indexes.indexrelid)) as size
FROM pg_stat_user_indexes
WHERE pg_stat_user_indexes.relname LIKE 'tv_%'
  AND pg_stat_user_indexes.idx_scan = 0
  AND pg_stat_user_indexes.indexrelname NOT LIKE '%_pkey';
```

### Check Index Bloat

```sql
-- Estimate index bloat
SELECT
    pg_class.relname as index_name,
    pg_size_pretty(pg_relation_size(pg_class.oid)) as size,
    ROUND(100 * pg_stat_user_indexes.idx_scan::numeric / NULLIF(pg_stat_user_tables.seq_scan + pg_stat_user_indexes.idx_scan, 0), 2) as usage_percent
FROM pg_class
JOIN pg_index ON pg_index.indexrelid = pg_class.oid
JOIN pg_stat_user_indexes ON pg_stat_user_indexes.indexrelid = pg_class.oid
JOIN pg_stat_user_tables ON pg_stat_user_tables.relid = pg_index.indrelid
WHERE pg_class.relname LIKE 'idx_tv_%';
```

### Reindex

```sql
-- Reindex a specific table (if bloated or corrupted)
REINDEX TABLE tv_post;

-- Reindex all TVIEWs concurrently (PostgreSQL 12+). REINDEX CONCURRENTLY cannot
-- run inside a transaction block (a DO block is one): psql's \gexec runs each
-- statement on its own
SELECT format('REINDEX TABLE CONCURRENTLY %I.%I', schema, name)
FROM tviews.registry
\gexec
```

---

## Performance Impact

| Index Type | Creation Time (1M rows) | Size Overhead | Query Speedup | Maintenance Cost |
|------------|-------------------------|---------------|---------------|------------------|
| B-tree (int) | ~30 sec | +15% | 100-1000× | Low |
| B-tree (uuid) | ~45 sec | +20% | 50-500× | Low |
| GIN (jsonb) | ~2 min | +30% | 10-100× | Medium |
| Composite | ~40 sec | +25% | 50-200× | Medium |

**Notes**:
- Creation times assume standard HDD/SSD
- Size overhead is relative to table size
- Query speedup depends on selectivity
- Maintenance cost = UPDATE/INSERT overhead

---

## Automated Index Recommendation

Use this function to get index suggestions for your TVIEWs:

```sql
-- Trinity pattern: All TVIEWs have pk_{entity} (INT PK), id (UUID), data (JSONB)
CREATE OR REPLACE FUNCTION suggest_tview_indexes(p_ent TEXT)
RETURNS TABLE(index_suggestion TEXT, reason TEXT, estimated_benefit TEXT) AS $$
BEGIN
    -- Check for missing fk_* indexes (foreign keys are integers)
    RETURN QUERY
    SELECT
        'CREATE INDEX idx_tv_' || p_ent || '_' ||
        information_schema.columns.column_name ||
        ' ON tv_' || p_ent || '(' ||
        information_schema.columns.column_name || ')' as index_suggestion,
        'Foreign key column without index (cascade performance)' as reason,
        '10-100× speedup for cascade updates' as estimated_benefit
    FROM information_schema.columns
    WHERE information_schema.columns.table_name = 'tv_' || p_ent
      AND information_schema.columns.column_name LIKE 'fk_%'
      AND information_schema.columns.column_name NOT IN (
        SELECT pg_attribute.attname
        FROM pg_index
        JOIN pg_attribute ON pg_attribute.attrelid = pg_index.indrelid
          AND pg_attribute.attnum = ANY(pg_index.indkey)
        WHERE pg_index.indrelid = ('tv_' || p_ent)::regclass
      );

    -- Suggest UUID index if missing
    RETURN QUERY
    SELECT
        'CREATE INDEX idx_tv_' || p_ent || '_id ON tv_' ||
        p_ent || '(id)' as index_suggestion,
        'UUID column without index (GraphQL/API queries)' as reason,
        '50-500× speedup for ID lookups' as estimated_benefit
    WHERE NOT EXISTS (
        SELECT 1
        FROM pg_index
        JOIN pg_attribute ON pg_attribute.attrelid = pg_index.indrelid
          AND pg_attribute.attnum = ANY(pg_index.indkey)
        WHERE pg_index.indrelid = ('tv_' || p_ent)::regclass
          AND pg_attribute.attname = 'id'
    );

    -- Suggest GIN index for large TVIEWs
    RETURN QUERY
    SELECT
        'CREATE INDEX tv_' || p_ent || '_data_containment ON tv_' ||
        p_ent || ' USING GIN(data)' as index_suggestion,
        'Large TVIEW without JSONB index (JSONB queries)' as reason,
        '10-100× speedup for JSONB containment queries' as estimated_benefit
    WHERE pg_relation_size(('tv_' || p_ent)::regclass) > 1024 * 1024 * 10  -- >10MB
      AND NOT EXISTS (
        SELECT 1
        FROM pg_index
        JOIN pg_attribute ON pg_attribute.attrelid = pg_index.indrelid
          AND pg_attribute.attnum = ANY(pg_index.indkey)
        WHERE pg_index.indrelid = ('tv_' || p_ent)::regclass
          AND pg_attribute.attname = 'data'
      );
END;
$$ LANGUAGE plpgsql;
```

**Usage**:
```sql
-- Get index suggestions for a specific TVIEW
SELECT * FROM suggest_tview_indexes('post');

-- Get suggestions for all TVIEWs
SELECT
    registry.entity,
    suggestions.*
FROM tviews.registry
CROSS JOIN LATERAL suggest_tview_indexes(registry.entity) as suggestions;
```

---

## Index Creation Best Practices

### 1. Create Indexes CONCURRENTLY

```sql
-- Avoid table locks during index creation
CREATE INDEX CONCURRENTLY idx_tv_post_fk_user ON tv_post(fk_user);
```

**Pros**: No downtime, table remains queryable
**Cons**: Takes longer, requires more resources

### 2. Create Indexes After Bulk Loading

```sql fragment
-- 1. Bulk insert data
INSERT INTO tb_post SELECT * FROM external_data;

-- 2. Create TVIEW (without indexes)
CREATE TABLE tv_post AS SELECT ...;

-- 3. Create your own indexes on tv_post
CREATE INDEX CONCURRENTLY tv_post_data_title ON tv_post USING GIN((data -> 'title'));
```

**Benefit**: 2-3× faster than creating indexes first

### 3. Monitor Index Creation Progress

```sql
-- Check progress of CONCURRENTLY index creation
SELECT
    pg_stat_progress_create_index.phase,
    pg_stat_progress_create_index.blocks_done,
    pg_stat_progress_create_index.blocks_total,
    ROUND(100.0 * pg_stat_progress_create_index.blocks_done / NULLIF(pg_stat_progress_create_index.blocks_total, 0), 2) as percent_done
FROM pg_stat_progress_create_index;
```

### 4. Use FILLFACTOR for High-Update Tables

```sql
-- Leave space for updates to avoid page splits
CREATE INDEX idx_tv_order_fk_customer ON tv_order(fk_customer) WITH (FILLFACTOR = 80);
```

**When to Use**: TVIEWs with frequent cascade updates (>1000 updates/sec)

---

## Troubleshooting

### Problem: Index creation is very slow

**Cause**: Large table, low memory, or high concurrency

**Solutions**:
```sql fragment
-- Increase maintenance_work_mem (session-level)
SET maintenance_work_mem = '2GB';
CREATE INDEX ...;

-- Use parallel index creation (PostgreSQL 11+)
SET max_parallel_maintenance_workers = 4;
CREATE INDEX ...;
```

### Problem: Query not using index

**Diagnosis**:
```sql
-- Check if index exists
SELECT * FROM pg_indexes
WHERE tablename = 'tv_post' AND indexname = 'idx_tv_post_fk_user';

-- Check query plan
EXPLAIN ANALYZE
SELECT * FROM tv_post WHERE fk_user = 123;
```

**Common Causes**:
1. Index selectivity too low (table scan is faster)
2. Outdated statistics (`ANALYZE tv_post`)
3. Wrong data type (integer vs bigint)
4. Query pattern doesn't match index

### Problem: Too many indexes (slow UPDATEs)

**Diagnosis**:
```sql
-- Count indexes per TVIEW
SELECT
    pg_class.relname,
    COUNT(*) as index_count,
    pg_size_pretty(SUM(pg_relation_size(pg_index.indexrelid))) as total_index_size
FROM pg_class
JOIN pg_index ON pg_index.indrelid = pg_class.oid
WHERE pg_class.relname LIKE 'tv_%'
GROUP BY pg_class.relname
ORDER BY COUNT(*) DESC;
```

**Solution**: Drop unused indexes (see "Find Unused Indexes" above)

---

## See Also

- [Resource Limits](../reference/limits.md) - Capacity planning and scaling
- [Troubleshooting](troubleshooting.md) - Performance debugging
- [Monitoring](monitoring.md) - Track index performance
