//! `formal`: TLA+/TLC model checking of `.swarm/formal/**/*.tla` specs (each with a sibling
//! `.cfg`), or the repo's own `<base_sha>:.swarm/formal/check` when it ships one.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use swarm_core::gates::ProofKind;
use swarm_core::ports::{CheckOutcome, CheckStatus, ProjectCheckSpec, ProjectCheckTrigger};
use swarm_core::rigour_contract::FormalProofSpec;
use swarm_core::types::Rigour;
use swarm_git::tree::{list_files_at_commit, read_file_at_commit};
use swarm_sandbox::platform::{
    is_executable_file, login_shell_path, resolve_executable_in_path, user_home_dir,
};

use crate::error::CheckError;
use crate::exec::{ScratchDir, command_status, describe, kept_output, run_process};
use crate::plugins::run_base_scripts;
use crate::project_check::{BoxFuture, CheckContext, ProjectCheck};

const ID: &str = "formal";
const CUSTOM_SCRIPT: &str = ".swarm/formal/check";
const SPEC_DIR: &str = ".swarm/formal";

/// Host TLC tooling: a `tlc` wrapper, or `java` plus `tla2tools.jar`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FormalToolchain {
    pub tlc: Option<PathBuf>,
    pub java: Option<PathBuf>,
    pub tla2tools_jar: Option<PathBuf>,
}

impl FormalToolchain {
    /// `tlc` and `java` from the login-shell `PATH`; the jar from `$TLA2TOOLS_JAR`,
    /// `~/.swarm-runner/tools/tla2tools.jar`, or the Homebrew/`/usr/local` share dirs.
    pub fn detect() -> Self {
        let mut env = BTreeMap::new();
        if let Ok(jar) = std::env::var("TLA2TOOLS_JAR") {
            env.insert("TLA2TOOLS_JAR".to_owned(), jar);
        }
        Self::detect_in_env(&env)
    }

    /// Like [`Self::detect`], resolving `tlc`, `java`, and `TLA2TOOLS_JAR` from the declared
    /// check environment (`env["PATH"]`, `env["TLA2TOOLS_JAR"]`).
    pub fn detect_in_env(env: &BTreeMap<String, String>) -> Self {
        let search_path = env.get("PATH").cloned().unwrap_or_else(login_shell_path);
        let mut jars: Vec<PathBuf> = env
            .get("TLA2TOOLS_JAR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .into_iter()
            .collect();
        jars.extend(user_home_dir().map(|h| h.join(".swarm-runner/tools/tla2tools.jar")));
        jars.push(PathBuf::from("/opt/homebrew/share/tla2tools/tla2tools.jar"));
        jars.push(PathBuf::from("/usr/local/share/tla2tools/tla2tools.jar"));
        Self {
            tlc: resolve_executable_in_path("tlc", &search_path),
            java: resolve_executable_in_path("java", &search_path),
            tla2tools_jar: jars.into_iter().find(|j| j.is_file()),
        }
    }

    /// `(program, leading args)` to invoke TLC, or `None` when neither form is available.
    fn invocation(&self) -> Option<(PathBuf, Vec<String>)> {
        if let Some(tlc) = self.tlc.as_ref().filter(|p| is_executable_file(p)) {
            return Some((tlc.clone(), Vec::new()));
        }
        let java = self.java.as_ref().filter(|p| is_executable_file(p))?;
        let jar = self.tla2tools_jar.as_ref().filter(|p| p.is_file())?;
        let args = vec![
            "-XX:+UseParallelGC".to_owned(),
            "-cp".to_owned(),
            jar.to_string_lossy().into_owned(),
            "tlc2.TLC".to_owned(),
        ];
        Some((java.clone(), args))
    }
}

/// Mandatory at `Rigour::Formal`. Cached per commit: specs live outside `code_tree_oid`.
#[derive(Debug, Clone, Default)]
pub struct FormalCheck {
    toolchain: Option<FormalToolchain>,
}

impl FormalCheck {
    /// Uses `toolchain` instead of detecting one on each run.
    pub fn with_toolchain(toolchain: FormalToolchain) -> Self {
        Self {
            toolchain: Some(toolchain),
        }
    }

    fn invocation(&self, env: &BTreeMap<String, String>) -> Option<(PathBuf, Vec<String>)> {
        match &self.toolchain {
            Some(tools) => tools.invocation(),
            None => FormalToolchain::detect_in_env(env).invocation(),
        }
    }

    /// Check immutable base inputs and host tooling without executing the proof.
    pub async fn verify_formal_readiness(&self, ctx: &CheckContext) -> Result<(), CheckError> {
        let files = list_files_at_commit(&ctx.repo_path, ctx.base_sha.as_str(), SPEC_DIR).await?;
        let has_script = files.iter().any(|file| file == CUSTOM_SCRIPT);
        if let Some(proof) = &ctx.formal_proof {
            proof.validate()?;
        }
        let ready = match &ctx.formal_proof {
            Some(FormalProofSpec::BaseScript { .. }) => {
                return if has_script {
                    Ok(())
                } else {
                    Err(CheckError::InvalidInput(format!(
                        "{ID}: missing {CUSTOM_SCRIPT} on base"
                    )))
                };
            }
            Some(FormalProofSpec::TlaPair { tla_path, cfg_path }) => {
                files.contains(tla_path) && files.contains(cfg_path)
            }
            None if has_script => return Ok(()),
            None => files.iter().any(|file| {
                file.strip_suffix(".tla")
                    .is_some_and(|stem| files.binary_search(&format!("{stem}.cfg")).is_ok())
            }),
        };
        if !ready {
            return Err(CheckError::InvalidInput(format!(
                "{ID}: missing model or config on base"
            )));
        }
        if self.invocation(&ctx.env_for(&BTreeMap::new())).is_none() {
            return Err(CheckError::InvalidInput(format!("{ID}: TLC not found")));
        }
        Ok(())
    }

    async fn run_tlc(&self, ctx: &CheckContext) -> Result<CheckOutcome, CheckError> {
        let kind = ProofKind::ProjectCheck(ID.to_owned());
        let specs = find_specs(ctx)?;
        if specs.is_empty() {
            return Ok(ctx.outcome(
                kind,
                CheckStatus::Failed,
                match &ctx.formal_proof {
                    Some(FormalProofSpec::TlaPair { tla_path, cfg_path }) => {
                        format!("{ID}: missing approved pair {tla_path} ({cfg_path})")
                    }
                    _ => format!(
                        "{ID}: no {SPEC_DIR}/**/*.tla spec with a matching .cfg to model-check"
                    ),
                },
                None,
                0,
            ));
        }
        let env = ctx.env_for(&BTreeMap::new());
        let Some((program, lead)) = self.invocation(&env) else {
            return Ok(ctx.outcome_with_env(
                kind,
                CheckStatus::MissingTool,
                format!("{ID}: TLC not found; install `tlc`, or java plus tla2tools.jar"),
                None,
                0,
                swarm_sandbox::env_var_names(&env),
            ));
        };
        let meta = ScratchDir::writable("tlc")?;
        let sandbox = meta.grant(&ctx.sandbox);
        let (mut status, mut lines, mut logs, mut ms) = (CheckStatus::Passed, vec![], vec![], 0u64);
        for (tla, cfg) in &specs {
            let mut args = lead.clone();
            args.extend([
                "-workers".to_owned(),
                "auto".to_owned(),
                "-metadir".to_owned(),
            ]);
            args.push(meta.path().to_string_lossy().into_owned());
            args.extend(["-config".to_owned(), cfg.to_string_lossy().into_owned()]);
            args.push(tla.to_string_lossy().into_owned());
            let cwd = tla.parent().unwrap_or(&ctx.worktree_path);
            let program = program.to_string_lossy();
            let res = run_process(&program, &args, cwd, &env, &sandbox, ctx.timeout).await;
            let one = command_status(&res.exit);
            let name =
                if let Some(FormalProofSpec::TlaPair { tla_path, cfg_path }) = &ctx.formal_proof {
                    format!("{tla_path} ({cfg_path})")
                } else {
                    tla.strip_prefix(&ctx.worktree_path)
                        .unwrap_or(tla)
                        .display()
                        .to_string()
                };
            if one == CheckStatus::Passed && ctx.formal_proof.is_some() {
                lines.push(format!("{name}: passed"));
            } else {
                lines.push(format!("{name}: {}", describe(one, &res.exit)));
            }
            if one != CheckStatus::Passed {
                logs.push((one, format!("== {name} ==\n{}", res.output.trim())));
            }
            ms = ms.saturating_add(res.duration_ms);
            status = status.worst(one);
        }
        let summary = format!("{ID}: {}", lines.join("; "));
        Ok(ctx.outcome_with_env(
            kind,
            status,
            summary,
            kept_output(&logs),
            ms,
            swarm_sandbox::env_var_names(&env),
        ))
    }
}

// Reject symlinks anywhere below the untrusted checkout root.
fn regular_file(root: &Path, relative: &str) -> bool {
    let mut path = root.to_owned();
    for component in Path::new(relative).components() {
        path.push(component);
        if path.is_symlink() {
            return false;
        }
    }
    path.is_file()
}

/// Explicit configs may have a different stem. Only legacy discovery infers siblings.
fn find_specs(ctx: &CheckContext) -> Result<Vec<(PathBuf, PathBuf)>, CheckError> {
    let mut out = Vec::new();
    let root = &ctx.worktree_path;
    if let Some(FormalProofSpec::TlaPair { tla_path, cfg_path }) = &ctx.formal_proof {
        if regular_file(root, tla_path) && regular_file(root, cfg_path) {
            out.push((root.join(tla_path), root.join(cfg_path)));
        }
        return Ok(out);
    }
    let mut stack = vec![root.join(SPEC_DIR)];
    while let Some(next) = stack.pop() {
        let entries = match std::fs::read_dir(&next) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err.into()),
        };
        for entry in entries {
            let entry = entry?;
            let (path, kind) = (entry.path(), entry.file_type()?);
            if kind.is_dir() {
                stack.push(path);
            } else if kind.is_file() && path.extension().is_some_and(|e| e == "tla") {
                let cfg = path.with_extension("cfg");
                if cfg.is_file() {
                    out.push((path, cfg));
                }
            }
        }
    }
    out.sort();
    Ok(out)
}

impl ProjectCheck for FormalCheck {
    fn id(&self) -> &str {
        ID
    }

    fn spec(&self) -> ProjectCheckSpec {
        ProjectCheckSpec {
            id: ID.to_owned(),
            description: "Model-check .swarm/formal TLA+ specs with TLC".to_owned(),
            trigger: ProjectCheckTrigger::RigourAtLeast(Rigour::Formal),
        }
    }

    fn preflight<'a>(&'a self, ctx: &'a CheckContext) -> BoxFuture<'a, Result<(), CheckError>> {
        Box::pin(self.verify_formal_readiness(ctx))
    }

    fn run<'a>(&'a self, ctx: &'a CheckContext) -> BoxFuture<'a, Result<CheckOutcome, CheckError>> {
        Box::pin(async move {
            let use_script = if let Some(proof) = &ctx.formal_proof {
                proof.validate()?;
                matches!(proof, FormalProofSpec::BaseScript { .. })
            } else {
                read_file_at_commit(&ctx.repo_path, ctx.base_sha.as_str(), CUSTOM_SCRIPT)
                    .await?
                    .is_some()
            };
            if use_script {
                let mut outcome = run_base_scripts(ctx, ID, &[CUSTOM_SCRIPT.to_owned()]).await?;
                if outcome.status == CheckStatus::Passed {
                    outcome.summary = format!("{ID}: {CUSTOM_SCRIPT}: passed");
                }
                return Ok(outcome);
            }
            self.run_tlc(ctx).await
        })
    }

    fn cache_by_code_tree(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tlc_logs_place_env_failure_before_code_failure() -> Result<(), Box<dyn std::error::Error>> {
        let out = kept_output(&[
            (
                CheckStatus::Failed,
                "== a.tla ==\ninvariant violated".to_owned(),
            ),
            (
                CheckStatus::EnvironmentFailure,
                "== b.tla ==\ntimed out".to_owned(),
            ),
        ])
        .ok_or("expected kept output")?;
        assert!(out.starts_with("== b.tla =="));
        assert!(out.ends_with("invariant violated"));
        Ok(())
    }
}
