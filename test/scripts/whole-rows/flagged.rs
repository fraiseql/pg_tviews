//! Every literal here reads a relation's whole row by a bare alias.
fn flagged() {
    let _ = "SELECT pg_catalog.to_jsonb(o) FROM pg_tview_old o";
    let _ = "SELECT pg_catalog.to_jsonb(o.*), pg_catalog.to_jsonb(n) \
             FROM {OLD} o FULL JOIN {NEW} n ON {same_row}";
    let _ = "SELECT count(*) FROM {tv} t LEFT JOIN {view} v ON true WHERE v IS NULL";
    let _ = "SELECT t::pg_catalog.text FROM s.tb_a AS t";
    let _ = "SELECT 1 FROM (SELECT * FROM {tv}) a WHERE a OPERATOR(pg_catalog.*=) b.*";
    let _ = "UPDATE {tv} t SET data = f(t)";
    let _ = r#"SELECT jsonb_agg(c ORDER BY c."pk") FROM "tb_c" c"#;
    let _ = "INSERT INTO x SELECT row_to_json(d) FROM {tv} d";
}
