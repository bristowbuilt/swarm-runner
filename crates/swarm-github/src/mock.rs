//! Deterministic in-memory [`GithubClient`] for tests.

use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};

use swarm_drivers::BoxFuture;

use crate::client::{
    CreatePrRequest, GithubClient, MergeableState, PrDetails, PrState, PullRequestInfo,
};
use crate::error::GithubError;

/// In-memory pull requests plus a log of every call.
///
/// Each PR holds a queue of states: [`GithubClient::get_pr`] returns the front and drops it
/// while later states remain, so the last queued state sticks.
#[derive(Debug, Default)]
pub struct MockGithubClient {
    state: Mutex<MockState>,
}

#[derive(Debug, Default)]
struct MockState {
    prs: BTreeMap<u64, VecDeque<PrDetails>>,
    logs: BTreeMap<String, String>,
    auth_error: Option<String>,
    calls: Vec<String>,
    comments: Vec<(u64, String)>,
    bodies: BTreeMap<u64, (String, String)>,
}

impl MockGithubClient {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, MockState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Makes `check_auth` fail with [`GithubError::NotAuthenticated`] (`None` clears it).
    pub fn set_auth_error(&self, error: Option<&str>) {
        self.lock().auth_error = error.map(str::to_owned);
    }

    /// Queues `details` as a later state of PR `details.info.number` (creating the PR).
    pub fn push_pr_state(&self, details: PrDetails) {
        let mut st = self.lock();
        st.bodies
            .entry(details.info.number)
            .or_insert_with(|| (details.info.title.clone(), String::new()));
        st.prs
            .entry(details.info.number)
            .or_default()
            .push_back(details);
    }

    /// Replaces every queued state of PR `details.info.number` with `details`.
    pub fn set_pr_state(&self, details: PrDetails) {
        self.lock().prs.remove(&details.info.number);
        self.push_pr_state(details);
    }

    /// The text `fetch_failing_check_logs` returns for `check_name`.
    pub fn set_check_logs(&self, check_name: &str, logs: &str) {
        self.lock()
            .logs
            .insert(check_name.to_owned(), logs.to_owned());
    }

    /// Every call so far, e.g. `create_pr swarm/r1 -> main` or `get_pr #7`.
    pub fn calls(&self) -> Vec<String> {
        self.lock().calls.clone()
    }

    /// Every posted comment as `(pr_number, body)`.
    pub fn comments(&self) -> Vec<(u64, String)> {
        self.lock().comments.clone()
    }

    /// The latest `(title, body)` written by `create_pr` / `update_pr_body`.
    pub fn pr_text(&self, pr_number: u64) -> Option<(String, String)> {
        self.lock().bodies.get(&pr_number).cloned()
    }

    /// Number of PRs ever created or queued.
    pub fn pr_count(&self) -> usize {
        self.lock().prs.len()
    }

    fn record(&self, call: String) -> MutexGuard<'_, MockState> {
        let mut st = self.lock();
        st.calls.push(call);
        st
    }
}

fn missing(pr_number: u64) -> GithubError {
    GithubError::InvalidState(format!("mock has no PR #{pr_number}"))
}

fn ready<'a, T: Send + 'a>(value: T) -> BoxFuture<'a, T> {
    Box::pin(async move { value })
}

impl GithubClient for MockGithubClient {
    fn check_auth<'a>(&'a self, _repo_path: &'a Path) -> BoxFuture<'a, Result<(), GithubError>> {
        let st = self.record("check_auth".to_owned());
        let res = st
            .auth_error
            .clone()
            .map_or(Ok(()), |e| Err(GithubError::NotAuthenticated(e)));
        ready(res)
    }

    fn find_open_pr<'a>(
        &'a self,
        _repo_path: &'a Path,
        head_branch: &'a str,
    ) -> BoxFuture<'a, Result<Option<PullRequestInfo>, GithubError>> {
        let st = self.record(format!("find_open_pr {head_branch}"));
        let found = st
            .prs
            .values()
            .filter_map(VecDeque::front)
            .find(|d| d.info.head_ref == head_branch && d.info.state == PrState::Open)
            .map(|d| d.info.clone());
        ready(Ok(found))
    }

    fn create_pr<'a>(
        &'a self,
        _repo_path: &'a Path,
        req: &'a CreatePrRequest,
    ) -> BoxFuture<'a, Result<PullRequestInfo, GithubError>> {
        let call = format!("create_pr {} -> {}", req.head_branch, req.base_branch);
        let mut st = self.record(call);
        let number = st.prs.keys().next_back().map_or(1, |n| n + 1);
        let info = PullRequestInfo {
            number,
            url: format!("https://github.com/mock/repo/pull/{number}"),
            title: req.title.clone(),
            state: PrState::Open,
            head_ref: req.head_branch.clone(),
            base_ref: req.base_branch.clone(),
            head_sha: String::new(),
            mergeable: MergeableState::Unknown,
            is_draft: req.draft,
        };
        let details = PrDetails {
            info: info.clone(),
            checks: Vec::new(),
            review_threads: Vec::new(),
            reviews_approved_count: 0,
            reviews_changes_requested_count: 0,
        };
        st.prs.insert(number, VecDeque::from([details]));
        st.bodies
            .insert(number, (req.title.clone(), req.body.clone()));
        ready(Ok(info))
    }

    fn update_pr_body<'a>(
        &'a self,
        _repo_path: &'a Path,
        pr_number: u64,
        title: &'a str,
        body: &'a str,
    ) -> BoxFuture<'a, Result<(), GithubError>> {
        let mut st = self.record(format!("update_pr_body #{pr_number}"));
        let Some(states) = st.prs.get_mut(&pr_number) else {
            return ready(Err(missing(pr_number)));
        };
        for d in states.iter_mut() {
            title.clone_into(&mut d.info.title);
        }
        st.bodies
            .insert(pr_number, (title.to_owned(), body.to_owned()));
        ready(Ok(()))
    }

    fn get_pr<'a>(
        &'a self,
        _repo_path: &'a Path,
        pr_number: u64,
    ) -> BoxFuture<'a, Result<PrDetails, GithubError>> {
        let mut st = self.record(format!("get_pr #{pr_number}"));
        let res = match st.prs.get_mut(&pr_number) {
            Some(q) if q.len() > 1 => q.pop_front().ok_or_else(|| missing(pr_number)),
            Some(q) => q.front().cloned().ok_or_else(|| missing(pr_number)),
            None => Err(missing(pr_number)),
        };
        ready(res)
    }

    fn fetch_failing_check_logs<'a>(
        &'a self,
        _repo_path: &'a Path,
        pr_number: u64,
        check_name: &'a str,
    ) -> BoxFuture<'a, Result<String, GithubError>> {
        let st = self.record(format!(
            "fetch_failing_check_logs #{pr_number} {check_name}"
        ));
        let logs = st.logs.get(check_name).cloned().unwrap_or_default();
        ready(Ok(logs))
    }

    fn post_pr_comment<'a>(
        &'a self,
        _repo_path: &'a Path,
        pr_number: u64,
        body: &'a str,
    ) -> BoxFuture<'a, Result<(), GithubError>> {
        let mut st = self.record(format!("post_pr_comment #{pr_number}"));
        st.comments.push((pr_number, body.to_owned()));
        ready(Ok(()))
    }
}
