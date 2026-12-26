use super::*;

#[test]
fn reports_deduplicate_and_only_keep_complete_recent_rows() {
    let a = "1760000000000 host_offer\n";
    let b = "1760000000001 local_end\n";
    assert_eq!(merge(a, a, HISTORY), None);
    assert_eq!(merge(a, b, b.len()).unwrap(), b);
    assert_eq!(merge(b, a, HISTORY).unwrap(), format!("{a}{b}"));
    let compressed = connect_link::reports::pack(a.as_bytes()).unwrap();
    assert_eq!(unpack(&compressed, MAX_TEXT).unwrap(), a);
    assert!(unpack(&compressed, 10).is_err());
}
