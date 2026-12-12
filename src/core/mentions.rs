use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::core::types::{ChannelName, Seq};

/// Lightweight bracket tags recognized in free-form board prose.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PostTag {
    Done,
    Stall,
    Quota,
}

/// Structured signals extracted from free-form board post text (zero schema policing).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ParsedPostSignals {
    /// `@name` or `@prefix` handles (without leading `@`, excluding `all`).
    pub member_mentions: Vec<String>,
    /// `@#channel` wakeups (excluding invalid `@#main`).
    pub channel_mentions: Vec<ChannelName>,
    /// `@all` broadcast mention.
    pub mentions_all: bool,
    /// Explicit line-leading `@name` recipients (used to avoid waking mid-sentence references).
    #[serde(default)]
    pub addressed_members: Vec<String>,
    /// Explicit line-leading `@#channel` recipients.
    #[serde(default)]
    pub addressed_channels: Vec<ChannelName>,
    /// Explicit line-leading `@all` broadcast.
    #[serde(default)]
    pub addressed_all: bool,
    /// True when the post is purely informational (`Ack`, `FYI`, `[fyi]`, `[status]`, `[no-wake]`, etc.).
    #[serde(default)]
    pub informational: bool,
    /// `#seq` references cited in the post (pointer-over-copy discipline).
    pub seq_refs: Vec<Seq>,
    /// Lightweight convention tags (`[done]`, `[stall]`, `[quota]`).
    pub tags: BTreeSet<PostTag>,
    /// `Screenshot: <abs_path> | <caption>` visual timeline entries.
    pub screenshots: Vec<ScreenshotFlag>,
}

impl ParsedPostSignals {
    pub fn is_done(&self) -> bool {
        self.tags.contains(&PostTag::Done)
    }

    pub fn is_stall(&self) -> bool {
        self.tags.contains(&PostTag::Stall)
    }

    pub fn is_quota(&self) -> bool {
        self.tags.contains(&PostTag::Quota)
    }

    pub fn has_explicit_addressing(&self) -> bool {
        self.addressed_all
            || !self.addressed_members.is_empty()
            || !self.addressed_channels.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenshotFlag {
    pub path: String,
    pub caption: String,
}

impl ScreenshotFlag {
    /// True only for absolute, `..`-free paths with an image extension (pure; no filesystem access).
    pub fn is_servable_image(&self) -> bool {
        use std::path::{Component, Path};
        let p = Path::new(&self.path);
        p.is_absolute()
            && !p.components().any(|c| matches!(c, Component::ParentDir))
            && p.extension().and_then(|e| e.to_str()).is_some_and(|e| {
                ["png", "jpg", "jpeg", "gif", "webp"].contains(&e.to_ascii_lowercase().as_str())
            })
    }
}

/// Deterministically parse `@mentions`, `@#channel`, `@all`, `#seq`, `[done]`, `[stall]`,
/// `[quota]`, and `Screenshot: <path> | <caption>` from any board post.
///
/// Mentions and `#seq` references inside Markdown fenced code blocks (`` ``` `` / `~~~`)
/// or inline backtick code spans (`` `...` ``, single or multi-backtick) are ignored.
pub fn parse_post_signals(text: &str) -> ParsedPostSignals {
    let mut signals = ParsedPostSignals::default();
    let mut prose = String::with_capacity(text.len());
    let mut open_fence: Option<(u8, usize)> = None;

    let mut first_prose_line_seen = false;
    for line in text.lines() {
        if let Some((fence_byte, min_len)) = open_fence {
            if is_fence_close(line, fence_byte, min_len) {
                open_fence = None;
            }
            continue;
        }
        if let Some(fence) = detect_fence_open(line) {
            open_fence = Some(fence);
            continue;
        }

        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Screenshot:") {
            if let Some((path_raw, caption_raw)) = rest.split_once('|') {
                let path = path_raw.trim();
                let caption = caption_raw.trim();
                if !path.is_empty() && !caption.is_empty() {
                    signals.screenshots.push(ScreenshotFlag {
                        path: path.to_owned(),
                        caption: caption.to_owned(),
                    });
                }
            }
        }
        let cleaned_line = strip_inline_code_spans(trimmed);
        let after_mentions = scan_leading_addresses(&cleaned_line, &mut signals);
        let lower_head = after_mentions.to_ascii_lowercase();
        if lower_head.starts_with("[done]") {
            signals.tags.insert(PostTag::Done);
        }
        if lower_head.starts_with("[stall]") {
            signals.tags.insert(PostTag::Stall);
        }
        if lower_head.starts_with("[quota]") {
            signals.tags.insert(PostTag::Quota);
        }
        let is_prose_line = !trimmed.is_empty() && !trimmed.starts_with("Screenshot:");
        if !first_prose_line_seen
            && is_prose_line
            && (is_no_wake_tag_prefix(&lower_head) || is_informational_head(&lower_head))
        {
            signals.informational = true;
        }
        if is_prose_line {
            first_prose_line_seen = true;
        }

        prose.push_str(line);
        prose.push('\n');
    }

    let cleaned = strip_inline_code_spans(&prose);
    scan_prose_tokens(&cleaned, &mut signals);
    signals
}

fn scan_prose_tokens(cleaned: &str, signals: &mut ParsedPostSignals) {
    let bytes = cleaned.as_bytes();
    let mut idx = 0usize;
    while idx < bytes.len() {
        let b = bytes[idx];
        let prev_ok = idx == 0 || is_boundary_before(bytes[idx - 1]);

        if b == b'@' && prev_ok {
            if idx + 1 < bytes.len() && bytes[idx + 1] == b'#' {
                let start = idx + 2;
                let end = scan_ident(bytes, start);
                if end > start {
                    let raw = &cleaned[start..end];
                    if let Ok(ch) = ChannelName::parse(raw) {
                        if !ch.is_main() && !signals.channel_mentions.contains(&ch) {
                            signals.channel_mentions.push(ch);
                        }
                    }
                    idx = end;
                    continue;
                }
            } else {
                let start = idx + 1;
                let end = scan_ident(bytes, start);
                if end > start {
                    let token = &cleaned[start..end];
                    if token == "all" {
                        signals.mentions_all = true;
                    } else if is_valid_mention_token(token)
                        && !signals.member_mentions.iter().any(|m| m == token)
                    {
                        signals.member_mentions.push(token.to_owned());
                    }
                    idx = end;
                    continue;
                }
            }
        } else if b == b'#' && prev_ok {
            let start = idx + 1;
            let mut end = start;
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                end += 1;
            }
            if end > start {
                let after_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
                if after_ok {
                    if let Ok(num) = cleaned[start..end].parse::<u64>() {
                        if num > 0 {
                            let seq = Seq(num);
                            if !signals.seq_refs.contains(&seq) {
                                signals.seq_refs.push(seq);
                            }
                        }
                    }
                }
                idx = end;
                continue;
            }
        }

        idx += 1;
    }
}

fn detect_fence_open(line: &str) -> Option<(u8, usize)> {
    let trimmed = line.trim_start();
    let bytes = trimmed.as_bytes();
    let &first = bytes.first()?;
    if first != b'`' && first != b'~' {
        return None;
    }
    let len = bytes.iter().take_while(|&&b| b == first).count();
    if len < 3 {
        return None;
    }
    let info = &trimmed[len..];
    if first == b'`' && info.contains('`') {
        return None;
    }
    Some((first, len))
}

fn is_fence_close(line: &str, fence_byte: u8, min_len: usize) -> bool {
    let trimmed = line.trim_start();
    let bytes = trimmed.as_bytes();
    let len = bytes.iter().take_while(|&&b| b == fence_byte).count();
    len >= min_len && trimmed[len..].trim().is_empty()
}

fn strip_inline_code_spans(prose: &str) -> String {
    let bytes = prose.as_bytes();
    let mut out = String::with_capacity(prose.len());
    let mut idx = 0usize;

    while idx < bytes.len() {
        if bytes[idx] == b'`' {
            let mut tick_end = idx;
            while tick_end < bytes.len() && bytes[tick_end] == b'`' {
                tick_end += 1;
            }
            let tick_len = tick_end - idx;

            // Bound inline code spans within a paragraph (never match across blank lines `\n\n`).
            let mut pos = tick_end;
            let mut close_end = None;
            while pos < bytes.len() {
                if bytes[pos] == b'\n' && pos + 1 < bytes.len() && bytes[pos + 1] == b'\n' {
                    break;
                }
                if bytes[pos] == b'`' {
                    let run_start = pos;
                    while pos < bytes.len() && bytes[pos] == b'`' {
                        pos += 1;
                    }
                    if pos - run_start == tick_len {
                        close_end = Some(pos);
                        break;
                    }
                } else {
                    pos += 1;
                }
            }

            if let Some(end) = close_end {
                out.push(' ');
                idx = end;
            } else {
                out.push_str(&prose[idx..tick_end]);
                idx = tick_end;
            }
        } else {
            let next_tick = bytes[idx..]
                .iter()
                .position(|&b| b == b'`')
                .map_or(bytes.len(), |off| idx + off);
            out.push_str(&prose[idx..next_tick]);
            idx = next_tick;
        }
    }

    out
}

fn scan_leading_addresses<'a>(line: &'a str, signals: &mut ParsedPostSignals) -> &'a str {
    let mut rest = line.trim_start();
    if let Some(after_to) = rest
        .strip_prefix("To:")
        .or_else(|| rest.strip_prefix("to:"))
        .or_else(|| rest.strip_prefix("TO:"))
    {
        let candidate = after_to.trim_start();
        if candidate.starts_with('@') {
            rest = candidate;
        }
    }

    while rest.starts_with('@') {
        let bytes = rest.as_bytes();
        let consumed = if bytes.len() > 1 && bytes[1] == b'#' {
            let end = scan_ident(bytes, 2);
            if end > 2 {
                if let Ok(ch) = ChannelName::parse(&rest[2..end])
                    && !ch.is_main()
                    && !signals.addressed_channels.contains(&ch)
                {
                    signals.addressed_channels.push(ch);
                }
                end
            } else {
                break;
            }
        } else {
            let end = scan_ident(bytes, 1);
            if end > 1 {
                let token = &rest[1..end];
                if token == "all" {
                    signals.addressed_all = true;
                } else if is_valid_mention_token(token)
                    && !signals.addressed_members.iter().any(|m| m == token)
                {
                    signals.addressed_members.push(token.to_owned());
                }
                end
            } else {
                break;
            }
        };

        let after_tok = &rest[consumed..];
        let trimmed_sep = after_tok.trim_start_matches([',', ':', ';']);
        if trimmed_sep.is_empty() {
            rest = "";
            break;
        }
        if !trimmed_sep.starts_with(char::is_whitespace) {
            break;
        }
        rest = trimmed_sep.trim_start();
    }

    rest
}

fn is_no_wake_tag_prefix(lower_head: &str) -> bool {
    lower_head.starts_with("[fyi]")
        || lower_head.starts_with("[no-wake]")
        || lower_head.starts_with("[info]")
        || lower_head.starts_with("[status]")
}

fn is_informational_head(lower_head: &str) -> bool {
    lower_head == "ack"
        || lower_head.starts_with("ack ")
        || lower_head.starts_with("ack:")
        || lower_head.starts_with("ack.")
        || lower_head.starts_with("fyi ")
        || lower_head.starts_with("fyi:")
        || lower_head.starts_with("status:")
        || lower_head.starts_with("heads-up:")
        || lower_head.starts_with("heads up:")
}

const fn is_boundary_before(b: u8) -> bool {
    !(b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'@' || b == b'#')
}

fn scan_ident(bytes: &[u8], start: usize) -> usize {
    let mut end = start;
    while end < bytes.len() {
        let c = bytes[end];
        if c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-' || c == b'_' {
            end += 1;
        } else {
            break;
        }
    }
    end
}

fn is_valid_mention_token(token: &str) -> bool {
    let bytes = token.as_bytes();
    let Some(&first) = bytes.first() else {
        return false;
    };
    bytes.len() <= 24 && (first.is_ascii_lowercase() || first.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screenshot_path_safety() {
        let f = |p: &str| ScreenshotFlag {
            path: p.into(),
            caption: "c".into(),
        };
        let tmp = std::env::temp_dir();
        for good in ["a.PNG", "a.webp"] {
            let path = tmp.join(good);
            assert!(f(&path.to_string_lossy()).is_servable_image(), "{good}");
        }
        for bad in [
            "a.png",
            "/tmp/../a.png",
            "/tmp/a.txt",
            "/etc/passwd",
            "/tmp/png",
        ] {
            assert!(!f(bad).is_servable_image(), "{bad}");
        }
    }

    #[test]
    fn parses_mentions_channels_seq_and_screenshots() {
        let text = "@auth-builder @#parser check #4 and #12, notify @all\n\
                    @coordinator [done] finished auth\n\
                    Screenshot: /tmp/login.png | OAuth device login view";
        let sig = parse_post_signals(text);
        assert_eq!(sig.member_mentions, vec!["auth-builder", "coordinator"]);
        assert_eq!(
            sig.channel_mentions,
            vec![ChannelName::parse("parser").unwrap_or_else(|_| unreachable!())]
        );
        assert!(sig.mentions_all);
        assert_eq!(sig.seq_refs, vec![Seq(4), Seq(12)]);
        assert!(sig.is_done());
        assert!(!sig.is_stall());
        assert_eq!(sig.screenshots.len(), 1);
        assert_eq!(sig.screenshots[0].path, "/tmp/login.png");
        assert_eq!(sig.screenshots[0].caption, "OAuth device login view");
    }

    #[test]
    fn ignores_email_addresses_and_at_hash_main() {
        let sig = parse_post_signals("contact dev@example.com or @#main");
        assert_eq!(sig.member_mentions, Vec::<String>::new());
        assert_eq!(sig.channel_mentions, Vec::<ChannelName>::new());
        assert!(!sig.mentions_all);
    }

    #[test]
    fn ignores_mid_sentence_done_prose_mentions() {
        let prose = parse_post_signals(
            "Re #11: builder rebases and posts [done] to reviewer. Coordinator has nothing to do.",
        );
        assert!(!prose.is_done());

        let terminal = parse_post_signals("[done] Milestone 3 landed and verified.");
        assert!(terminal.is_done());

        let addressed = parse_post_signals("@reviewer @spec-challenger [done] ready");
        assert!(addressed.is_done());
    }

    #[test]
    fn mid_body_or_trailing_fyi_does_not_suppress_addressed_wake() {
        let trailing = parse_post_signals(
            "@builder-t1 Blocking finding: handle empty input.\n\n[fyi] Not blocking: rename later.",
        );
        assert!(!trailing.informational);
        assert_eq!(trailing.addressed_members, vec!["builder-t1"]);

        let leading = parse_post_signals("[fyi] @builder-t1 status update only.");
        assert!(leading.informational);

        let after_shot = parse_post_signals(
            "Screenshot: /tmp/preview.png | Preview\n[no-wake] @builder-t1 status only.",
        );
        assert!(after_shot.informational);
    }
}
