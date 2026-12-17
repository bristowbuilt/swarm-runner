//! Zero-dependency status formatting core shared by contract parity checks.

pub const CONTRACT_VERSION: &str = "0.1.0";

/// Maps a numeric priority tier onto its canonical cross-language severity tag.
#[must_use]
pub const fn priority_tag(priority: u8) -> &'static str {
    match priority {
        0 => "LOW",
        1 => "NORMAL",
        2 => "HIGH",
        _ => "CRITICAL",
    }
}

/// Formats a trimmed status line (`"<label>: <count>"`), falling back to `"unnamed"` when blank.
#[must_use]
pub fn format_status(label: &str, count: u32) -> String {
    let clean = label.trim();
    let name = if clean.is_empty() { "unnamed" } else { clean };
    format!("{name}: {count}")
}

/// Formats a priority-prefixed status line (`"[<TAG>] <label>: <count>"`).
#[must_use]
pub fn format_priority_status(label: &str, count: u32, priority: u8) -> String {
    format!(
        "[{}] {}",
        priority_tag(priority),
        format_status(label, count)
    )
}

#[cfg(test)]
mod tests {
    use super::{format_priority_status, format_status, priority_tag, CONTRACT_VERSION};

    #[test]
    fn formats_trimmed_and_empty_labels() {
        assert_eq!(CONTRACT_VERSION, "0.1.0");
        assert_eq!(format_status("  jobs ", 3), "jobs: 3");
        assert_eq!(format_status("   ", 0), "unnamed: 0");
    }

    #[test]
    fn maps_priority_tags_and_formats_priority_lines() {
        assert_eq!(priority_tag(0), "LOW");
        assert_eq!(priority_tag(1), "NORMAL");
        assert_eq!(priority_tag(2), "HIGH");
        assert_eq!(priority_tag(3), "CRITICAL");
        assert_eq!(priority_tag(u8::MAX), "CRITICAL");
        assert_eq!(format_priority_status("  jobs ", 3, 2), "[HIGH] jobs: 3");
        assert_eq!(format_priority_status("   ", 0, 0), "[LOW] unnamed: 0");
        assert_eq!(format_priority_status("queue", 9, 7), "[CRITICAL] queue: 9");
    }
}
