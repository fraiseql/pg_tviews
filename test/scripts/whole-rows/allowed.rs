//! Nothing here reads a whole row by a bare alias.
fn allowed() {
    // SELECT to_jsonb(t) FROM {tv} t
    let _ = "SELECT pg_catalog.to_jsonb(o.*) FROM pg_tview_old o";
    let _ = "SELECT t.{pk}, t.\"a\" FROM {tv} t";
    let _ = "SELECT k::pg_catalog.text FROM pg_catalog.unnest($1) k WHERE k IS NOT NULL";
    let _ = "SELECT DISTINCT k FROM ({keys_sql}) s(k) WHERE k IS NOT NULL";
    let _ = "SELECT a.n AS t, '... t ...' FROM {tv} t JOIN {view} v ON t.x = v.x";
    let _ = "INSERT INTO {tv} AS b (entity, boundary) VALUES ($1, now()) \
             ON CONFLICT (entity) DO UPDATE SET boundary = EXCLUDED.boundary";
    let _ = "UPDATE {tv} t SET data = v.data FROM {view} v WHERE t.pk = v.pk";
    let _ = "a role with INSERT or UPDATE on the tables: pg_tviews then locks the row";
}
