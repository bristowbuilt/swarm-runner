//! Shared review-input assembly for every reviewer (`BlindJudge`, `DiffReview`, `TraceAudit`,
//! `SpecReview`): classifies generated/vendored files, builds a manifest with hand-written code
//! first, partitions unclipped per-file diffs into bounded batches so no hand-written byte is
//! ever silently dropped, and runs coverage-tracked reviewer turns.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;

use swarm_core::council::ReviewCoverage;
use swarm_core::paths::normalize_repo_path;
use swarm_core::scheduler::{DiffReviewFollowup, SchedulerAction};
use swarm_git::tree::{changed_file_stats, linguist_generated_paths, unified_diff_for_paths};

use crate::context::RunCtx;
use crate::error::EngineError;
use crate::review_generated::{classify_generated, classify_oversized_json_blob};

/// Target byte budget of hand-written diff per reviewer turn before splitting into batches.
/// No byte of any hand-written file is ever dropped; excess is delivered in subsequent batches.
pub(crate) const MAX_REVIEW_BATCH_BYTES: usize = 160 * 1024;

/// One hand-written changed file with its stats and full unclipped unified diff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReviewFile {
    pub path: String,
    pub added_lines: Option<u64>,
    pub deleted_lines: Option<u64>,
    pub is_binary: bool,
    pub diff: String,
}

impl ReviewFile {
    pub(crate) fn diff_bytes(&self) -> usize {
        self.diff.len()
    }
}

/// One generated or vendored changed file named in the manifest but not pasted line by line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GeneratedFile {
    pub path: String,
    pub added_lines: Option<u64>,
    pub deleted_lines: Option<u64>,
    pub is_binary: bool,
    pub reason: String,
}

/// One unclipped slice of a file's unified diff inside a [`DiffBatch`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiffChunk {
    pub path: String,
    /// `Some((part, total))` when one file's diff spans multiple batches.
    pub part: Option<(usize, usize)>,
    pub diff: String,
}

/// One turn's worth of unclipped hand-written diffs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiffBatch {
    pub files: Vec<String>,
    pub chunks: Vec<DiffChunk>,
}

impl DiffBatch {
    /// Files whose full diff has been delivered once this batch runs (unsplit files, plus
    /// split files once their final part `part == total` is delivered).
    pub(crate) fn completed_paths(&self) -> Vec<String> {
        self.chunks
            .iter()
            .filter(|c| c.part.is_none_or(|(part, total)| part >= total))
            .map(|c| c.path.clone())
            .collect()
    }

    /// Every file shown in this batch (complete or partial split chunk), normalized.
    pub(crate) fn shown_paths(&self) -> Vec<String> {
        self.chunks
            .iter()
            .filter_map(|c| normalize_repo_path(&c.path))
            .collect()
    }

    pub(crate) fn render_diff(&self) -> String {
        let mut out = String::new();
        for chunk in &self.chunks {
            if let Some((part, total)) = chunk.part {
                let _ = writeln!(out, "# File `{}` (part {part} of {total})", chunk.path);
            }
            out.push_str(&chunk.diff);
            if !chunk.diff.ends_with('\n') {
                out.push('\n');
            }
        }
        out
    }
}

/// Complete manifest and unclipped hand-written diffs for a commit range `from..to`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReviewPacket {
    pub hand_written: Vec<ReviewFile>,
    pub generated: Vec<GeneratedFile>,
}

impl ReviewPacket {
    /// Builds a packet from `from..to` in `repo`, using `.gitattributes` `linguist-generated`
    /// from the immutable `attr_base` commit (never from `to`), built-in generated/vendored
    /// rules, and owner-configured `extra_patterns`.
    pub(crate) async fn build(
        repo: &Path,
        attr_base: &str,
        from: &str,
        to: &str,
        extra_patterns: &[String],
    ) -> Result<Self, EngineError> {
        let stats = changed_file_stats(repo, from, to).await?;
        let all_paths: Vec<String> = stats.iter().map(|s| s.path.clone()).collect();
        let linguist = linguist_generated_paths(repo, attr_base, &all_paths).await?;
        let mut hw_stats = Vec::new();
        let mut generated = Vec::new();
        for stat in stats {
            if let Some(reason) = classify_generated(&stat.path, &linguist, extra_patterns) {
                generated.push(GeneratedFile {
                    path: stat.path,
                    added_lines: stat.added_lines,
                    deleted_lines: stat.deleted_lines,
                    is_binary: stat.is_binary,
                    reason,
                });
            } else {
                hw_stats.push(stat);
            }
        }
        let hw_paths: Vec<String> = hw_stats.iter().map(|s| s.path.clone()).collect();
        let combined = unified_diff_for_paths(repo, from, to, &hw_paths).await?;
        let mut per_file = split_unified_diff_by_file(&combined, &hw_paths);
        if per_file.len() != hw_paths.len() {
            per_file.clear();
            for path in &hw_paths {
                let diff =
                    unified_diff_for_paths(repo, from, to, std::slice::from_ref(path)).await?;
                per_file.insert(path.clone(), diff);
            }
        }
        let mut hand_written = Vec::with_capacity(hw_stats.len());
        for stat in hw_stats {
            let diff = per_file.remove(&stat.path).unwrap_or_default();
            if let Some(reason) = classify_oversized_json_blob(&stat.path, diff.len()) {
                generated.push(GeneratedFile {
                    path: stat.path,
                    added_lines: stat.added_lines,
                    deleted_lines: stat.deleted_lines,
                    is_binary: stat.is_binary,
                    reason,
                });
            } else {
                hand_written.push(ReviewFile {
                    path: stat.path,
                    added_lines: stat.added_lines,
                    deleted_lines: stat.deleted_lines,
                    is_binary: stat.is_binary,
                    diff,
                });
            }
        }
        Ok(Self {
            hand_written,
            generated,
        })
    }

    pub(crate) fn review_paths(&self) -> Vec<String> {
        self.hand_written.iter().map(|f| f.path.clone()).collect()
    }

    pub(crate) fn generated_paths(&self) -> Vec<String> {
        self.generated.iter().map(|f| f.path.clone()).collect()
    }

    /// Moves hand-written files named in `priority` to the front while preserving order.
    /// Strips trailing numeric `:line` and `:line:col` suffixes before repo-path normalization.
    pub(crate) fn prioritize_paths(&mut self, priority: &[String]) {
        let wanted: BTreeSet<String> = priority
            .iter()
            .filter_map(|p| normalize_repo_path(strip_line_col_suffix(p)))
            .collect();
        if wanted.is_empty() {
            return;
        }
        let (mut first, mut rest): (Vec<_>, Vec<_>) = self
            .hand_written
            .drain(..)
            .partition(|f| normalize_repo_path(&f.path).is_some_and(|p| wanted.contains(&p)));
        first.append(&mut rest);
        self.hand_written = first;
    }

    /// Renders the manifest with hand-written files first and generated files named separately.
    pub(crate) fn format_manifest(&self) -> String {
        let mut out = format!(
            "## Changed files manifest (hand-written: {}, generated/vendored: {})\n",
            self.hand_written.len(),
            self.generated.len()
        );
        out.push_str("\n### Hand-written files to review (hand-written first)\n");
        if self.hand_written.is_empty() {
            out.push_str("- (none)\n");
        } else {
            for f in &self.hand_written {
                let stats = format_line_counts(f.added_lines, f.deleted_lines, f.is_binary);
                let _ = writeln!(out, "- `{}` ({stats}, {} B diff)", f.path, f.diff_bytes());
            }
        }
        if !self.generated.is_empty() {
            out.push_str(
                "\n### Generated / vendored files (generated, not reviewed line by line)\n",
            );
            for g in &self.generated {
                let stats = format_line_counts(g.added_lines, g.deleted_lines, g.is_binary);
                let _ = writeln!(
                    out,
                    "- `{}` ({stats}; generated, not reviewed line by line: {})",
                    g.path, g.reason
                );
            }
        }
        out
    }

    /// Partitions all hand-written files into ordered batches of at most `max_batch_bytes` each.
    pub(crate) fn batches(&self, max_batch_bytes: usize) -> Vec<DiffBatch> {
        let all = self.review_paths();
        self.batches_for_paths(&all, max_batch_bytes)
    }

    /// Partitions the selected hand-written `paths` into ordered unclipped batches.
    pub(crate) fn batches_for_paths(
        &self,
        paths: &[String],
        max_batch_bytes: usize,
    ) -> Vec<DiffBatch> {
        let limit = max_batch_bytes.max(1024);
        let wanted: BTreeSet<&str> = paths.iter().map(String::as_str).collect();
        let selected: Vec<&ReviewFile> = self
            .hand_written
            .iter()
            .filter(|f| wanted.contains(f.path.as_str()))
            .collect();
        if selected.is_empty() {
            return vec![DiffBatch {
                files: Vec::new(),
                chunks: Vec::new(),
            }];
        }
        let mut batches: Vec<DiffBatch> = Vec::new();
        let mut cur_files: Vec<String> = Vec::new();
        let mut cur_chunks: Vec<DiffChunk> = Vec::new();
        let mut cur_bytes: usize = 0;

        let flush = |batches: &mut Vec<DiffBatch>,
                     files: &mut Vec<String>,
                     chunks: &mut Vec<DiffChunk>,
                     bytes: &mut usize| {
            if !chunks.is_empty() {
                batches.push(DiffBatch {
                    files: std::mem::take(files),
                    chunks: std::mem::take(chunks),
                });
                *bytes = 0;
            }
        };

        for file in selected {
            if file.diff_bytes() > limit {
                flush(
                    &mut batches,
                    &mut cur_files,
                    &mut cur_chunks,
                    &mut cur_bytes,
                );
                let parts = split_large_file_diff(&file.diff, limit);
                let total = parts.len();
                for (idx, part) in parts.into_iter().enumerate() {
                    batches.push(DiffBatch {
                        files: vec![file.path.clone()],
                        chunks: vec![DiffChunk {
                            path: file.path.clone(),
                            part: Some((idx + 1, total)),
                            diff: part,
                        }],
                    });
                }
                continue;
            }
            if !cur_chunks.is_empty() && cur_bytes.saturating_add(file.diff_bytes()) > limit {
                flush(
                    &mut batches,
                    &mut cur_files,
                    &mut cur_chunks,
                    &mut cur_bytes,
                );
            }
            cur_bytes = cur_bytes.saturating_add(file.diff_bytes());
            cur_files.push(file.path.clone());
            cur_chunks.push(DiffChunk {
                path: file.path.clone(),
                part: None,
                diff: file.diff.clone(),
            });
        }
        flush(
            &mut batches,
            &mut cur_files,
            &mut cur_chunks,
            &mut cur_bytes,
        );
        batches
    }
}

fn format_line_counts(added: Option<u64>, deleted: Option<u64>, is_binary: bool) -> String {
    if is_binary {
        "binary".to_owned()
    } else {
        format!("+{} / -{} lines", added.unwrap_or(0), deleted.unwrap_or(0))
    }
}

/// Splits `git diff-tree -p --no-renames` output into per-file sections matching `ordered_paths`.
/// Inside unified diff hunks every line begins with `' '`, `'+'`, `'-'`, or `'\\'`, so a line
/// starting with `"diff --git "` at column 0 is unambiguously a new file section.
pub(crate) fn split_unified_diff_by_file(
    unified: &str,
    ordered_paths: &[String],
) -> BTreeMap<String, String> {
    let mut sections: Vec<String> = Vec::new();
    let mut current = String::new();
    for line in unified.split_inclusive('\n') {
        if line.starts_with("diff --git ") && !current.is_empty() {
            sections.push(std::mem::take(&mut current));
        }
        current.push_str(line);
    }
    if !current.is_empty() {
        sections.push(current);
    }
    if sections.len() != ordered_paths.len() {
        return BTreeMap::new();
    }
    ordered_paths.iter().cloned().zip(sections).collect()
}

/// Splits one large file's unified diff on line boundaries into chunks `<= limit` bytes without
/// dropping a single line. Every continuation chunk repeats the file's header lines so it stays
/// self-explanatory.
pub(crate) fn split_large_file_diff(diff: &str, limit: usize) -> Vec<String> {
    let limit = limit.max(256);
    if diff.len() <= limit {
        return vec![diff.to_owned()];
    }
    let mut header = String::new();
    let mut body_lines: Vec<&str> = Vec::new();
    let mut in_body = false;
    for line in diff.split_inclusive('\n') {
        if !in_body && !line.starts_with("@@ ") && header.len() + line.len() < limit / 2 {
            header.push_str(line);
        } else {
            in_body = true;
            body_lines.push(line);
        }
    }
    if body_lines.is_empty() {
        return vec![diff.to_owned()];
    }
    let mut chunks = Vec::new();
    let mut cur = header.clone();
    let mut has_body = false;
    for line in body_lines {
        if has_body && cur.len() + line.len() > limit {
            chunks.push(std::mem::replace(&mut cur, header.clone()));
        }
        cur.push_str(line);
        has_body = true;
    }
    if has_body {
        chunks.push(cur);
    }
    chunks
}

/// Hand-written paths in `files_to_review` not yet present in `covered`.
pub(crate) fn unreviewed_from(
    files_to_review: &[String],
    covered: &BTreeSet<String>,
) -> Vec<String> {
    files_to_review
        .iter()
        .filter(|p| !covered.contains(*p))
        .cloned()
        .collect()
}

/// Batches for the initial pass of a batched verifier; when resuming after a mid-pass fault
/// (`resuming == true`), skips files already covered without spending a follow-up round.
pub(crate) fn initial_batches(
    packet: &ReviewPacket,
    files_to_review: &[String],
    covered: &BTreeSet<String>,
    resuming: bool,
    max_batch_bytes: usize,
) -> Vec<DiffBatch> {
    if !resuming {
        return packet.batches(max_batch_bytes);
    }
    let remaining = unreviewed_from(files_to_review, covered);
    if remaining.is_empty() {
        Vec::new()
    } else {
        packet.batches_for_paths(&remaining, max_batch_bytes)
    }
}

/// Records `covered` and `round` onto a `DispatchVerifier` step so a fault resumes from here.
pub(crate) fn set_verifier_followup(
    step: &mut SchedulerAction,
    covered: &BTreeSet<String>,
    round: usize,
) {
    if let SchedulerAction::DispatchVerifier { followup: slot, .. } = step {
        *slot = Some(DiffReviewFollowup {
            covered_files: covered.iter().cloned().collect(),
            followup_round: u32::try_from(round).unwrap_or(u32::MAX),
        });
    }
}

/// Computes per-batch coverage: only files delivered in full (`delivered`) count toward
/// `reviewed_files`, and files already shown in part or full (`shown`) are not flagged in
/// `ignored_unshown_claims` (a split file listed before its final part arrives was shown,
/// not fabricated).
pub(crate) fn batch_coverage(
    files_to_review: &[String],
    delivered: &BTreeSet<String>,
    shown: &BTreeSet<String>,
    generated_files: &[String],
    claimed: &[String],
) -> ReviewCoverage {
    let delivered_list: Vec<String> = delivered.iter().cloned().collect();
    let mut cov = ReviewCoverage::from_delivered_submission(
        files_to_review.to_vec(),
        &delivered_list,
        generated_files.to_vec(),
        claimed,
    );
    cov.ignored_unshown_claims
        .retain(|path| !shown.contains(path));
    cov
}

/// Persists `coverage` on the `turn_usage` step record named `turn-<id>`.
pub(crate) async fn record_turn_coverage(
    ctx: &RunCtx,
    step: &str,
    coverage: &ReviewCoverage,
) -> Result<(), EngineError> {
    if let Some(id) = step
        .strip_prefix("turn-")
        .and_then(|n| n.parse::<i64>().ok())
    {
        ctx.store.set_turn_review_coverage(id, coverage).await?;
    }
    Ok(())
}

/// Strips trailing numeric `:line` or `:line:col` suffixes from a finding path before
/// `normalize_repo_path`, leaving paths without numeric line suffixes intact.
pub(crate) fn strip_line_col_suffix(raw: &str) -> &str {
    let mut s = raw.trim();
    for _ in 0..2 {
        let Some((head, tail)) = s.rsplit_once(':') else {
            break;
        };
        if !head.is_empty() && !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit()) {
            s = head;
        } else {
            break;
        }
    }
    s
}

#[cfg(test)]
#[path = "review_input_tests.rs"]
mod tests;
