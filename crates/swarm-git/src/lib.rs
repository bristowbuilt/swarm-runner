//! Git plumbing for `swarm-runner` v2: isolated per-run `run-root` worktrees, the per-run merge
//! train with speculative merges, `.git`-free blind exports, artifact-excluding tree OIDs, spec
//! blob hashes, landing onto the owner's branch, copy-on-write cache warming and workspace GC.
//!
//! Every `git` runs non-interactively (`stdin` null, `GIT_TERMINAL_PROMPT=0`, auto-gc off) and,
//! except when landing onto the owner's checkout, with hooks disabled.

#![forbid(unsafe_code)]

pub mod apply;
pub mod blind;
pub mod cache;
mod cmd;
mod dep_seed;
pub mod error;
pub mod gc;
pub mod layout;
pub mod merge;
mod rejected;
pub mod tree;
mod trusted;
pub mod workspace_cleanup;
pub mod workspaces;

pub use apply::{ApplyOutcome, apply_pinned_run, apply_run_branch};
pub use blind::BlindExport;
pub use error::GitError;
pub use gc::{GcReport, WorkspaceEntry, prune_workspaces, scan_workspaces};
pub use layout::{PR_BABYSIT_DIR, WorkspaceRoot, repo_id_from_path, run_branch_name};
pub use merge::{MergePrep, SpeculativeMerge};
pub use rejected::keep_rejected;
pub use workspace_cleanup::swift_scratch_dir_for_check_worktree;
pub use workspaces::{CheckWorktree, RunWorkspaces};
