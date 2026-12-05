// Nothing below may be flagged: the tier is set in an INSERT, a WHERE reads it,
// and a write names the parent.
fn allowed() {
    let _ = format!("INSERT INTO {qi_tv} (k, {tier}) SELECT k, 'h' FROM moved");
    let _ = format!("UPDATE {qi_tv} t SET data = x WHERE t.{tier} = 'c'");
    let _ = format!("SELECT t.k FROM {hot} t FOR UPDATE SKIP LOCKED");
}
