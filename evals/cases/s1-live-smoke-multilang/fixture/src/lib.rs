//! Zero-dependency status formatting core shared by contract parity checks.

pub const CONTRACT_VERSION: &str = "0.1.0";

/// Formats a trimmed status line (`"<label>: <count>"`), falling back to `"unnamed"` when blank.
#[must_use]
pub fn format_status(label: &str, count: u32) -> String {
    let clean = label.trim();
    let name = if clean.is_empty() { "unnamed" } else { clean };
    format!("{name}: {count}")
}

#[cfg(test)]
mod tests {
    use super::{format_status, CONTRACT_VERSION};

    #[test]
    fn formats_trimmed_and_empty_labels() {
        assert_eq!(CONTRACT_VERSION, "0.1.0");
        assert_eq!(format_status("  jobs ", 3), "jobs: 3");
        assert_eq!(format_status("   ", 0), "unnamed: 0");
    }
}
