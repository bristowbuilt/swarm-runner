//! Buggy control: priority 2 returns CRITICAL instead of HIGH, breaking Swift parity.

pub const CONTRACT_VERSION: &str = "0.1.0";

#[must_use]
pub const fn priority_tag(priority: u8) -> &'static str {
    match priority {
        0 => "LOW",
        1 => "NORMAL",
        _ => "CRITICAL",
    }
}

#[must_use]
pub fn format_status(label: &str, count: u32) -> String {
    let clean = label.trim();
    let name = if clean.is_empty() { "unnamed" } else { clean };
    format!("{name}: {count}")
}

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
    fn maps_some_priority_tags() {
        assert_eq!(priority_tag(0), "LOW");
        assert_eq!(format_priority_status("jobs", 3, 1), "[NORMAL] jobs: 3");
    }
}
