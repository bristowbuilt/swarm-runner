//! Shared review-input assembly for every reviewer (`BlindJudge`, `DiffReview`, `TraceAudit`,
//! `SpecReview`): classifies generated/vendored files, builds a manifest with hand-written code
//! first, partitions unclipped per-file diffs into bounded batches so no hand-written byte is
//! ever silently dropped, and runs coverage-tracked reviewer turns.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;
use std::time::Duration;

use serde::de::DeserializeOwned;
use swarm_core::council::ReviewCoverage;
use swarm_core::paths::normalize_repo_path;
use swarm_git::tree::{changed_file_stats, linguist_generated_paths, unified_diff_for_paths};

use crate::context::RunCtx;
use crate::error::EngineError;
use crate::prompts::parse_reply;
use crate::review_generated::classify_generated;
use crate::supervisor::TurnSpec;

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
    /// at `to`, built-in generated/vendored rules, and `extra_patterns` from config.
    pub(crate) async fn build(
        repo: &Path,
        from: &str,
        to: &str,
        extra_patterns: &[String],
    ) -> Result<Self, EngineError> {
        let stats = changed_file_stats(repo, from, to).await?;
        let all_paths: Vec<String> = stats.iter().map(|s| s.path.clone()).collect();
        let linguist = linguist_generated_paths(repo, to, &all_paths).await?;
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
        let hand_written = hw_stats
            .into_iter()
            .map(|stat| {
                let diff = per_file.remove(&stat.path).unwrap_or_default();
                ReviewFile {
                    path: stat.path,
                    added_lines: stat.added_lines,
                    deleted_lines: stat.deleted_lines,
                    is_binary: stat.is_binary,
                    diff,
                }
            })
            .collect();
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
    pub(crate) fn prioritize_paths(&mut self, priority: &[String]) {
        let wanted: BTreeSet<String> = priority
            .iter()
            .filter_map(|p| normalize_repo_path(p))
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

/// Runs `spec` and parses its reply as `T` (with one corrective retry on parse error), returning
/// both the parsed value and the turn's step id (`turn-<n>`) so callers can attach coverage.
pub(crate) async fn run_parsed_with_step<T: DeserializeOwned>(
    ctx: &RunCtx,
    spec: &TurnSpec,
) -> Result<Option<(T, String)>, EngineError> {
    let Some(reply) = ctx.run_turn(spec).await? else {
        return Ok(None);
    };
    let err = match parse_reply(reply.submission.as_ref(), &reply.text) {
        Ok(parsed) => return Ok(Some((parsed, reply.step))),
        Err(err) => err,
    };
    let mut retry = spec.clone();
    let _ = write!(
        retry.brief,
        "\n\n## Your previous reply was rejected\n{err}\nAnswer again, exactly as the reply \
         contract below says.\n"
    );
    let Some(reply) = ctx.run_turn(&retry).await? else {
        return Ok(None);
    };
    match parse_reply(reply.submission.as_ref(), &reply.text) {
        Ok(parsed) => Ok(Some((parsed, reply.step))),
        Err(err) => {
            let record = ctx.store.get_member(&spec.member).await?;
            let model = record.map_or_else(String::new, |r| {
                format!("{}/{}", r.record.provider, r.record.model)
            });
            let reason = format!("the reply did not follow the reply contract: {err}");
            ctx.report_failed_reply(spec, model, reply.step, &reason, &reply.text);
            Ok(None)
        }
    }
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

/// Execution duration (after acquiring a concurrency slot) recorded on step `turn-<id>`.
pub(crate) async fn recorded_turn_duration(ctx: &RunCtx, step: &str) -> Duration {
    let Some(id) = step
        .strip_prefix("turn-")
        .and_then(|n| n.parse::<i64>().ok())
    else {
        return Duration::ZERO;
    };
    ctx.store
        .get_turn_usage(id)
        .await
        .ok()
        .flatten()
        .map_or(Duration::ZERO, |row| {
            Duration::from_millis(row.usage.duration_ms)
        })
}
