#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration tests assert directly on JSON-RPC responses"
)]

//! T11-C: the coordinator can add to a live worker's `owned_paths` during a run, and the fence
//! uses the new paths at once. Adding only: a fence is never narrowed or removed this way.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use serde_json::{Value, json};
use tempfile::TempDir;

use swarm_runner::adapters::broker::SwarmBroker;
use swarm_runner::adapters::mcp::build_mcp_router;
use swarm_runner::core::types::{MemberName, Seq};

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git");
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

struct Run {
    _tmp: TempDir,
    broker: Arc<SwarmBroker>,
    url: String,
    coord: String,
    client: reqwest::Client,
    server: tokio::task::JoinHandle<()>,
}

impl Run {
    async fn start() -> Self {
        let tmp = TempDir::new().expect("tempdir");
        let repo = tmp.path().join("repo");
        fs::create_dir_all(repo.join("src/core")).expect("mkdir");
        fs::create_dir_all(repo.join("src/cli")).expect("mkdir");
        fs::write(repo.join("src/core/inside.rs"), "pub fn a() -> u8 { 1 }\n").expect("write");
        fs::write(repo.join("src/cli/outside.rs"), "pub fn b() -> u8 { 2 }\n").expect("write");
        git(&repo, &["init", "-q"]);
        git(&repo, &["config", "user.email", "t@test.local"]);
        git(&repo, &["config", "user.name", "T"]);
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "init"]);

        // A temp hub home keeps the test away from the real home directory.
        let hub = tmp.path().join("hub");
        let (broker, coord) = SwarmBroker::open_for_hub(
            repo,
            tmp.path().join("run"),
            &crate::with_saved_models(hub.clone()),
        )
        .expect("broker");
        // Builders/testers here work in the repo root, which a git repo allows only with owner consent.
        broker
            .set_inherit_workspace_consent(true)
            .expect("inherit consent");
        let broker = Arc::new(broker);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let url = format!("http://{}/mcp", listener.local_addr().expect("addr"));
        let app = build_mcp_router(Arc::clone(&broker));
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self {
            _tmp: tmp,
            broker,
            url,
            coord,
            client: reqwest::Client::new(),
            server,
        }
    }

    async fn call(&self, token: &str, tool: &str, args: Value) -> Value {
        self.client
            .post(&self.url)
            .bearer_auth(token)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": { "name": tool, "arguments": args },
            }))
            .send()
            .await
            .expect("request")
            .json::<Value>()
            .await
            .expect("json")["result"]
            .clone()
    }

    /// Adds a fenced builder in its own worktree; returns (token, worktree).
    async fn add_builder(&self, name: &str, owned: &[&str]) -> (String, PathBuf) {
        let res = self
            .call(
                &self.coord,
                "swarm",
                json!({ "action": "add", "name": name, "role": "builder", "workspace": "share",
                        "brief": "build", "owned_paths": owned }),
            )
            .await;
        assert_eq!(res["isError"], false, "{res}");
        let wt = PathBuf::from(
            res["structuredContent"]["workspace_path"]
                .as_str()
                .expect("workspace"),
        );
        (self.token(name), wt)
    }

    fn token(&self, name: &str) -> String {
        self.broker
            .list_members_with_tokens()
            .expect("members")
            .into_iter()
            .find(|(m, _)| m.name.as_str() == name)
            .map(|(_, t)| t)
            .expect("token")
    }

    fn owned(&self, name: &str) -> Vec<String> {
        self.broker
            .list_members()
            .expect("members")
            .into_iter()
            .find(|m| m.name.as_str() == name)
            .expect("member")
            .owned_paths
    }

    fn lines_about_paths(&self) -> Vec<String> {
        self.broker
            .read_board(&MemberName::coordinator(), Seq::ZERO, Some("*"), 500)
            .expect("board")
            .into_iter()
            .map(|p| p.text)
            .filter(|t| t.contains("may now also change"))
            .collect()
    }

    async fn amend(&self, token: &str, name: &str, owned: Value) -> Value {
        self.call(
            token,
            "swarm",
            json!({ "action": "own", "name": name, "owned_paths": owned }),
        )
        .await
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn added_paths_take_effect_at_once_and_are_recorded_on_the_board() {
    let run = Run::start().await;
    let (token, wt) = run.add_builder("builder-a", &["src/core/**"]).await;

    // The worker is mid-turn and has already touched a file it does not own yet.
    fs::write(wt.join("src/cli/outside.rs"), "pub fn b() -> u8 { 3 }\n").expect("edit");
    let check = run
        .call(&token, "run_check", json!({ "run_jigs": false }))
        .await;
    assert_eq!(
        check["structuredContent"]["blast_radius"]["ownership_violations"],
        json!(["src/cli/outside.rs"]),
        "fenced out before the change: {check}"
    );

    let res = run
        .amend(&run.coord, "builder-a", json!(["src/cli/**", "1:2.rs"]))
        .await;
    assert_eq!(res["isError"], false, "{res}");
    let both = vec![
        "src/core/**".to_owned(),
        "src/cli/**".to_owned(),
        "1:2.rs".to_owned(),
    ];
    assert_eq!(run.owned("builder-a"), both, "added, never replaced");

    // Both the new file and the one it owned from the start pass now.
    fs::write(wt.join("src/core/inside.rs"), "pub fn a() -> u8 { 9 }\n").expect("edit");
    let check = run
        .call(&token, "run_check", json!({ "run_jigs": false }))
        .await;
    assert_eq!(check["structuredContent"]["status"], "pass", "{check}");

    // Asking again for a path it already has, however it is spelled, changes nothing and posts
    // nothing.
    let res = run
        .amend(
            &run.coord,
            "builder-a",
            json!(["src/cli/**", "./src/core/**", " src\\cli\\** "]),
        )
        .await;
    assert_eq!(res["isError"], false, "{res}");
    assert_eq!(run.owned("builder-a"), both);

    let lines = run.lines_about_paths();
    assert_eq!(lines.len(), 1, "one board line per change: {lines:?}");
    assert!(lines[0].contains("@builder-a") && lines[0].contains("src/cli/**"));

    run.server.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn refused_calls_change_nothing_and_post_nothing() {
    let run = Run::start().await;
    let (token_a, _) = run.add_builder("builder-a", &["src/core/**"]).await;
    run.add_builder("builder-b", &["src/cli/**"]).await;
    run.add_builder("builder-free", &[]).await;

    for target in ["builder-a", "builder-b"] {
        let res = run.amend(&token_a, target, json!(["**"])).await;
        assert_eq!(res["isError"], true, "worker must be refused: {res}");
    }

    let res = run.amend(&run.coord, "ghost", json!(["src/**"])).await;
    assert_eq!(res["isError"], true, "unknown member: {res}");

    // A member with no fence has nothing to widen, and adding a path must never create one.
    let res = run
        .amend(&run.coord, "builder-free", json!(["src/**"]))
        .await;
    assert_eq!(res["isError"], true, "no fence to widen: {res}");
    assert!(run.owned("builder-free").is_empty(), "still no fence");

    for bad in [
        "../outside/**",
        "/etc/**",
        "src/../../x",
        ".//etc/**",
        "./C:/Windows/**",
        "",
        "   ",
        "./",
    ] {
        let res = run.amend(&run.coord, "builder-a", json!([bad])).await;
        assert_eq!(res["isError"], true, "bad path {bad:?}: {res}");
        // `add` applies the same rule.
        let res = run
            .call(
                &run.coord,
                "swarm",
                json!({ "action": "add", "name": "builder-c", "role": "builder",
                        "brief": "x", "owned_paths": [bad] }),
            )
            .await;
        assert_eq!(res["isError"], true, "add with {bad:?}: {res}");
    }

    // Nothing to add, or an entry that is not a path: refused, never read as "no fence".
    for bad in [
        json!(null),
        json!([]),
        json!("src/**"),
        json!([{ "glob": "src/**" }]),
        json!(["src/cli/**", 123]),
    ] {
        let res = run.amend(&run.coord, "builder-a", bad.clone()).await;
        assert_eq!(res["isError"], true, "{bad}: {res}");
    }
    // `add` refuses a bad entry too, where dropping it would leave the worker with no fence.
    let res = run
        .call(
            &run.coord,
            "swarm",
            json!({ "action": "add", "name": "builder-c", "role": "builder", "brief": "x",
                    "owned_paths": [{ "glob": "src/**" }] }),
        )
        .await;
    assert_eq!(res["isError"], true, "add with a non-string entry: {res}");

    let res = run
        .call(
            &run.coord,
            "swarm",
            json!({ "action": "kill", "name": "builder-b" }),
        )
        .await;
    assert_eq!(res["isError"], false, "{res}");
    let res = run.amend(&run.coord, "builder-b", json!(["src/**"])).await;
    assert_eq!(res["isError"], true, "killed member: {res}");

    assert_eq!(run.owned("builder-a"), vec!["src/core/**".to_owned()]);
    assert_eq!(run.owned("builder-b"), vec!["src/cli/**".to_owned()]);
    assert!(run.lines_about_paths().is_empty(), "refusals post nothing");
    run.server.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_that_cannot_be_posted_is_not_made() {
    let run = Run::start().await;
    let channel = |op: &str| json!({ "action": "channel", "op": op, "channel": "feat" });
    let res = run.call(&run.coord, "swarm", channel("create")).await;
    assert_eq!(res["isError"], false, "{res}");
    let res = run
        .call(
            &run.coord,
            "swarm",
            json!({ "action": "add", "name": "builder-a", "role": "builder", "brief": "x",
                    "channels": ["feat"], "owned_paths": ["src/core/**"] }),
        )
        .await;
    assert_eq!(res["isError"], false, "{res}");
    let res = run.call(&run.coord, "swarm", channel("archive")).await;
    assert_eq!(res["isError"], false, "{res}");

    let res = run
        .amend(&run.coord, "builder-a", json!(["src/cli/**"]))
        .await;
    assert_eq!(res["isError"], true, "the post cannot land: {res}");
    assert_eq!(
        run.owned("builder-a"),
        vec!["src/core/**".to_owned()],
        "paths and board line change together or not at all"
    );
    assert!(run.lines_about_paths().is_empty(), "no board line");
    run.server.abort();
}
