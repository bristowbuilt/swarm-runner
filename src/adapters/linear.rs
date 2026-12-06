//! Linear GraphQL API adapter: typed queries/mutations, raw `Authorization` header,
//! GraphQL `errors[]` extraction, and fail-closed vault/active-token redaction.

use std::path::{Path, PathBuf};
use std::time::Duration;

use reqwest::header;
use serde_json::{Map, Value, json};
use thiserror::Error;

use crate::adapters::integrations::{IntegrationEndpoints, resolve_linear_token};
use crate::adapters::secrets::redact_with_vault_secrets;
use crate::core::linear::{
    CreateLinearCommentInput, CreateLinearIssueInput, LinearComment, LinearCycle, LinearIssue,
    LinearLabel, LinearTeam, LinearTeamMetadata, LinearWorkflowState, UpdateLinearIssueInput,
    validate_create_linear_comment, validate_create_linear_issue, validate_update_linear_issue,
};
use crate::core::secrets::redact_text_with_secrets;

pub const LINEAR_DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);
pub const LINEAR_SYNC_TIMEOUT: Duration = Duration::from_secs(5);

const ISSUE_FIELDS: &str = "id identifier title description priority url createdAt updatedAt state { id name type color } assignee { id name email } cycle { id number name startsAt endsAt isActive } project { id name state } labels { nodes { id name color } }";

/// Errors returned by the Linear GraphQL adapter (all upstream strings are secret-redacted).
#[derive(Debug, Error)]
pub enum LinearClientError {
    #[error("No Linear API key configured (save LINEAR_API_KEY in Settings -> Integrations)")]
    MissingApiKey,
    #[error("{0}")]
    InvalidInput(String),
    #[error("Linear resource not found: {0}")]
    NotFound(String),
    #[error("{0}")]
    Upstream(String),
}

/// Optional filter parameters for listing Linear issues within a bound team.
#[derive(Debug, Clone, Default)]
pub struct LinearIssueListFilter {
    pub state_id: Option<String>,
    pub cycle_id: Option<String>,
    pub project_id: Option<String>,
    pub assignee_id: Option<String>,
    pub priority: Option<u8>,
    pub query: Option<String>,
    pub limit: Option<u32>,
}

/// Configured Linear GraphQL HTTP client.
#[derive(Debug, Clone)]
pub struct LinearClient {
    hub_home: PathBuf,
    api_url: String,
    api_key: String,
    http: reqwest::Client,
}

impl LinearClient {
    /// Builds a Linear GraphQL client using the active Vault/Env `LINEAR_API_KEY`
    /// and the Hub's injectable `IntegrationEndpoints`.
    pub fn from_hub(
        hub_home: &Path,
        endpoints: &IntegrationEndpoints,
        timeout: Duration,
    ) -> Result<Self, LinearClientError> {
        let Some((api_key, _source)) = resolve_linear_token(hub_home) else {
            return Err(LinearClientError::MissingApiKey);
        };
        let http = reqwest::Client::builder()
            .timeout(timeout)
            .build()
            .map_err(|err| {
                let msg = format!("failed to initialize Linear HTTP client: {err}");
                LinearClientError::Upstream(scrub_secret(hub_home, &api_key, &msg))
            })?;
        Ok(Self {
            hub_home: hub_home.to_path_buf(),
            api_url: endpoints.linear_api_url.clone(),
            api_key,
            http,
        })
    }

    fn scrub(&self, raw: &str) -> String {
        scrub_secret(&self.hub_home, &self.api_key, raw)
    }

    async fn graphql(&self, query: &str, variables: Value) -> Result<Value, LinearClientError> {
        let payload = json!({ "query": query, "variables": variables });
        let resp = self
            .http
            .post(&self.api_url)
            .header(header::AUTHORIZATION, self.api_key.as_str())
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::USER_AGENT, "swarm-runner")
            .json(&payload)
            .send()
            .await
            .map_err(|err| LinearClientError::Upstream(self.scrub(&err.to_string())))?;

        let status = resp.status();
        let body_text = resp.text().await.unwrap_or_default();
        let parsed: Option<Value> = serde_json::from_str(&body_text).ok();

        if !status.is_success() {
            let raw_msg = extract_graphql_error(parsed.as_ref()).unwrap_or_else(|| {
                format!("Linear API HTTP {}: {}", status.as_u16(), body_text.trim())
            });
            return Err(LinearClientError::Upstream(self.scrub(&raw_msg)));
        }
        let Some(val) = parsed else {
            return Err(LinearClientError::Upstream("non-JSON response".to_owned()));
        };
        if let Some(gql_err) = extract_graphql_error(Some(&val)) {
            return Err(LinearClientError::Upstream(self.scrub(&gql_err)));
        }
        Ok(val.get("data").cloned().unwrap_or(Value::Null))
    }

    /// Fetches team workflow states, cycles, projects, labels, and members.
    pub async fn fetch_team_metadata(
        &self,
        team_id: &str,
    ) -> Result<LinearTeamMetadata, LinearClientError> {
        let query = "query TeamMetadata($teamId: String!) { team(id: $teamId) { id key name states(first: 50) { nodes { id name type color } } cycles(first: 25) { nodes { id number name startsAt endsAt isActive } } projects(first: 50) { nodes { id name state } } labels(first: 100) { nodes { id name color } } members(first: 100) { nodes { id name email } } } }";
        let data = self.graphql(query, json!({ "teamId": team_id })).await?;
        let tv = data
            .get("team")
            .filter(|v| !v.is_null())
            .ok_or_else(|| LinearClientError::NotFound(format!("team '{team_id}'")))?;
        let team: LinearTeam = serde_json::from_value(tv.clone())
            .map_err(|err| LinearClientError::Upstream(format!("malformed team object: {err}")))?;
        Ok(LinearTeamMetadata {
            team,
            states: parse_nodes(tv.pointer("/states/nodes"), parse_state),
            cycles: parse_nodes(
                tv.pointer("/cycles/nodes")
                    .or_else(|| data.pointer("/cycles/nodes")),
                parse_cycle,
            ),
            projects: parse_serde_nodes(tv.pointer("/projects/nodes")),
            labels: parse_nodes(tv.pointer("/labels/nodes"), parse_label),
            users: parse_serde_nodes(
                tv.pointer("/members/nodes")
                    .or_else(|| data.pointer("/users/nodes")),
            ),
        })
    }

    /// Lists cycles for the bound Linear team.
    pub async fn list_cycles(&self, team_id: &str) -> Result<Vec<LinearCycle>, LinearClientError> {
        let query = "query TeamCycles($teamId: String!) { team(id: $teamId) { id cycles(first: 25) { nodes { id number name startsAt endsAt isActive } } } }";
        let data = self.graphql(query, json!({ "teamId": team_id })).await?;
        Ok(parse_nodes(
            data.pointer("/team/cycles/nodes")
                .or_else(|| data.pointer("/cycles/nodes")),
            parse_cycle,
        ))
    }

    /// Lists issues for `team_id` matching optional filters.
    pub async fn list_issues(
        &self,
        team_id: &str,
        filter: &LinearIssueListFilter,
    ) -> Result<Vec<LinearIssue>, LinearClientError> {
        let first = filter.limit.unwrap_or(50).clamp(1, 100);
        let mut gql_filter = Map::new();
        gql_filter.insert("team".to_owned(), json!({ "id": { "eq": team_id } }));
        for (k, v) in [
            ("state", filter.state_id.as_deref()),
            ("cycle", filter.cycle_id.as_deref()),
            ("project", filter.project_id.as_deref()),
            ("assignee", filter.assignee_id.as_deref()),
        ] {
            if let Some(id) = clean_opt(v) {
                gql_filter.insert(k.to_owned(), json!({ "id": { "eq": id } }));
            }
        }
        if let Some(prio) = filter.priority {
            gql_filter.insert("priority".to_owned(), json!({ "eq": prio }));
        }
        let query = format!(
            "query ListIssues($first: Int!, $filter: IssueFilter) {{ issues(first: $first, filter: $filter) {{ nodes {{ {ISSUE_FIELDS} }} }} }}"
        );
        let data = self
            .graphql(&query, json!({ "first": first, "filter": gql_filter }))
            .await?;
        let mut items = parse_nodes(
            data.pointer("/issues/nodes")
                .or_else(|| data.pointer("/team/issues/nodes")),
            parse_issue,
        );
        apply_local_filters(&mut items, filter);
        Ok(items)
    }

    /// Fetches a single Linear issue together with its comments.
    pub async fn get_issue(
        &self,
        issue_id: &str,
    ) -> Result<(LinearIssue, Vec<LinearComment>), LinearClientError> {
        require_issue_id(issue_id)?;
        let query = format!(
            "query GetIssue($id: String!) {{ issue(id: $id) {{ {ISSUE_FIELDS} comments(first: 50) {{ nodes {{ id body createdAt user {{ id name email }} }} }} }} }}"
        );
        let data = self.graphql(&query, json!({ "id": issue_id })).await?;
        let iv = data
            .get("issue")
            .filter(|v| !v.is_null())
            .ok_or_else(|| LinearClientError::NotFound(format!("issue '{issue_id}'")))?;
        let issue = parse_issue(iv)
            .ok_or_else(|| LinearClientError::Upstream("malformed issue object".to_owned()))?;
        Ok((
            issue,
            parse_nodes(iv.pointer("/comments/nodes"), parse_comment),
        ))
    }

    /// Creates a new Linear issue after validating the payload.
    pub async fn create_issue(
        &self,
        input: &CreateLinearIssueInput,
    ) -> Result<LinearIssue, LinearClientError> {
        validate_create_linear_issue(input)
            .map_err(|e| LinearClientError::InvalidInput(e.to_string()))?;
        let mut gql_input = Map::new();
        gql_input.insert("teamId".to_owned(), json!(input.team_id.trim()));
        gql_input.insert("title".to_owned(), json!(input.title.trim()));
        if let Some(ref desc) = input.description {
            gql_input.insert("description".to_owned(), json!(desc));
        }
        if let Some(prio) = input.priority {
            gql_input.insert("priority".to_owned(), json!(prio));
        }
        for (k, v) in [
            ("stateId", input.state_id.as_deref()),
            ("assigneeId", input.assignee_id.as_deref()),
            ("cycleId", input.cycle_id.as_deref()),
            ("projectId", input.project_id.as_deref()),
        ] {
            if let Some(id) = clean_opt(v) {
                gql_input.insert(k.to_owned(), json!(id));
            }
        }
        if !input.label_ids.is_empty() {
            gql_input.insert("labelIds".to_owned(), json!(input.label_ids));
        }
        let query = format!(
            "mutation CreateIssue($input: IssueCreateInput!) {{ issueCreate(input: $input) {{ success issue {{ {ISSUE_FIELDS} }} }} }}"
        );
        let data = self.graphql(&query, json!({ "input": gql_input })).await?;
        parse_issue_at(&data, "/issueCreate/issue", "issueCreate")
    }

    /// Updates an existing Linear issue after validating the patch payload.
    pub async fn update_issue(
        &self,
        issue_id: &str,
        input: &UpdateLinearIssueInput,
    ) -> Result<LinearIssue, LinearClientError> {
        require_issue_id(issue_id)?;
        validate_update_linear_issue(input)
            .map_err(|e| LinearClientError::InvalidInput(e.to_string()))?;
        let mut gql_input = Map::new();
        if let Some(ref title) = input.title {
            gql_input.insert("title".to_owned(), json!(title.trim()));
        }
        if let Some(ref desc) = input.description {
            gql_input.insert("description".to_owned(), json!(desc));
        }
        if let Some(prio) = input.priority {
            gql_input.insert("priority".to_owned(), json!(prio));
        }
        if let Some(ref sid) = input.state_id {
            gql_input.insert("stateId".to_owned(), json!(sid.trim()));
        }
        insert_clearable(&mut gql_input, "assigneeId", input.assignee_id.as_deref());
        insert_clearable(&mut gql_input, "cycleId", input.cycle_id.as_deref());
        insert_clearable(&mut gql_input, "projectId", input.project_id.as_deref());
        if let Some(ref labels) = input.label_ids {
            gql_input.insert("labelIds".to_owned(), json!(labels));
        }
        let query = format!(
            "mutation UpdateIssue($id: String!, $input: IssueUpdateInput!) {{ issueUpdate(id: $id, input: $input) {{ success issue {{ {ISSUE_FIELDS} }} }} }}"
        );
        let data = self
            .graphql(&query, json!({ "id": issue_id, "input": gql_input }))
            .await?;
        parse_issue_at(&data, "/issueUpdate/issue", &format!("issue '{issue_id}'"))
    }

    /// Posts a Markdown comment on `issue_id`.
    pub async fn create_comment(
        &self,
        issue_id: &str,
        input: &CreateLinearCommentInput,
    ) -> Result<LinearComment, LinearClientError> {
        require_issue_id(issue_id)?;
        validate_create_linear_comment(input)
            .map_err(|e| LinearClientError::InvalidInput(e.to_string()))?;
        let query = "mutation CreateComment($input: CommentCreateInput!) { commentCreate(input: $input) { success comment { id body createdAt user { id name email } } } }";
        let vars = json!({ "input": { "issueId": issue_id, "body": input.body.trim() } });
        let data = self.graphql(query, vars).await?;
        let cmt_val = data
            .pointer("/commentCreate/comment")
            .ok_or_else(|| LinearClientError::Upstream("commentCreate missing comment".into()))?;
        parse_comment(cmt_val)
            .ok_or_else(|| LinearClientError::Upstream("malformed comment".into()))
    }
}

fn parse_issue_at(data: &Value, ptr: &str, ctx: &str) -> Result<LinearIssue, LinearClientError> {
    let val = data
        .pointer(ptr)
        .filter(|v| !v.is_null())
        .ok_or_else(|| LinearClientError::NotFound(ctx.to_owned()))?;
    parse_issue(val).ok_or_else(|| LinearClientError::Upstream(format!("malformed {ctx}")))
}

fn require_issue_id(issue_id: &str) -> Result<(), LinearClientError> {
    if issue_id.trim().is_empty() {
        return Err(LinearClientError::InvalidInput(
            "Linear issue_id must not be empty".to_owned(),
        ));
    }
    Ok(())
}

fn clean_opt(opt: Option<&str>) -> Option<String> {
    opt.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn insert_clearable(map: &mut Map<String, Value>, key: &str, val: Option<&str>) {
    if let Some(raw) = val {
        let t = raw.trim();
        map.insert(
            key.to_owned(),
            if t.is_empty() { Value::Null } else { json!(t) },
        );
    }
}

fn apply_local_filters(items: &mut Vec<LinearIssue>, filter: &LinearIssueListFilter) {
    let (sid, cid) = (
        clean_opt(filter.state_id.as_deref()),
        clean_opt(filter.cycle_id.as_deref()),
    );
    let (pid, aid) = (
        clean_opt(filter.project_id.as_deref()),
        clean_opt(filter.assignee_id.as_deref()),
    );
    let q = clean_opt(filter.query.as_deref()).map(|s| s.to_ascii_lowercase());
    items.retain(|iss| {
        sid.as_deref()
            .is_none_or(|s| iss.state.as_ref().map(|x| x.id.as_str()) == Some(s))
            && cid
                .as_deref()
                .is_none_or(|c| iss.cycle.as_ref().map(|x| x.id.as_str()) == Some(c))
            && pid
                .as_deref()
                .is_none_or(|p| iss.project.as_ref().map(|x| x.id.as_str()) == Some(p))
            && aid
                .as_deref()
                .is_none_or(|a| iss.assignee.as_ref().map(|x| x.id.as_str()) == Some(a))
            && filter.priority.is_none_or(|p| iss.priority == p)
            && q.as_deref().is_none_or(|n| {
                iss.identifier.to_ascii_lowercase().contains(n)
                    || iss.title.to_ascii_lowercase().contains(n)
                    || iss
                        .description
                        .as_deref()
                        .is_some_and(|d| d.to_ascii_lowercase().contains(n))
            })
    });
}

fn str_field(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).map(ToOwned::to_owned)
}

fn str_either(v: &Value, a: &str, b: &str) -> Option<String> {
    str_field(v, a).or_else(|| str_field(v, b))
}

fn parse_nodes<T>(val: Option<&Value>, f: fn(&Value) -> Option<T>) -> Vec<T> {
    val.and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(f).collect())
        .unwrap_or_default()
}

fn parse_serde_nodes<T: serde::de::DeserializeOwned>(val: Option<&Value>) -> Vec<T> {
    val.and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| serde_json::from_value(v.clone()).ok())
                .collect()
        })
        .unwrap_or_default()
}

fn parse_state(v: &Value) -> Option<LinearWorkflowState> {
    Some(LinearWorkflowState {
        id: str_field(v, "id")?,
        name: str_field(v, "name")?,
        state_type: str_either(v, "type", "state_type").unwrap_or_default(),
        color: str_field(v, "color").unwrap_or_else(|| "#94a3b8".to_owned()),
    })
}

fn parse_cycle(v: &Value) -> Option<LinearCycle> {
    Some(LinearCycle {
        id: str_field(v, "id")?,
        number: v.get("number").and_then(Value::as_u64).unwrap_or(0),
        name: str_field(v, "name"),
        starts_at: str_either(v, "startsAt", "starts_at"),
        ends_at: str_either(v, "endsAt", "ends_at"),
        is_active: v
            .get("isActive")
            .or_else(|| v.get("is_active"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}

fn parse_label(v: &Value) -> Option<LinearLabel> {
    Some(LinearLabel {
        id: str_field(v, "id")?,
        name: str_field(v, "name")?,
        color: str_field(v, "color").unwrap_or_else(|| "#64748b".to_owned()),
    })
}

fn parse_comment(v: &Value) -> Option<LinearComment> {
    let user_name = v
        .pointer("/user/name")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .or_else(|| str_field(v, "user_name"));
    Some(LinearComment {
        id: str_field(v, "id")?,
        body: str_field(v, "body")?,
        user_name,
        created_at: str_either(v, "createdAt", "created_at").unwrap_or_default(),
    })
}

fn parse_issue(v: &Value) -> Option<LinearIssue> {
    let priority = v
        .get("priority")
        .and_then(Value::as_u64)
        .and_then(|n| u8::try_from(n).ok())
        .unwrap_or(0);
    let labels = parse_nodes(
        v.pointer("/labels/nodes").or_else(|| v.get("labels")),
        parse_label,
    );
    Some(LinearIssue {
        id: str_field(v, "id")?,
        identifier: str_field(v, "identifier")?,
        title: str_field(v, "title")?,
        description: str_field(v, "description"),
        priority,
        url: str_field(v, "url").unwrap_or_default(),
        state: v.get("state").and_then(parse_state),
        assignee: v
            .get("assignee")
            .and_then(|x| serde_json::from_value(x.clone()).ok()),
        cycle: v.get("cycle").and_then(parse_cycle),
        project: v
            .get("project")
            .and_then(|x| serde_json::from_value(x.clone()).ok()),
        labels,
        created_at: str_either(v, "createdAt", "created_at").unwrap_or_default(),
        updated_at: str_either(v, "updatedAt", "updated_at").unwrap_or_default(),
    })
}

fn extract_graphql_error(val: Option<&Value>) -> Option<String> {
    let msgs: Vec<&str> = val?
        .get("errors")?
        .as_array()?
        .iter()
        .filter_map(|e| e.get("message").and_then(Value::as_str))
        .collect();
    (!msgs.is_empty()).then(|| msgs.join("; "))
}

fn scrub_secret(hub_home: &Path, active_token: &str, raw: &str) -> String {
    let vault_scrubbed = redact_with_vault_secrets(hub_home, raw);
    redact_text_with_secrets(&vault_scrubbed, &[active_token])
}
