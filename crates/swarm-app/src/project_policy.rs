//! An opt-in local project binding. Loaded on every call, never from the agent's arguments.
//! Only the profile's Hub adapter receives the credential. Its owner may revoke it or hold
//! the project without restarting the Hub. No change to unregistered projects.
use crate::{AppError, AppService, auth};
use axum::http::{
    HeaderMap,
    header::{AUTHORIZATION, COOKIE},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use swarm_core::controls::Actor;
use swarm_core::ids::{MemberName, RepoId, RunId};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Project {
    pub(crate) repo_id: RepoId,
    pub(crate) principal: MemberName,
    token: String,
    pub(crate) held: bool,
}

fn denied() -> AppError {
    AppError::Unauthorized("project access denied".into())
}

fn root(home: &Path) -> PathBuf {
    home.join("project-agents")
}

fn binding(home: &Path, repo: &RepoId) -> PathBuf {
    root(home).join(format!("{repo}.json"))
}

pub(crate) fn enrolled(home: &Path, repo: &RepoId) -> bool {
    !matches!(binding(home, repo).symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
}

fn private_file(home: &Path, path: &Path) -> Result<File, AppError> {
    let meta = path.symlink_metadata().map_err(|_error| denied())?;
    if !meta.is_file() || meta.len() > 1_048_576 {
        return Err(denied());
    }
    let f = File::open(path).map_err(|_error| denied())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let opened = f.metadata().map_err(|_error| denied())?;
        if opened.ino() != meta.ino()
            || opened.dev() != meta.dev()
            || opened.mode() & 0o077 != 0
            || opened.uid() != home.metadata()?.uid()
        {
            return Err(denied());
        }
    }
    #[cfg(not(unix))]
    let _ = home;
    Ok(f)
}

fn load(home: &Path, repo: &RepoId) -> Result<Project, AppError> {
    if !root(home).symlink_metadata().is_ok_and(|m| m.is_dir()) {
        return Err(denied());
    }
    let p: Project = serde_json::from_reader(private_file(home, &binding(home, repo))?)
        .map_err(|_error| denied())?;
    if p.repo_id != *repo || !auth::valid_token(&p.token) || p.token.contains('.') {
        return Err(denied());
    }
    Ok(p)
}

pub(crate) fn held(home: &Path, repo: &RepoId) -> bool {
    enrolled(home, repo) && !load(home, repo).is_ok_and(|p| !p.held)
}

impl AppService {
    pub(crate) fn check_repo_actor(&self, repo: &RepoId, actor: Actor) -> Result<(), AppError> {
        let home = &self.engine().options().hub_home;
        if actor.is_owner() {
            return Ok(());
        }
        if actor == Actor::ProjectAgent {
            if load(home, repo)?.held {
                return Err(AppError::Conflict("project on hold".into()));
            }
        } else if enrolled(home, repo) {
            return Err(AppError::Conflict(
                "use the assigned project agent for this repository".into(),
            ));
        }
        Ok(())
    }

    pub(crate) async fn check_run_actor(&self, run: &RunId, actor: Actor) -> Result<(), AppError> {
        if !actor.is_owner() {
            self.check_repo_actor(&self.engine().get_run(run).await?.repo_id, actor)?;
        }
        Ok(())
    }

    pub(crate) fn project(&self, headers: &HeaderMap) -> Result<Project, AppError> {
        if headers.contains_key(COOKIE)
            || headers.keys().any(|k| k.as_str().starts_with("x-swarm-"))
            || headers.get_all(AUTHORIZATION).iter().count() != 1
        {
            return Err(denied());
        }
        let (id, credential) = headers[AUTHORIZATION]
            .to_str()
            .ok()
            .and_then(|v| v.strip_prefix("SwarmProject "))
            .and_then(|v| v.split_once('.'))
            .ok_or_else(denied)?;
        let repo = RepoId::parse(id).map_err(|_error| denied())?;
        let p = load(&self.engine().options().hub_home, &repo)?;
        if !auth::ct_eq(credential.as_bytes(), p.token.as_bytes())
            || auth::ct_eq(credential.as_bytes(), self.hub_token().as_bytes())
        {
            return Err(denied());
        }
        Ok(p)
    }
}

fn create_private(path: &Path) -> Result<File, AppError> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    Ok(options.open(path)?)
}

impl Project {
    /// Classify the *change*, not the layer. Routine maintenance and implementing
    /// a previously accepted design need no additional human turn. A new proposal
    /// gets a reference, never a worker, until its exact scope has been accepted.
    pub(crate) fn design(
        &self,
        home: &Path,
        kind: &str,
        decision: Option<&str>,
        scope: &Value,
    ) -> Result<(), AppError> {
        match kind {
            "routine" if decision.is_none() => return Ok(()),
            "new_ui" | "new_architecture" | "new_ui_and_architecture" => {}
            _ => return Err(AppError::InvalidInput("use routine for existing designs, or declare new_ui, new_architecture or new_ui_and_architecture".into())),
        }
        let proposal = json!({"repo_id": self.repo_id, "principal": self.principal, "work_kind":kind, "scope":scope});
        let dir = root(home);
        if let Some(id) = decision {
            if id.len() != 16 || !id.bytes().all(|c| c.is_ascii_hexdigit()) {
                return Err(AppError::InvalidInput("invalid design reference".into()));
            }
            let approved = dir.join(format!("approved-{id}.json"));
            let accepted = private_file(home, &approved)
                .ok()
                .and_then(|f| serde_json::from_reader::<_, Value>(f).ok());
            if accepted.is_some_and(|v| {
                v["proposal"] == proposal
                    && v["message_id"]
                        .as_str()
                        .is_some_and(|s| !s.trim().is_empty())
            }) {
                return Ok(());
            }
            return Err(AppError::Conflict(format!(
                "design {id} has no matching sign-off for this project and scope"
            )));
        }
        let nonce = auth::generate_token()?;
        let id = &nonce[..16];
        let mut file = create_private(&dir.join(format!("proposal-{id}.json")))?;
        writeln!(file, "{proposal}")?;
        file.sync_all()?;
        Err(AppError::Conflict(format!(
            "new design needs sign-off before implementation. Share this exact proposal and /approve {id} with the owner, then retry unchanged with decision_id={id}"
        )))
    }
}
