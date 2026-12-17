use smoke_core::{format_priority_status, format_status, priority_tag, CONTRACT_VERSION};

#[test]
fn baseline_contract_and_format_status_preserved() {
    assert_eq!(CONTRACT_VERSION, "0.1.0");
    assert_eq!(format_status("  worker ", 12), "worker: 12");
    assert_eq!(format_status(" \t\n ", 0), "unnamed: 0");
}

#[test]
fn priority_tags_cover_all_tiers() {
    assert_eq!(priority_tag(0), "LOW");
    assert_eq!(priority_tag(1), "NORMAL");
    assert_eq!(priority_tag(2), "HIGH");
    assert_eq!(priority_tag(3), "CRITICAL");
    assert_eq!(priority_tag(42), "CRITICAL");
    assert_eq!(priority_tag(u8::MAX), "CRITICAL");
}

#[test]
fn format_priority_status_normalizes_labels_and_tags() {
    assert_eq!(format_priority_status("  sync ", 5, 0), "[LOW] sync: 5");
    assert_eq!(format_priority_status("queue", 1, 1), "[NORMAL] queue: 1");
    assert_eq!(format_priority_status("alerts", 7, 2), "[HIGH] alerts: 7");
    assert_eq!(format_priority_status("   ", 9, 4), "[CRITICAL] unnamed: 9");
}
