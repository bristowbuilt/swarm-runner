//! Language jigs: built-in `packs/jigs/*` scripts embedded at compile time plus repo jigs read
//! from the immutable base commit (`<base_sha>:.swarm/jigs/<id>/check`). Selected scripts are
//! materialized into a private scratch dir before running, so a worktree can never inject one.

use std::collections::BTreeMap;
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::path::Path;

use swarm_core::gates::ProofKind;
use swarm_core::ids::CommitSha;
use swarm_core::ports::{CheckOutcome, CheckStatus};
use swarm_git::tree::{list_files_at_commit, read_file_at_commit};

use crate::error::CheckError;
use crate::exec::{Script, run_scripts};
use crate::project_check::CheckContext;

macro_rules! builtin {
    ($id:literal, $structured:literal) => {
        (
            $id,
            include_str!(concat!("../../../packs/jigs/", $id, "/check")),
            include_str!(concat!("../../../packs/jigs/", $id, "/prompt-hints.md")),
            $structured,
        )
    };
}

/// `(id, check script, prompt hints, emits_structured_report)` for every built-in jig, in
/// detection order. Only jigs that emit an authenticated out-of-band report on failure are marked
/// structured; jigs without one (`openapi`, `sql-migrations`) stay untrusted.
const BUILTIN_JIGS: [(&str, &str, &str, bool); 7] = [
    builtin!("rust", true),
    builtin!("typescript", true),
    builtin!("go", true),
    builtin!("python", true),
    builtin!("swift", true),
    builtin!("openapi", false),
    builtin!("sql-migrations", false),
];

/// Built-in jigs whose linter reads source alone. Not `typescript`: eslint's type-aware and import
/// rules fail on code that is still to be written, which a spec author could not fix.
const LINT_JIGS: [&str; 4] = ["rust", "go", "python", "swift"];

/// The embedded Playwright visual-QA runner (`packs/jigs/visual_qa_interactive.cjs`).
pub const VISUAL_QA_SCRIPT: &str = include_str!("../../../packs/jigs/visual_qa_interactive.cjs");

/// Where a jig's script came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum JigSource {
    /// Embedded from `packs/jigs/<id>/` at compile time.
    BuiltIn,
    /// `.swarm/jigs/<id>/check` on the run's immutable base commit.
    RepoBaseCommit,
}

/// One resolved jig.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct JigSpec {
    pub id: String,
    pub check_script: String,
    pub prompt_hints: Option<String>,
    pub source: JigSource,
}

impl JigSpec {
    /// Whether this jig is an embedded built-in that emits an authenticated structured failure
    /// report over the out-of-band report channel.
    pub fn emits_structured_report(&self) -> bool {
        self.source == JigSource::BuiltIn
            && BUILTIN_JIGS
                .iter()
                .any(|(id, _, _, structured)| *id == self.id && *structured)
    }
}

/// Which jig mode to run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum JigMode {
    /// `--mode fast [--base <sha>]`: format + compile/typecheck.
    Fast,
    /// `--mode full`: lint + the whole test suite.
    Full,
    /// `--mode lint [--base <sha>]`: the style step of `Fast` alone, which holds on tests whose
    /// code does not exist yet. Only the built-in [`LINT_JIGS`] have it.
    Lint,
}

impl JigMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fast => "fast",
            Self::Full => "full",
            Self::Lint => "lint",
        }
    }

    pub const fn proof_kind(self) -> ProofKind {
        match self {
            Self::Fast => ProofKind::FastCheck,
            Self::Full => ProofKind::FullCheck,
            Self::Lint => ProofKind::RedTest,
        }
    }
}

/// The jigs selected for one run, frozen at its base commit.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JigRegistry {
    jigs: Vec<JigSpec>,
}

impl JigRegistry {
    /// Ids of every built-in jig.
    pub fn builtin_ids() -> Vec<&'static str> {
        BUILTIN_JIGS.iter().map(|(id, _, _, _)| *id).collect()
    }

    /// The embedded built-in jig `id`, if any.
    pub fn builtin(id: &str) -> Option<JigSpec> {
        BUILTIN_JIGS
            .iter()
            .find(|(bid, _, _, _)| *bid == id)
            .map(|(id, check, hints, _)| JigSpec {
                id: (*id).to_owned(),
                check_script: (*check).to_owned(),
                prompt_hints: Some((*hints).to_owned()),
                source: JigSource::BuiltIn,
            })
    }

    /// Resolves `configured_jigs` (or, when empty, the jigs detected from project markers on
    /// `base_sha`). A repo jig `<base_sha>:.swarm/jigs/<id>/check` overrides the built-in of the
    /// same id; an id with neither is an error.
    pub async fn load_at_base(
        repo_path: &Path,
        base_sha: &CommitSha,
        configured_jigs: &[String],
    ) -> Result<Self, CheckError> {
        let files = list_files_at_commit(repo_path, base_sha.as_str(), "").await?;
        let ids = if configured_jigs.is_empty() {
            detect_jigs(&files)
        } else {
            configured_jigs.to_vec()
        };
        let mut jigs: Vec<JigSpec> = Vec::new();
        for id in ids {
            validate_jig_id(&id)?;
            if jigs.iter().any(|j| j.id == id) {
                continue;
            }
            let check_path = format!(".swarm/jigs/{id}/check");
            let jig = if files.binary_search(&check_path).is_ok() {
                let base = base_sha.as_str();
                let script = read_file_at_commit(repo_path, base, &check_path)
                    .await?
                    .ok_or_else(|| {
                        CheckError::InvalidInput(format!("{check_path} vanished from base commit"))
                    })?;
                let hints_path = format!(".swarm/jigs/{id}/prompt-hints.md");
                let hints = read_file_at_commit(repo_path, base, &hints_path).await?;
                JigSpec {
                    check_script: String::from_utf8(script).map_err(|e| {
                        CheckError::InvalidInput(format!("{check_path} is not UTF-8: {e}"))
                    })?,
                    prompt_hints: hints.map(|h| String::from_utf8_lossy(&h).into_owned()),
                    source: JigSource::RepoBaseCommit,
                    id,
                }
            } else if let Some(builtin) = Self::builtin(&id) {
                builtin
            } else {
                return Err(CheckError::InvalidInput(format!(
                    "unknown jig '{id}': no built-in and no {check_path} on base commit {base_sha}"
                )));
            };
            jigs.push(jig);
        }
        Ok(Self { jigs })
    }

    pub fn jigs(&self) -> &[JigSpec] {
        &self.jigs
    }

    /// Stable in-process digest of the selected ids, sources and script bytes (cache key part).
    pub fn signature(&self) -> String {
        let mut hasher = DefaultHasher::new();
        self.jigs.hash(&mut hasher);
        let ids: Vec<&str> = self.jigs.iter().map(|j| j.id.as_str()).collect();
        format!("{}#{:016x}", ids.join(","), hasher.finish())
    }

    /// Runs every selected jig as `check --mode <mode> [--base <sha>] <worktree>` (`--base` only
    /// in `Fast` and `Lint`, defaulting to `ctx.base_sha`), mapping exit `0`/`1`/`2` to
    /// `Passed`/`Failed`/`MissingTool` and a spawn failure or timeout to `EnvironmentFailure`.
    /// Runs every jig and reports every failure; the outcome carries the worst status. No
    /// selected jig (in `Lint`: none that has the mode) yields `MissingTool` (nothing would be
    /// proven).
    pub async fn run(
        &self,
        mode: JigMode,
        ctx: &CheckContext,
        base: Option<&CommitSha>,
        env: &BTreeMap<String, String>,
    ) -> Result<CheckOutcome, CheckError> {
        let jigs: Vec<&JigSpec> = self
            .jigs
            .iter()
            .filter(|j| {
                mode != JigMode::Lint
                    || (j.source == JigSource::BuiltIn && LINT_JIGS.contains(&j.id.as_str()))
            })
            .collect();
        if jigs.is_empty() {
            return Ok(ctx.outcome(
                mode.proof_kind(),
                CheckStatus::MissingTool,
                "no jig configured or detected; set [project].jigs in .swarm.toml".to_owned(),
                None,
                0,
            ));
        }
        let mut args = vec!["--mode".to_owned(), mode.as_str().to_owned()];
        if mode != JigMode::Full {
            let base = base.unwrap_or(&ctx.base_sha);
            args.extend(["--base".to_owned(), base.as_str().to_owned()]);
        }
        args.push(
            swarm_sandbox::win::strip_verbatim_prefix(ctx.worktree_path.clone())
                .to_string_lossy()
                .into_owned(),
        );
        let mut extra = env.clone();
        extra.insert("SWARM_CHECK_MODE".to_owned(), mode.as_str().to_owned());
        let env = ctx.env_for(&extra);
        let scripts: Vec<Script<'_>> = jigs
            .iter()
            .map(|j| Script {
                label: &j.id,
                body: j.check_script.as_bytes(),
                trusted_report: j.emits_structured_report(),
            })
            .collect();
        let mut outcome = run_scripts(ctx, mode.proof_kind(), &scripts, &args, &env).await?;
        outcome.summary = format!("{} check: {}", mode.as_str(), outcome.summary);
        Ok(outcome)
    }
}

/// Built-in jig ids whose project markers appear at the root of `files` (a repo file listing).
pub fn detect_jigs(files: &[String]) -> Vec<String> {
    let root = |names: &[&str]| files.iter().any(|f| names.contains(&f.as_str()));
    let mut out = Vec::new();
    let mut add = |hit: bool, id: &str| {
        if hit {
            out.push(id.to_owned());
        }
    };
    let rust = root(&["Cargo.toml"]);
    let typescript = root(&["package.json", "tsconfig.json"]);
    let go = root(&["go.mod"]);
    add(rust, "rust");
    add(typescript, "typescript");
    add(go, "go");
    // Bare `.py` files mean Python only when no other manifest matched (a Rust, TypeScript, or Go
    // repo's helper scripts are not a Python project).
    let py_source = !rust
        && !typescript
        && !go
        && files.iter().any(|f| {
            Path::new(f)
                .extension()
                .is_some_and(|x| x.eq_ignore_ascii_case("py"))
        });
    add(
        root(&["pyproject.toml", "requirements.txt", "setup.py"]) || py_source,
        "python",
    );
    add(root(&["Package.swift", "ios/Package.swift"]), "swift");
    add(
        root(&[
            "openapi.yaml",
            "openapi.yml",
            "openapi.json",
            "swagger.yaml",
            "swagger.yml",
            "swagger.json",
        ]),
        "openapi",
    );
    let sql = files.iter().any(|f| {
        f.strip_prefix("migrations/").is_some_and(|rest| {
            std::path::Path::new(rest)
                .extension()
                .is_some_and(|x| x.eq_ignore_ascii_case("sql"))
        })
    });
    add(sql, "sql-migrations");
    out
}

fn validate_jig_id(id: &str) -> Result<(), CheckError> {
    let ok = !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_'));
    if ok {
        Ok(())
    } else {
        Err(CheckError::InvalidInput(format!(
            "invalid jig id {id:?}: use 1..=64 of [a-z0-9_-]"
        )))
    }
}
