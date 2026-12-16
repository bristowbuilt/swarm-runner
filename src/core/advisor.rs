use std::collections::BTreeSet;
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::core::error::CoreError;
use crate::core::types::{ProofTier, WorkflowMode};

pub const MAX_ADVISOR_MEMORY_LINES: usize = 120;
pub const MAX_USER_MEMORY_LINES: usize = 80;
pub const MAX_INTERVIEW_QUESTIONS: usize = 4;
pub const MIN_INTERVIEW_OPTIONS: usize = 2;
pub const MAX_INTERVIEW_OPTIONS: usize = 6;
pub const MAX_ATTACHMENTS_PER_MESSAGE: usize = 4;
pub const MAX_ATTACHMENT_BYTES: usize = 25 * 1024 * 1024;
pub const SUPPORTED_IMAGE_MIMES: &[&str] = &["image/png", "image/jpeg", "image/webp", "image/gif"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentPromptMeta {
    pub filename: String,
    pub mime_type: String,
    pub size_bytes: usize,
    pub abs_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedAttachment {
    pub filename: String,
    pub mime_type: String,
    pub extension: &'static str,
    pub bytes: Vec<u8>,
}

#[path = "advisor_prompts.rs"]
mod advisor_prompts;
#[path = "repo_levers.rs"]
mod repo_levers;

pub use advisor_prompts::{DEFAULT_ADVISOR_MEMORY, DEFAULT_USER_MEMORY};
pub use repo_levers::*;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunDigest {
    pub run_id: String,
    pub title: String,
    pub status: String,
    pub summary: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InterviewOption {
    pub label: String,
    #[serde(default)]
    pub recommended: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InterviewQuestion {
    pub id: String,
    pub prompt: String,
    #[serde(default)]
    pub multi_select: bool,
    pub options: Vec<InterviewOption>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CardStatus {
    Pending,
    Submitted,
    Dismissed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InterviewAnswer {
    pub question_id: String,
    pub selected: Vec<String>,
    #[serde(default)]
    pub custom_note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InterviewCard {
    pub id: String,
    pub title: String,
    pub questions: Vec<InterviewQuestion>,
    pub status: CardStatus,
    #[serde(default)]
    pub answers: Vec<InterviewAnswer>,
    pub created_at_utc: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BriefStatus {
    Pending,
    Launched,
    Dismissed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BriefProposal {
    pub id: String,
    pub title: String,
    pub goal: String,
    #[serde(default)]
    pub locked_decisions: Vec<String>,
    pub proof_tier: ProofTier,
    #[serde(default)]
    pub workflow_mode: WorkflowMode,
    #[serde(default)]
    pub benchmark_required: bool,
    pub status: BriefStatus,
    #[serde(default)]
    pub launched_run_id: Option<String>,
    pub created_at_utc: String,
}

/// Validates and normalizes an advisor or user Markdown memory document under a strict line budget
/// so curated memory never rots into an append-only junk drawer.
pub fn validate_memory_update(content: &str, max_lines: usize) -> Result<String, CoreError> {
    let normalized = content.replace("\r\n", "\n");
    let trimmed = normalized.trim();
    if trimmed.is_empty() {
        return Err(CoreError::InvalidConfig(
            "memory content must not be empty".to_owned(),
        ));
    }
    let lines: Vec<&str> = trimmed.lines().map(str::trim_end).collect();
    if lines.len() > max_lines {
        return Err(CoreError::InvalidConfig(format!(
            "memory exceeds line budget ({} lines > max {max_lines}); distill and prune stale entries instead of appending",
            lines.len()
        )));
    }
    Ok(format!("{}\n", lines.join("\n")))
}

/// Validates a structured Advisor interview card (`ask_interview`).
pub fn validate_interview_card(
    title: &str,
    questions: &[InterviewQuestion],
) -> Result<(), CoreError> {
    if title.trim().is_empty() {
        return Err(CoreError::InvalidConfig(
            "interview title must not be empty".to_owned(),
        ));
    }
    if questions.is_empty() || questions.len() > MAX_INTERVIEW_QUESTIONS {
        return Err(CoreError::InvalidConfig(format!(
            "interview must contain between 1 and {MAX_INTERVIEW_QUESTIONS} focused questions (got {})",
            questions.len()
        )));
    }
    let mut seen_ids = BTreeSet::new();
    for q in questions {
        let id = q.id.trim();
        if id.is_empty() {
            return Err(CoreError::InvalidConfig(
                "interview question id must not be empty".to_owned(),
            ));
        }
        if !seen_ids.insert(id.to_owned()) {
            return Err(CoreError::InvalidConfig(format!(
                "duplicate interview question id '{id}'"
            )));
        }
        if q.prompt.trim().is_empty() {
            return Err(CoreError::InvalidConfig(format!(
                "interview question '{id}' prompt must not be empty"
            )));
        }
        if q.options.len() < MIN_INTERVIEW_OPTIONS || q.options.len() > MAX_INTERVIEW_OPTIONS {
            return Err(CoreError::InvalidConfig(format!(
                "interview question '{id}' must provide {MIN_INTERVIEW_OPTIONS}..={MAX_INTERVIEW_OPTIONS} options (got {})",
                q.options.len()
            )));
        }
        for opt in &q.options {
            if opt.label.trim().is_empty() {
                return Err(CoreError::InvalidConfig(format!(
                    "interview question '{id}' contains an empty option label"
                )));
            }
        }
    }
    Ok(())
}

/// Builds default answers selecting the recommended option (or first option if none marked)
/// for every question in an interview card.
pub fn recommended_interview_answers(card: &InterviewCard) -> Vec<InterviewAnswer> {
    card.questions
        .iter()
        .map(|q| {
            let pick = q
                .options
                .iter()
                .find(|o| o.recommended)
                .or_else(|| q.options.first())
                .map(|o| o.label.clone())
                .into_iter()
                .collect();
            InterviewAnswer {
                question_id: q.id.clone(),
                selected: pick,
                custom_note: None,
            }
        })
        .collect()
}

/// Formats submitted interview answers into a structured user turn message for the Advisor.
pub fn format_interview_answers_message(
    card: &InterviewCard,
    answers: &[InterviewAnswer],
) -> String {
    let mut out = format!("Interview answers for \"{}\":\n", card.title.trim());
    for q in &card.questions {
        let ans = answers.iter().find(|a| a.question_id == q.id);
        let chosen = ans.map_or_else(
            || "(skipped)".to_owned(),
            |a| {
                let mut parts: Vec<String> = a
                    .selected
                    .iter()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .collect();
                if let Some(note) = a
                    .custom_note
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    parts.push(format!("Other: {note}"));
                }
                if parts.is_empty() {
                    "(no selection)".to_owned()
                } else {
                    parts.join("; ")
                }
            },
        );
        let _ = writeln!(out, "- **{}** → {chosen}", q.prompt.trim());
    }
    out.push_str(
        "\nSynthesize these locked decisions into a self-contained `propose_swarm_brief` card (and distill any durable preferences into repo memory if appropriate).",
    );
    out
}

/// Validates a Brief Preview proposal before persisting and rendering the Launch card.
pub fn validate_brief_proposal(title: &str, goal: &str) -> Result<(), CoreError> {
    if title.trim().is_empty() {
        return Err(CoreError::InvalidConfig(
            "brief title must not be empty".to_owned(),
        ));
    }
    if goal.trim().is_empty() {
        return Err(CoreError::InvalidConfig(
            "brief goal must not be empty".to_owned(),
        ));
    }
    Ok(())
}

/// Deterministic URL-safe repository identifier derived from a canonical path (`<slug>-<hash8>`).
pub fn derive_repo_id(canonical_path: &str) -> String {
    let base_name = canonical_path
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("repo");
    let mut slug = String::new();
    for ch in base_name.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() {
            slug.push(lower);
        } else if !slug.ends_with('-') && !slug.is_empty() {
            slug.push('-');
        }
    }
    let slug = slug.trim_matches('-');
    let slug = if slug.is_empty() { "repo" } else { slug };
    let slug: String = slug.chars().take(24).collect();
    // FNV-1a 64-bit hash for deterministic collision-resistant suffix (pure, zero deps).
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in canonical_path.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!(
        "{slug}-{:08x}",
        u32::try_from(hash & 0xffff_ffff).unwrap_or(0)
    )
}

use advisor_prompts::ADVISOR_MCP_TOOLS;

const DANGEROUS_SHELL_TOKENS: &[&str] = &[
    ">",
    ">>",
    "| tee",
    "sed -i",
    "perl -i",
    "rm ",
    "rmdir ",
    "mv ",
    "cp ",
    "chmod ",
    "chown ",
    "touch ",
    "mkdir ",
    "git commit",
    "git push",
    "git checkout",
    "git switch",
    "git reset",
    "git clean",
    "git merge",
    "git rebase",
    "git cherry-pick",
    "git apply",
    "git add",
    "git stash",
    "cargo fmt",
    "cargo fix",
    "npm install",
    "pnpm install",
    "open(",
    "writefile",
    "write_file",
];

/// Pure permission predicate enforcing read-only repo discipline for Advisor ACP turns.
/// Allows read/search/think/fetch tools, the 5 Advisor MCP tools, and read-only inspection
/// commands; denies edits, writes, deletes, and mutating shell commands fail-closed.
pub fn is_read_only_acp_tool_allowed(kind: Option<&str>, title: Option<&str>) -> bool {
    let kind_norm = kind.map(str::trim).map(str::to_ascii_lowercase);
    let title_raw = title.map_or("", str::trim);
    let title_lower = title_raw.to_ascii_lowercase();

    match kind_norm.as_deref() {
        Some("read" | "search" | "think" | "fetch") => true,
        Some("execute") => is_safe_read_only_command(&title_lower),
        Some("other") | None => {
            if names_advisor_tool(&title_lower) {
                return true;
            }
            if title_lower.is_empty() || contains_mutating_tool_name(&title_lower) {
                return false;
            }
            title_lower.contains("read")
                || title_lower.contains("list")
                || title_lower.contains("search")
                || title_lower.contains("grep")
                || title_lower.contains("find")
                || title_lower.contains("glob")
                || title_lower.contains("view")
        }
        Some(_) => false,
    }
}

fn names_advisor_tool(title_lower: &str) -> bool {
    ADVISOR_MCP_TOOLS
        .iter()
        .any(|tool| title_names_tool(title_lower, tool))
}

/// True when the title is a call to the MCP tool `tool`: its first word is the tool's own name
/// (`raise_decision`, `raise_decision (swarm MCP Server)`) or that name behind an MCP prefix
/// (`mcp_swarm_raise_decision` or `mcp__swarm__raise_decision`). Antigravity's real titles
/// read `Run mcp_swarm_raise_decision` or `MCP Tool <name>` (seen live), so a leading `mcp tool `
/// prefix or one leading `run` is skipped. Anything else that merely mentions the name, such as
/// `write_file raise_decision` or `raise_decision.rs`, is not a call to it.
/// Only asked for tool kinds that are not edits, deletes or shell commands.
pub fn title_names_tool(title_lower: &str, tool: &str) -> bool {
    let stripped = title_lower.strip_prefix("mcp tool ");
    let mut words = stripped.unwrap_or(title_lower).split_whitespace();
    let first = if stripped.is_some() {
        words.next()
    } else {
        match words.next() {
            Some("run") => words.next(),
            word => word,
        }
    }
    .unwrap_or("");
    let first = first.strip_suffix(':').unwrap_or(first);
    first == tool
        || (first.starts_with("mcp_")
            && first
                .strip_suffix(tool)
                .is_some_and(|rest| rest.ends_with('_')))
}

fn contains_mutating_tool_name(title_lower: &str) -> bool {
    const FORBIDDEN: &[&str] = &[
        "write",
        "edit",
        "replace",
        "delete",
        "remove",
        "patch",
        "create_file",
        "apply_patch",
        "mkdir",
    ];
    FORBIDDEN.iter().any(|tok| title_lower.contains(tok))
}

fn is_safe_read_only_command(cmd_lower: &str) -> bool {
    let trimmed = cmd_lower.trim();
    if trimmed.is_empty() {
        return false;
    }
    // Strip harmless stderr-only redirections before checking for file-writing `>` / `>>`.
    let scrubbed = trimmed
        .replace("2>/dev/null", "")
        .replace("2> /dev/null", "")
        .replace("2>&1", "");
    !DANGEROUS_SHELL_TOKENS
        .iter()
        .any(|tok| scrubbed.contains(tok))
}

/// Composes the crisp boot system prompt for a fresh Advisor session (eliminating context rot
/// while restoring curated memory, discovered repo levers, and recent swarm run digests).
pub fn compose_advisor_boot_context_with_levers(
    repo_name: &str,
    repo_path: &str,
    user_md: &str,
    advisor_md: &str,
    recent_runs: &[RunDigest],
    active_run_summary: Option<&str>,
    levers: &RepoLeversSummary,
) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "You are the persistent technical Advisor for repository `{repo_name}` (`{repo_path}`)."
    );
    out.push_str(advisor_prompts::ADVISOR_BOOT_RULES_AND_STYLE);

    let _ = writeln!(
        out,
        "\n## Global User Memory (`~/.swarm-runner/user.md`)\n{}",
        user_md.trim()
    );
    let _ = writeln!(
        out,
        "\n## Repository Memory (`{repo_name}/.swarm/advisor.md`)\n{}",
        advisor_md.trim()
    );

    let levers_section = format_repo_levers_context(levers);
    if !levers_section.is_empty() {
        let _ = writeln!(out, "\n{}", levers_section.trim());
    }

    if let Some(active) = active_run_summary {
        let _ = writeln!(out, "\n## Currently Active Swarm\n{active}");
    }

    if !recent_runs.is_empty() {
        out.push_str("\n## Recent Swarm Runs\n");
        for run in recent_runs.iter().take(5) {
            let _ = writeln!(
                out,
                "- `{}` [{}] **{}**: {}",
                run.run_id,
                run.status,
                run.title.trim(),
                run.summary.trim()
            );
        }
    }

    out
}

/// Composes the crisp boot system prompt for a fresh Advisor session (eliminating context rot
/// while restoring curated memory + recent swarm run digests).
pub fn compose_advisor_boot_context(
    repo_name: &str,
    repo_path: &str,
    user_md: &str,
    advisor_md: &str,
    recent_runs: &[RunDigest],
    active_run_summary: Option<&str>,
) -> String {
    compose_advisor_boot_context_with_levers(
        repo_name,
        repo_path,
        user_md,
        advisor_md,
        recent_runs,
        active_run_summary,
        &RepoLeversSummary::default(),
    )
}

const B64_ENCODE_TABLE: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Encodes arbitrary bytes into standard RFC 4648 base64 with `=` padding.
pub fn encode_base64(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = usize::from(chunk[0]);
        let b1 = chunk.get(1).copied().map_or(0usize, usize::from);
        let b2 = chunk.get(2).copied().map_or(0usize, usize::from);
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(char::from(B64_ENCODE_TABLE[(triple >> 18) & 0x3F]));
        out.push(char::from(B64_ENCODE_TABLE[(triple >> 12) & 0x3F]));
        if chunk.len() > 1 {
            out.push(char::from(B64_ENCODE_TABLE[(triple >> 6) & 0x3F]));
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(char::from(B64_ENCODE_TABLE[triple & 0x3F]));
        } else {
            out.push('=');
        }
    }
    out
}

fn decode_b64_sextet(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

/// Decodes standard RFC 4648 base64 into raw bytes, rejecting malformed input fail-closed.
pub fn decode_base64(input: &str) -> Result<Vec<u8>, CoreError> {
    let bytes = input.as_bytes();
    if bytes.len() % 4 != 0 {
        return Err(CoreError::InvalidConfig(
            "invalid base64 length (must be a multiple of 4)".to_owned(),
        ));
    }
    if bytes.is_empty() {
        return Ok(Vec::new());
    }

    let total_chunks = bytes.len() / 4;
    let mut out = Vec::with_capacity(total_chunks * 3);
    for (idx, chunk) in bytes.chunks_exact(4).enumerate() {
        let is_last = idx + 1 == total_chunks;
        let Some(v0) = decode_b64_sextet(chunk[0]) else {
            return Err(CoreError::InvalidConfig(
                "invalid base64 character".to_owned(),
            ));
        };
        let Some(v1) = decode_b64_sextet(chunk[1]) else {
            return Err(CoreError::InvalidConfig(
                "invalid base64 character".to_owned(),
            ));
        };

        if chunk[2] == b'=' {
            if !is_last || chunk[3] != b'=' {
                return Err(CoreError::InvalidConfig(
                    "invalid base64 padding".to_owned(),
                ));
            }
            if (v1 & 0x0F) != 0 {
                return Err(CoreError::InvalidConfig(
                    "non-canonical base64 trailing bits".to_owned(),
                ));
            }
            out.push((v0 << 2) | (v1 >> 4));
            continue;
        }

        let Some(v2) = decode_b64_sextet(chunk[2]) else {
            return Err(CoreError::InvalidConfig(
                "invalid base64 character".to_owned(),
            ));
        };

        if chunk[3] == b'=' {
            if !is_last {
                return Err(CoreError::InvalidConfig(
                    "invalid base64 padding".to_owned(),
                ));
            }
            if (v2 & 0x03) != 0 {
                return Err(CoreError::InvalidConfig(
                    "non-canonical base64 trailing bits".to_owned(),
                ));
            }
            out.push((v0 << 2) | (v1 >> 4));
            out.push((v1 << 4) | (v2 >> 2));
            continue;
        }

        let Some(v3) = decode_b64_sextet(chunk[3]) else {
            return Err(CoreError::InvalidConfig(
                "invalid base64 character".to_owned(),
            ));
        };

        out.push((v0 << 2) | (v1 >> 4));
        out.push((v1 << 4) | (v2 >> 2));
        out.push((v2 << 6) | v3);
    }

    Ok(out)
}

/// Sniffs a supported image MIME type strictly from raw magic bytes.
pub fn sniff_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else {
        None
    }
}

/// Maps a supported image MIME type to its canonical lowercase file extension.
pub fn mime_to_extension(mime: &str) -> Option<&'static str> {
    match mime.trim().to_ascii_lowercase().as_str() {
        "image/png" => Some("png"),
        "image/jpeg" => Some("jpg"),
        "image/webp" => Some("webp"),
        "image/gif" => Some("gif"),
        _ => None,
    }
}

/// Sanitizes an untrusted client attachment filename into a safe single-segment basename.
pub fn sanitize_attachment_filename(raw: &str, fallback_ext: &str) -> String {
    let basename = raw
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("");
    let mut cleaned: String = basename
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '/' | '\\'))
        .collect();
    while cleaned.contains("..") {
        cleaned = cleaned.replace("..", ".");
    }
    let trimmed = cleaned.trim().trim_matches('.');
    let limited: String = trimmed.chars().take(120).collect();
    let final_name = limited.trim().trim_matches('.');
    if final_name.is_empty() {
        let ext: String = fallback_ext
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .map(|c| c.to_ascii_lowercase())
            .collect();
        let ext_str = if ext.is_empty() { "bin" } else { ext.as_str() };
        format!("attachment.{ext_str}")
    } else {
        final_name.to_owned()
    }
}

/// Validates an attachment identifier to prevent path traversal or delimiter injection.
pub fn validate_attachment_id(id: &str) -> Result<(), CoreError> {
    if id.is_empty() || id.len() > 128 {
        return Err(CoreError::InvalidConfig(
            "attachment id must be between 1 and 128 characters".to_owned(),
        ));
    }
    if !id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(CoreError::InvalidConfig(format!(
            "invalid attachment id '{id}': only ASCII letters, digits, '-' and '_' are allowed"
        )));
    }
    Ok(())
}

/// Validates an incoming image attachment (size bounds, declared MIME, magic-byte match, filename).
pub fn validate_image_attachment(
    filename: &str,
    declared_mime: &str,
    bytes: Vec<u8>,
) -> Result<ValidatedAttachment, CoreError> {
    let declared = declared_mime.trim().to_ascii_lowercase();
    let Some(extension) = mime_to_extension(&declared) else {
        return Err(CoreError::InvalidConfig(format!(
            "unsupported image MIME type '{declared_mime}'; allowed: {}",
            SUPPORTED_IMAGE_MIMES.join(", ")
        )));
    };
    if bytes.is_empty() {
        return Err(CoreError::InvalidConfig(
            "attachment image must not be empty".to_owned(),
        ));
    }
    if bytes.len() > MAX_ATTACHMENT_BYTES {
        return Err(CoreError::InvalidConfig(format!(
            "attachment exceeds maximum size ({} bytes > max {MAX_ATTACHMENT_BYTES} bytes)",
            bytes.len()
        )));
    }
    let Some(sniffed) = sniff_image_mime(&bytes) else {
        return Err(CoreError::InvalidConfig(
            "attachment bytes do not match any supported image format (PNG, JPEG, WebP, GIF)"
                .to_owned(),
        ));
    };
    if sniffed != declared {
        return Err(CoreError::InvalidConfig(format!(
            "attachment MIME mismatch: declared '{declared}' does not match detected '{sniffed}'"
        )));
    }
    let safe_filename = sanitize_attachment_filename(filename, extension);
    Ok(ValidatedAttachment {
        filename: safe_filename,
        mime_type: sniffed.to_owned(),
        extension,
        bytes,
    })
}

/// Validates an Advisor chat message submission (non-empty text or 1..=4 attachments).
pub fn validate_advisor_message_submission(
    text: &str,
    attachment_count: usize,
) -> Result<(), CoreError> {
    if attachment_count > MAX_ATTACHMENTS_PER_MESSAGE {
        return Err(CoreError::InvalidConfig(format!(
            "too many attachments ({attachment_count} > max {MAX_ATTACHMENTS_PER_MESSAGE})"
        )));
    }
    if attachment_count == 0 && text.trim().is_empty() {
        return Err(CoreError::InvalidConfig(
            "message must include text or at least one image attachment".to_owned(),
        ));
    }
    Ok(())
}

/// Formats persisted attachment metadata (filename, MIME, byte size, absolute disk path)
/// for injection into Advisor prompts.
pub fn format_attachment_context(attachments: &[AttachmentPromptMeta]) -> String {
    if attachments.is_empty() {
        return String::new();
    }
    let mut out = String::from(
        "## Attached Images\n\
         The user attached the following image file(s) on disk (inspect via `read_file`/`Read` and cite absolute paths in Swarm briefs when relevant):\n",
    );
    for att in attachments {
        let _ = writeln!(
            out,
            "- `{}` ({}, {} bytes): `{}`",
            att.filename, att.mime_type, att.size_bytes, att.abs_path
        );
    }
    out
}

/// Pure transition guard for dismissing an Advisor Interview Card.
///
/// Semantics:
/// - `CardStatus::Pending` -> `true` (transitions to `CardStatus::Dismissed`)
/// - `CardStatus::Dismissed` -> `true` (idempotent clean dismissal)
/// - `CardStatus::Submitted` -> `false` (terminal committed state cannot be dismissed)
pub const fn can_dismiss_interview(status: CardStatus) -> bool {
    matches!(status, CardStatus::Pending | CardStatus::Dismissed)
}

/// Pure transition guard for dismissing an Advisor Brief Proposal.
///
/// Semantics:
/// - `BriefStatus::Pending` -> `true` (transitions to `BriefStatus::Dismissed`)
/// - `BriefStatus::Dismissed` -> `true` (idempotent clean dismissal)
/// - `BriefStatus::Launched` -> `false` (already-launched brief cannot be dismissed)
pub const fn can_dismiss_brief(status: BriefStatus) -> bool {
    matches!(status, BriefStatus::Pending | BriefStatus::Dismissed)
}

/// Formats a focused, self-contained Advisor revision prompt for an existing `BriefProposal`
/// and user feedback.
///
/// The prompt MUST include `brief.id`, `brief.title`, `brief.goal`, every non-empty entry of
/// `brief.locked_decisions`, `brief.proof_tier`, the user `feedback`, and explicit instructions
/// to call `update_swarm_brief` in place rather than creating a duplicate brief.
pub fn format_brief_revision_prompt(brief: &BriefProposal, feedback: &str) -> String {
    let brief_id = brief.id.trim();
    let title = brief.title.trim();
    let goal = brief.goal.trim();
    let tier = brief.proof_tier.as_str();

    let mut out = String::new();
    let _ = writeln!(
        out,
        "Revise existing pending swarm brief `{brief_id}` in place."
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "## Current Brief");
    let _ = writeln!(out, "- **Brief ID:** `{brief_id}`");
    let _ = writeln!(out, "- **Title:** {title}");
    let _ = writeln!(
        out,
        "- **Proof Tier:** `{tier}` | **Workflow:** `{}`",
        brief.workflow_mode.as_str()
    );
    let clean_decisions: Vec<&str> = brief
        .locked_decisions
        .iter()
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if !clean_decisions.is_empty() {
        out.push_str("\n### Locked Decisions\n");
        for decision in clean_decisions {
            let _ = writeln!(out, "- {decision}");
        }
    }
    let _ = writeln!(out, "\n### Goal\n{goal}");
    let _ = writeln!(out, "\n## Requested Revision Feedback\n{}", feedback.trim());
    let _ = write!(
        out,
        "\n## Instructions\n\
         Inspect the codebase read-only if needed, then update brief `{brief_id}` IN PLACE by calling `update_swarm_brief(brief_id=\"{brief_id}\", ...)` with the revised `title`, `goal`, `locked_decisions`, `proof_tier`, and/or `workflow_mode`. Do NOT call `propose_swarm_brief` or create a duplicate brief. End your turn cleanly after updating."
    );
    out.trim().to_owned()
}
