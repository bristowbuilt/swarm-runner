//! Checks for `swarm-runner` v2: config, rules and jigs loaded only from a run's immutable base
//! commit; language jigs and pluggable project checks (`formal`, `benchmark`, `verify`,
//! `visual`) run behind a host-wide build-job limiter and a tree-OID keyed, singleflight cache;
//! and PDD spec evidence (red-test + anti-hollow, locked-hash verified spec test runs).
//!
//! Every subprocess runs with stdin null in its own process tree, is killed at its time limit,
//! and runs under the context's required `SandboxPolicy` (`SandboxPolicy::off` when unsandboxed).

#![forbid(unsafe_code)]

pub mod cache;
pub mod config_loader;
pub mod definition;
pub mod error;
mod exec;
pub mod jigs;
pub mod plugins;
pub mod project_check;
mod repo_checks;
pub mod runner;
pub mod spec_runner;
pub mod test_counts;

pub use cache::{BuildJobLimiter, CheckCache, CheckCacheKey, default_max_build_jobs};
pub use config_loader::{
    LEGACY_REPO_CONFIG_PATH, REPO_CONFIG_PATH, load_effective_config_at_base,
    load_global_config_layer, load_repo_config_at_base, load_rules_at_base,
};
pub use definition::{
    CheckContextSpec, CheckSandboxSpec, PreparedRepoCheck, RepoCheckSpec, build_check_context,
    build_check_env, build_check_sandbox, prepare_repo_check,
};
pub use error::CheckError;
pub use jigs::{JigMode, JigRegistry, JigSource, JigSpec, VISUAL_QA_SCRIPT};
pub use plugins::{BenchmarkCheck, FormalCheck, FormalToolchain, VerifyPackCheck, VisualQaCheck};
pub use project_check::{
    BoxFuture, CheckContext, ProjectCheck, ProjectCheckRegistry, trigger_matches,
};
pub use runner::{CheckRunner, DEFAULT_CHECK_TIMEOUT};
pub use spec_runner::{integrity_failure, verify_spec_integrity};
pub use test_counts::{TestCounts, parse_test_counts};
