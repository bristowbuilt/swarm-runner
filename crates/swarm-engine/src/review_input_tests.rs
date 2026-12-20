use super::{ReviewFile, ReviewPacket, strip_line_col_suffix};

fn packet_with(paths: &[&str]) -> ReviewPacket {
    ReviewPacket {
        hand_written: paths
            .iter()
            .map(|p| ReviewFile {
                path: (*p).to_owned(),
                added_lines: Some(1),
                deleted_lines: Some(0),
                is_binary: false,
                diff: format!("diff --git a/{p} b/{p}\n+fn f() {{}}\n"),
            })
            .collect(),
        generated: Vec::new(),
    }
}

#[test]
fn strip_line_col_suffix_handles_numeric_and_non_numeric_paths() {
    assert_eq!(strip_line_col_suffix("src/foo.rs:42"), "src/foo.rs");
    assert_eq!(strip_line_col_suffix("src/foo.rs:42:10"), "src/foo.rs");
    assert_eq!(
        strip_line_col_suffix("  ./src/foo.rs:7:3  "),
        "./src/foo.rs"
    );
    assert_eq!(strip_line_col_suffix("src/foo.rs"), "src/foo.rs");
    assert_eq!(strip_line_col_suffix("src/foo:bar.rs"), "src/foo:bar.rs");
    assert_eq!(strip_line_col_suffix("src/foo.rs:abc"), "src/foo.rs:abc");
    assert_eq!(strip_line_col_suffix("src/foo.rs:"), "src/foo.rs:");
    assert_eq!(strip_line_col_suffix("dir:42/foo.rs"), "dir:42/foo.rs");
    assert_eq!(strip_line_col_suffix("src/foo:bar:99"), "src/foo:bar");
    assert_eq!(strip_line_col_suffix(":42"), ":42");
}

#[test]
fn prioritize_paths_strips_line_and_col_suffixes_and_preserves_order() {
    let mut packet = packet_with(&[
        "src/a.rs",
        "src/b.rs",
        "src/c.rs",
        "src/d:colon.rs",
        "src/e.rs",
    ]);
    packet.prioritize_paths(&[
        "src/c.rs:42".to_owned(),
        "./src/e.rs:10:4".to_owned(),
        "src/d:colon.rs".to_owned(),
    ]);
    assert_eq!(
        packet.review_paths(),
        vec![
            "src/c.rs",
            "src/d:colon.rs",
            "src/e.rs",
            "src/a.rs",
            "src/b.rs"
        ]
    );
}

#[test]
fn prioritize_paths_ignores_unmatched_non_numeric_suffixes_and_empty_priority() {
    let mut packet = packet_with(&["src/a.rs", "src/b.rs"]);
    packet.prioritize_paths(&["src/b.rs:notanumber".to_owned(), ":42".to_owned()]);
    assert_eq!(packet.review_paths(), vec!["src/a.rs", "src/b.rs"]);

    packet.prioritize_paths(&[]);
    assert_eq!(packet.review_paths(), vec!["src/a.rs", "src/b.rs"]);
}
