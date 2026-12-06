// Each statement below must be flagged by scripts/check-tier-update.sh (the
// UPDATEs) or scripts/check-tier-writes-name-parent.sh (the partition writes).
fn update_sets_tier() {
    let _ = format!("UPDATE {qi_tv} t SET data = x, {tier} = 'c' WHERE t.k = 1");
    let _ = "UPDATE tv_x SET tviews_tier = 'h' WHERE pk_x = 1";
}

fn writes_name_a_partition() {
    let _ = format!("DELETE FROM {cold} t WHERE t.k = 1");
    let _ = format!("INSERT INTO {hot} (k) VALUES (1)");
    let _ = "UPDATE public.tv_x__hot SET data = '{}'";
}
