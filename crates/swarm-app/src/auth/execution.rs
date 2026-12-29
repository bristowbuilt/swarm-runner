//! Owner-provisioned `<hub_home>/secrets.json` (0600, already sandbox read-denied).
//! Replace atomically to revoke. Never use repo config, request fields or the
//! adapter environment as a source of trusted identities or policy.
use super::{AUTHORIZATION, AppError, AppService, COOKIE, HeaderMap, HeaderValue, ct_eq};
use serde::Deserialize;
use std::path::Path;
use swarm_core::ids::RepoId;
use swarm_engine::execution::{
    AdmitRunRequest, AuthenticatedScope, C, ExecutionEventsRequest, ExecutionSnapshotRequest,
    Identifier, Policy, RecoverRunRequest, RelayDecisionRequest, Tool,
};

#[cfg(test)]
mod tests;

const DISPATCH: &[&str] = &[
    AdmitRunRequest::NAME,
    ExecutionSnapshotRequest::NAME,
    ExecutionEventsRequest::NAME,
    RecoverRunRequest::NAME,
];
const RELAY: &[&str] = &[RelayDecisionRequest::NAME];

fn denied() -> AppError {
    AppError::Unauthorized("execution access denied".into())
}

pub(crate) fn valid_token(value: &str) -> bool {
    (32..=256).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

impl crate::HubMcpTarget {
    /// Select once at stdio startup. Only absence of both variables allows
    /// legacy tools. Send these headers alone, without bearer reload or actor.
    pub fn execution_session() -> Result<Option<HeaderMap>, AppError> {
        let dispatch = std::env::var_os("SWARM_EXECUTION_TOKEN");
        let private = std::env::var_os("SWARM_PRIVATE_TOKEN");
        if let Some(project) = std::env::var_os("SWARM_PROJECT_TOKEN") {
            if dispatch.is_some() || private.is_some() {
                return Err(denied());
            }
            return headers("SwarmProject", &project);
        }
        select(dispatch, private)
    }
}

fn select(
    dispatch: Option<std::ffi::OsString>,
    private: Option<std::ffi::OsString>,
) -> Result<Option<HeaderMap>, AppError> {
    let (scheme, token) = match (dispatch, private) {
        (None, None) => return Ok(None),
        (Some(t), None) => ("SwarmDispatcher", t),
        (None, Some(t)) => ("SwarmPrivate", t),
        _ => return Err(denied()),
    };
    headers(scheme, &token)
}

fn headers(scheme: &str, token: &std::ffi::OsStr) -> Result<Option<HeaderMap>, AppError> {
    let token = token
        .to_str()
        .filter(|t| valid_token(t))
        .ok_or_else(denied)?;
    let mut header =
        HeaderValue::from_str(&format!("{scheme} {token}")).map_err(|_err| denied())?;
    header.set_sensitive(true);
    let mut headers = HeaderMap::new();
    headers.insert(AUTHORIZATION, header);
    Ok(Some(headers))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    enabled: bool,
    workspace_id: Identifier,
    repo_id: RepoId,
    policy: Policy,
    dispatcher: Identity,
    responders: [Identity; 2],
    proofs: Vec<Proof>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Identity {
    principal: Identifier,
    token: String,
}

/// Supplied only by the trusted private-message verifier. Bind the
/// `decision_ref` to the entire approved envelope, including the vote.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Proof {
    channel: String,
    sender: Identifier,
    recipient: Identifier,
    request: RelayDecisionRequest,
}

struct Verified {
    settings: Settings,
    responder: Option<usize>,
}

fn same(a: &str, b: &str) -> bool {
    ct_eq(a.as_bytes(), b.as_bytes())
}

impl Settings {
    fn matches(&self, c: &C) -> bool {
        c.workspace_id == self.workspace_id
            && c.repo_id == self.repo_id
            && c.policy_version == self.policy.policy_version
    }

    fn validate(&self, owner: &str) -> bool {
        let ids = [&self.dispatcher, &self.responders[0], &self.responders[1]];
        let mut refs = std::collections::HashSet::new();
        self.enabled
            && ids.iter().enumerate().all(|(i, id)| {
                valid_token(&id.token)
                    && !same(owner, &id.token)
                    && !matches!(
                        id.principal.as_str().to_ascii_lowercase().as_str(),
                        "owner" | "group" | "agent"
                    )
                    && ids[..i].iter().all(|other| {
                        other.principal != id.principal && !same(&other.token, &id.token)
                    })
            })
            && self.proofs.iter().all(|proof| {
                proof.channel == "private"
                    && self.matches(&proof.request.context)
                    && self.policy.actions.contains(&proof.request.action)
                    && refs.insert(proof.request.decision_ref.as_str())
                    && self.responders.iter().enumerate().any(|(i, sender)| {
                        proof.sender == sender.principal
                            && proof.recipient == self.responders[1 - i].principal
                    })
            })
    }
}

impl Verified {
    fn load(home: &Path, owner: &str, headers: &HeaderMap) -> Result<Self, AppError> {
        if headers.contains_key(COOKIE)
            || headers.keys().any(|k| k.as_str().starts_with("x-swarm-"))
            || headers.get_all(AUTHORIZATION).iter().count() != 1
        {
            return Err(denied());
        }
        let (scheme, token) = headers[AUTHORIZATION]
            .to_str()
            .ok()
            .and_then(|h| h.split_once(' '))
            .ok_or_else(denied)?;
        if !valid_token(token) || !matches!(scheme, "SwarmDispatcher" | "SwarmPrivate") {
            return Err(denied());
        }
        let path = home.join("secrets.json");
        let meta = path.symlink_metadata().map_err(|_err| denied())?;
        if !meta.is_file() {
            return Err(denied());
        }
        let file = std::fs::File::open(path).map_err(|_err| denied())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            let opened = file.metadata().map_err(|_err| denied())?;
            if opened.ino() != meta.ino()
                || opened.dev() != meta.dev()
                || opened.mode() & 0o077 != 0
                || meta.uid() != home.metadata().map_err(|_err| denied())?.uid()
            {
                return Err(denied());
            }
        }
        let settings: Settings =
            serde_json::from_reader(std::io::BufReader::new(file)).map_err(|_err| denied())?;
        if !settings.validate(owner) {
            return Err(denied());
        }
        let responder = match scheme {
            "SwarmDispatcher" if same(token, &settings.dispatcher.token) => None,
            "SwarmPrivate" => Some(
                settings
                    .responders
                    .iter()
                    .position(|id| same(token, &id.token))
                    .ok_or_else(denied)?,
            ),
            _ => return Err(denied()),
        };
        Ok(Self {
            settings,
            responder,
        })
    }

    fn tools(&self) -> &'static [&'static str] {
        if self.responder.is_some() {
            RELAY
        } else {
            DISPATCH
        }
    }

    fn authorize(self, tool: &str, body: &[u8]) -> Result<(AuthenticatedScope, Policy), AppError> {
        if !self.tools().contains(&tool) {
            return Err(denied());
        }
        let s = self.settings;
        let principal = if let Some(index) = self.responder {
            let relay: RelayDecisionRequest = decode(body)?;
            let sender = &s.responders[index];
            if !s
                .proofs
                .iter()
                .any(|p| p.sender == sender.principal && p.request == relay)
            {
                return Err(denied());
            }
            &sender.principal
        } else {
            let context = match tool {
                AdmitRunRequest::NAME => decode::<AdmitRunRequest>(body)?.context,
                ExecutionSnapshotRequest::NAME => decode::<ExecutionSnapshotRequest>(body)?.context,
                ExecutionEventsRequest::NAME => decode::<ExecutionEventsRequest>(body)?.context,
                RecoverRunRequest::NAME => {
                    let recover: RecoverRunRequest = decode(body)?;
                    if !s.policy.actions.contains(&recover.action) {
                        return Err(denied());
                    }
                    recover.context
                }
                _ => return Err(denied()),
            };
            if !s.matches(&context) {
                return Err(denied());
            }
            &s.dispatcher.principal
        };
        Ok((
            AuthenticatedScope {
                workspace_id: s.workspace_id,
                repo_id: s.repo_id,
                principal: principal.as_str().to_owned(),
                actions: s.policy.actions.clone(),
            },
            s.policy,
        ))
    }
}

fn decode<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T, AppError> {
    serde_json::from_slice(bytes).map_err(|_err| denied())
}

impl AppService {
    fn verify_execution(&self, headers: &HeaderMap) -> Result<Verified, AppError> {
        Verified::load(&self.engine().options().hub_home, self.hub_token(), headers)
    }

    /// Recheck discovery on every tools/list, including after reconnection.
    pub fn execution_tools(
        &self,
        headers: &HeaderMap,
    ) -> Result<&'static [&'static str], AppError> {
        Ok(self.verify_execution(headers)?.tools())
    }

    /// Use the exact flat JSON arguments passed to the tool. Never cache grants.
    pub fn authorize_execution(
        &self,
        headers: &HeaderMap,
        tool: &str,
        body: &[u8],
    ) -> Result<(AuthenticatedScope, Policy), AppError> {
        self.verify_execution(headers)?.authorize(tool, body)
    }
}

/// Dedicated loopback namespace. Legacy handlers can never receive a grant.
pub(super) async fn guard(
    service: &AppService,
    tool: String,
    req: super::Request,
    next: super::Next,
) -> super::Response {
    use super::IntoResponse as _;
    use axum::http::Method;
    if req.uri().query().is_some() {
        return super::unauthorized();
    }
    if req.method() == Method::GET && tool == "tools" {
        return match service.execution_tools(req.headers()) {
            Ok(tools) => super::no_store(super::Json(tools).into_response()),
            Err(_) => super::unauthorized(),
        };
    }
    if req.method() != Method::POST {
        return super::unauthorized();
    }
    let (mut parts, body) = req.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, 2 * 1024 * 1024).await else {
        return super::unauthorized();
    };
    let Ok(grant) = service.authorize_execution(&parts.headers, &tool, &bytes) else {
        return super::unauthorized();
    };
    parts.headers.remove(AUTHORIZATION);
    parts.extensions.insert(grant);
    next.run(super::Request::from_parts(parts, bytes.into()))
        .await
}
