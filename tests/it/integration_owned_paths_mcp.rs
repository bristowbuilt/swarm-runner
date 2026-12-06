#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    reason = "end-to-end MCP integration tests assert directly on JSON-RPC responses"
)]

use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use serde_json::{Value, json};
use tempfile::TempDir;

use swarm_runner::adapters::broker::SwarmBroker;
use swarm_runner::adapters::config::ProjectConfig;
use swarm_runner::adapters::git::{GitError, changed_files_since, read_file_at_rev};
use swarm_runner::adapters::jigs::{CheckStatus, run_check_suite};
use swarm_runner::adapters::mcp::build_mcp_router;
use swarm_runner::adapters::packs_loader::PacksLoader;
use swarm_runner::core::checks::{FindingKind, SourceFile, check_dead_exports};
use swarm_runner::core::providers::ModelsConfig;

fn git_run(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

async fn mcp_rpc(
    client: &reqwest::Client,
    url: &str,
    token: &str,
    method: &str,
    params: Value,
) -> Value {
    let resp = client
        .post(url)
        .bearer_auth(token)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        }))
        .send()
        .await
        .expect("HTTP request succeeds");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    resp.json::<Value>().await.expect("valid JSON response")
}

async fn mcp_call(
    client: &reqwest::Client,
    url: &str,
    token: &str,
    tool_name: &str,
    arguments: Value,
) -> Value {
    mcp_rpc(
        client,
        url,
        token,
        "tools/call",
        json!({
            "name": tool_name,
            "arguments": arguments,
        }),
    )
    .await
}

fn init_clean_repo(repo_dir: &Path) -> String {
    fs::create_dir_all(repo_dir.join("src/core")).expect("mkdir src/core");
    fs::create_dir_all(repo_dir.join("src/cli")).expect("mkdir src/cli");
    fs::write(
        repo_dir.join("src/core/inside.rs"),
        "pub fn inside_helper() -> usize { 1 }\n",
    )
    .expect("write inside.rs");
    fs::write(
        repo_dir.join("src/cli/outside.rs"),
        "pub fn outside_helper() -> usize { 2 }\n",
    )
    .expect("write outside.rs");

    git_run(repo_dir, &["init", "-q"]);
    git_run(repo_dir, &["config", "user.email", "mcp@test.local"]);
    git_run(repo_dir, &["config", "user.name", "MCP Test"]);
    git_run(repo_dir, &["add", "."]);
    git_run(repo_dir, &["commit", "-q", "-m", "initial"]);
    git_run(repo_dir, &["rev-parse", "HEAD"])
}

#[tokio::test]
async fn owned_paths_fence_enforced_and_impact_scan_exposed_on_board_mcp() {
    let tmp = TempDir::new().expect("tempdir");
    let repo_dir = tmp.path().join("repo");
    let run_dir = tmp.path().join("run");
    let base_sha = init_clean_repo(&repo_dir);

    let (broker, coord_token) =
        SwarmBroker::open_with_models_config(repo_dir.clone(), run_dir, ModelsConfig::default())
            .expect("open broker");
    let broker = Arc::new(broker);
    let app = build_mcp_router(Arc::clone(&broker));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local addr");
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let mcp_url = format!("http://{addr}/mcp");
    let client = reqwest::Client::new();

    // 1. Verify tools/list exposes `impact_scan`, `run_check.member`, and `swarm.owned_paths`.
    let listed = mcp_rpc(&client, &mcp_url, &coord_token, "tools/list", json!({})).await;
    let tools = listed["result"]["tools"]
        .as_array()
        .expect("tools/list array");

    let swarm_tool = tools
        .iter()
        .find(|t| t["name"] == "swarm")
        .expect("swarm tool present");
    assert!(
        swarm_tool["inputSchema"]["properties"]
            .get("owned_paths")
            .is_some(),
        "swarm schema must expose owned_paths"
    );

    let run_check_tool = tools
        .iter()
        .find(|t| t["name"] == "run_check")
        .expect("run_check tool present");
    assert!(
        run_check_tool["inputSchema"]["properties"]
            .get("member")
            .is_some(),
        "run_check schema must expose member"
    );

    let impact_tool = tools
        .iter()
        .find(|t| t["name"] == "impact_scan")
        .expect("impact_scan tool present on board MCP");
    assert!(
        impact_tool["inputSchema"]["properties"]
            .get("targets")
            .is_some(),
        "impact_scan schema must expose targets"
    );
    assert!(
        impact_tool["inputSchema"]["properties"]
            .get("max_results")
            .is_some(),
        "impact_scan schema must expose max_results"
    );

    // 2. Dispatch `impact_scan` via Board MCP and verify structured ImpactReport response.
    let impact_res = mcp_call(
        &client,
        &mcp_url,
        &coord_token,
        "impact_scan",
        json!({
            "targets": ["src/core/inside.rs"],
            "max_results": 25
        }),
    )
    .await;
    assert_eq!(impact_res["result"]["isError"], false);
    let impact_payload = &impact_res["result"]["structuredContent"];
    assert!(impact_payload["hits"].is_array());
    assert!(impact_payload["checklist"].is_array());
    assert!(impact_payload["total_files_matched"].is_u64());
    assert!(impact_payload["truncated"].is_boolean());

    // 3. Add a fenced worker (`share` worktree + `owned_paths: ["src/core/**"]`) and an unfenced worker.
    let add_fenced = mcp_call(
        &client,
        &mcp_url,
        &coord_token,
        "swarm",
        json!({
            "action": "add",
            "name": "fenced-builder",
            "role": "builder",
            "workspace": "share",
            "brief": "Only edit src/core/**",
            "owned_paths": ["src/core/**"]
        }),
    )
    .await;
    assert_eq!(add_fenced["result"]["isError"], false);
    let fenced_token = member_token(&broker, "fenced-builder");
    let fenced_wt = std::path::PathBuf::from(
        add_fenced["result"]["structuredContent"]["workspace_path"]
            .as_str()
            .expect("fenced workspace path"),
    );

    let add_unfenced = mcp_call(
        &client,
        &mcp_url,
        &coord_token,
        "swarm",
        json!({
            "action": "add",
            "name": "free-builder",
            "role": "builder",
            "workspace": "share",
            "brief": "Unfenced worker"
        }),
    )
    .await;
    assert_eq!(add_unfenced["result"]["isError"], false);
    let unfenced_token = member_token(&broker, "free-builder");
    let unfenced_wt = std::path::PathBuf::from(
        add_unfenced["result"]["structuredContent"]["workspace_path"]
            .as_str()
            .expect("unfenced workspace path"),
    );

    // 4. (b) In-fence edit passes `run_check`.
    fs::write(
        fenced_wt.join("src/core/inside.rs"),
        "pub fn inside_helper() -> usize { 42 }\n",
    )
    .expect("edit in-fence file");
    let pass_res = mcp_call(
        &client,
        &mcp_url,
        &fenced_token,
        "run_check",
        json!({ "base_sha": base_sha, "run_jigs": false }),
    )
    .await;
    assert_eq!(pass_res["result"]["isError"], false);
    let pass_report = &pass_res["result"]["structuredContent"];
    assert_eq!(
        pass_report["status"], "pass",
        "in-fence edit must pass run_check: {pass_report}"
    );
    assert_eq!(
        pass_report["blast_radius"]["ownership_violations"],
        json!([])
    );

    // 5. (a) Out-of-fence edit fails `run_check` mechanically (both self-called and coordinator-called).
    fs::write(
        fenced_wt.join("src/cli/outside.rs"),
        "pub fn outside_helper() -> usize { 999 }\n",
    )
    .expect("edit out-of-fence file");

    // Self-call without explicit `member` automatically enforces caller's `owned_paths`.
    let fail_self = mcp_call(
        &client,
        &mcp_url,
        &fenced_token,
        "run_check",
        json!({ "run_jigs": false }),
    )
    .await;
    assert_eq!(fail_self["result"]["isError"], false);
    let fail_report = &fail_self["result"]["structuredContent"];
    assert_eq!(
        fail_report["status"], "code_failure",
        "out-of-fence edit must fail run_check: {fail_report}"
    );
    assert!(
        fail_report["static_findings"]
            .as_array()
            .expect("static_findings")
            .iter()
            .any(|f| f["kind"] == "ownership_violation" && f["path"] == "src/cli/outside.rs"),
        "expected OwnershipViolation finding for src/cli/outside.rs, got {fail_report}"
    );
    assert_eq!(
        fail_report["blast_radius"]["ownership_violations"],
        json!(["src/cli/outside.rs"])
    );

    // Coordinator checking `member: "fenced-builder"` after a commit also enforces the fence.
    git_run(&fenced_wt, &["add", "."]);
    git_run(&fenced_wt, &["commit", "-q", "-m", "out-of-fence commit"]);
    let fail_coord = mcp_call(
        &client,
        &mcp_url,
        &coord_token,
        "run_check",
        json!({ "member": "fenced-builder", "run_jigs": false }),
    )
    .await;
    assert_eq!(fail_coord["result"]["isError"], false);
    assert_eq!(
        fail_coord["result"]["structuredContent"]["status"],
        "code_failure"
    );
    assert_eq!(
        fail_coord["result"]["structuredContent"]["blast_radius"]["ownership_violations"],
        json!(["src/cli/outside.rs"])
    );

    // 6. (c) Empty `owned_paths` remains unfenced: editing `src/cli/outside.rs` passes cleanly.
    fs::write(
        unfenced_wt.join("src/cli/outside.rs"),
        "pub fn outside_helper() -> usize { 77 }\n",
    )
    .expect("edit file in unfenced worktree");
    let unfenced_res = mcp_call(
        &client,
        &mcp_url,
        &unfenced_token,
        "run_check",
        json!({ "base_sha": base_sha, "run_jigs": false }),
    )
    .await;
    assert_eq!(unfenced_res["result"]["isError"], false);
    let unfenced_report = &unfenced_res["result"]["structuredContent"];
    assert_eq!(
        unfenced_report["status"], "pass",
        "unfenced worker edit must pass run_check: {unfenced_report}"
    );
    assert_eq!(
        unfenced_report["blast_radius"]["ownership_violations"],
        json!([])
    );

    broker.prune_run_worktrees();
    server.abort();
}

#[tokio::test]
async fn b1_fenced_worker_cannot_bypass_owned_paths_via_member_param() {
    let tmp = TempDir::new().expect("tempdir");
    let repo_dir = tmp.path().join("repo");
    let run_dir = tmp.path().join("run");
    let _base_sha = init_clean_repo(&repo_dir);

    let (broker, coord_token) =
        SwarmBroker::open_with_models_config(repo_dir, run_dir, ModelsConfig::default())
            .expect("open broker");
    let broker = Arc::new(broker);
    let app = build_mcp_router(Arc::clone(&broker));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local addr");
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let mcp_url = format!("http://{addr}/mcp");
    let client = reqwest::Client::new();

    let add_fenced = mcp_call(
        &client,
        &mcp_url,
        &coord_token,
        "swarm",
        json!({
            "action": "add",
            "name": "fenced-b1",
            "role": "builder",
            "workspace": "share",
            "brief": "Only edit src/core/**",
            "owned_paths": ["src/core/**"]
        }),
    )
    .await;
    assert_eq!(add_fenced["result"]["isError"], false);
    let fenced_token = member_token(&broker, "fenced-b1");
    let fenced_wt = std::path::PathBuf::from(
        add_fenced["result"]["structuredContent"]["workspace_path"]
            .as_str()
            .expect("fenced workspace"),
    );

    let add_reviewer = mcp_call(
        &client,
        &mcp_url,
        &coord_token,
        "swarm",
        json!({
            "action": "add",
            "name": "rev-b1",
            "role": "reviewer",
            "brief": "Review fenced-b1"
        }),
    )
    .await;
    assert_eq!(add_reviewer["result"]["isError"], false);
    let reviewer_token = member_token(&broker, "rev-b1");

    let add_seam = mcp_call(
        &client,
        &mcp_url,
        &coord_token,
        "swarm",
        json!({
            "action": "add",
            "name": "seam-b1",
            "role": "seam-reviewer",
            "brief": "Seam audit fenced-b1"
        }),
    )
    .await;
    assert_eq!(add_seam["result"]["isError"], false);
    let seam_token = member_token(&broker, "seam-b1");

    // Fenced worker edits an out-of-fence file.
    fs::write(
        fenced_wt.join("src/cli/outside.rs"),
        "pub fn outside_helper() -> usize { 1234 }\n",
    )
    .expect("edit out-of-fence");

    // Attempted fence bypass: fenced worker calls run_check targeting coordinator -> MUST be denied.
    let bypass = mcp_call(
        &client,
        &mcp_url,
        &fenced_token,
        "run_check",
        json!({ "member": "coordinator", "run_jigs": false }),
    )
    .await;
    assert_eq!(
        bypass["result"]["isError"], true,
        "fenced worker must NOT be permitted to call run_check with member=coordinator: {bypass}"
    );
    assert!(
        bypass["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("")
            .contains("permission denied"),
        "expected permission denied error, got {bypass}"
    );

    // Self-check still fails with OwnershipViolation.
    let self_check = mcp_call(
        &client,
        &mcp_url,
        &fenced_token,
        "run_check",
        json!({ "run_jigs": false }),
    )
    .await;
    assert_eq!(self_check["result"]["isError"], false);
    assert_eq!(
        self_check["result"]["structuredContent"]["status"],
        "code_failure"
    );
    assert_eq!(
        self_check["result"]["structuredContent"]["blast_radius"]["ownership_violations"],
        json!(["src/cli/outside.rs"])
    );

    // Coordinator, Reviewer, and SeamReviewer are all authorized to inspect fenced-b1.
    for (label, tok) in [
        ("coordinator", &coord_token),
        ("reviewer", &reviewer_token),
        ("seam-reviewer", &seam_token),
    ] {
        let res = mcp_call(
            &client,
            &mcp_url,
            tok,
            "run_check",
            json!({ "member": "fenced-b1", "run_jigs": false }),
        )
        .await;
        assert_eq!(
            res["result"]["isError"], false,
            "{label} must be permitted to run_check for another member: {res}"
        );
        assert_eq!(res["result"]["structuredContent"]["status"], "code_failure");
        assert_eq!(
            res["result"]["structuredContent"]["blast_radius"]["ownership_violations"],
            json!(["src/cli/outside.rs"])
        );
    }

    broker.prune_run_worktrees();
    server.abort();
}

#[test]
fn b2_git_option_injection_in_base_sha_fails_closed_without_creating_files() {
    let tmp = TempDir::new().expect("tempdir");
    let repo_dir = tmp.path().join("repo");
    let _base_sha = init_clean_repo(&repo_dir);

    let pwned_path = tmp.path().join("injected_pwned.txt");
    let precious_path = tmp.path().join("precious.txt");
    fs::write(&precious_path, "do-not-truncate").expect("write precious");

    let inject_create = format!("--output={}", pwned_path.display());
    let inject_truncate = format!("--output={}", precious_path.display());

    // changed_files_since rejects option-injected base_sha and never creates/truncates files.
    let err_create = changed_files_since(&repo_dir, &inject_create);
    assert!(
        matches!(err_create, Err(GitError::InvalidRevision { .. })),
        "expected InvalidRevision for --output injection, got {err_create:?}"
    );
    assert!(
        !pwned_path.exists(),
        "option injection must NEVER create target file"
    );

    let err_truncate = changed_files_since(&repo_dir, &inject_truncate);
    assert!(matches!(
        err_truncate,
        Err(GitError::InvalidRevision { .. })
    ));
    assert_eq!(
        fs::read_to_string(&precious_path).expect("read precious"),
        "do-not-truncate",
        "option injection must NEVER truncate existing file"
    );

    // read_file_at_rev rejects injected rev and unsafe rel_path values.
    assert!(read_file_at_rev(&repo_dir, &inject_create, "src/core/inside.rs").is_none());
    assert!(!pwned_path.exists());
    assert!(read_file_at_rev(&repo_dir, "HEAD", "-evil").is_none());
    assert!(read_file_at_rev(&repo_dir, "HEAD", "../precious.txt").is_none());
    assert!(read_file_at_rev(&repo_dir, "HEAD", "/etc/passwd").is_none());

    // run_check_suite with injected base_sha fails closed with MissingTool (exit 2) without creating target file.
    let packs = PacksLoader::new(tmp.path().join("missing-packs"));
    let report = run_check_suite(
        &repo_dir,
        &ProjectConfig::default(),
        &packs,
        Some(&inject_create),
        &[],
        false,
    );
    assert_eq!(
        report.status,
        CheckStatus::MissingTool,
        "invalid/injected base_sha must fail closed with MissingTool, got {report:?}"
    );
    assert!(
        report.jig_steps.iter().any(|s| s.name == "git-base"
            && s.status == CheckStatus::MissingTool
            && s.exit_code == 2),
        "expected git-base MissingTool step, got {:?}",
        report.jig_steps
    );
    assert!(
        !pwned_path.exists(),
        "run_check_suite must NEVER allow git --output file creation"
    );

    // CLI `swarm-runner check --base=--output=... --static-only` must exit with code 2 and never create file.
    let cli_out = Command::new(env!("CARGO_BIN_EXE_swarm-runner"))
        .args([
            "check",
            "--target",
            repo_dir.to_str().expect("repo path utf-8"),
            &format!("--base={inject_create}"),
            "--static-only",
            "--json",
        ])
        .output()
        .expect("run swarm-runner check CLI");
    assert_eq!(
        cli_out.status.code(),
        Some(2),
        "CLI check with injected --base must exit with code 2; stdout={} stderr={}",
        String::from_utf8_lossy(&cli_out.stdout),
        String::from_utf8_lossy(&cli_out.stderr)
    );
    assert!(!pwned_path.exists());
}

#[test]
fn b3_dead_exports_allows_same_file_referenced_types_but_flags_truly_dead() {
    let before = vec![SourceFile {
        path: "src/core/model.rs".to_owned(),
        content: "// empty before\n".to_owned(),
    }];
    let after = vec![SourceFile {
        path: "src/core/model.rs".to_owned(),
        content: "\
/// Doc mention of TrulyDead must not count as a reference.
pub struct Inner {
    pub id: u32,
}

pub struct Outer {
    pub inner: Inner,
}

pub struct TrulyDead;

#[cfg(test)]
mod tests {
    use super::TrulyDead;
    #[test]
    fn test_only_ref() {
        let _ = TrulyDead;
    }
}
"
        .to_owned(),
    }];
    let mut all_after = after.clone();
    all_after.push(SourceFile {
        path: "src/adapters/use_model.rs".to_owned(),
        content: "use crate::core::model::Outer;\npub fn take(_o: Outer) {}\n".to_owned(),
    });

    let changed = vec!["src/core/model.rs".to_owned()];
    let (findings, new_syms, unwired) = check_dead_exports(&before, &after, &changed, &all_after);

    assert!(new_syms.contains(&"Outer".to_owned()));
    assert!(new_syms.contains(&"Inner".to_owned()));
    assert!(new_syms.contains(&"TrulyDead".to_owned()));

    assert!(
        !unwired.contains(&"Outer".to_owned()),
        "wired Outer must not be flagged: {unwired:?}"
    );
    assert!(
        !unwired.contains(&"Inner".to_owned()),
        "same-file field type Inner used by Outer must not be flagged: {unwired:?}"
    );
    assert_eq!(
        unwired,
        vec!["TrulyDead".to_owned()],
        "standalone TrulyDead must still be flagged as dead: {findings:?}"
    );
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0].kind, FindingKind::DeadExport);
    assert!(findings[0].message.contains("TrulyDead"));
}

#[tokio::test]
async fn b4_fenced_worker_spawned_after_merge_uses_per_worker_base_sha() {
    let tmp = TempDir::new().expect("tempdir");
    let repo_dir = tmp.path().join("repo");
    let run_dir = tmp.path().join("run");
    let _initial_sha = init_clean_repo(&repo_dir);

    let (broker, coord_token) =
        SwarmBroker::open_with_models_config(repo_dir.clone(), run_dir, ModelsConfig::default())
            .expect("open broker");
    let broker = Arc::new(broker);
    let app = build_mcp_router(Arc::clone(&broker));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local addr");
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let mcp_url = format!("http://{addr}/mcp");
    let client = reqwest::Client::new();

    // Commit a new out-of-fence file on `main` AFTER opening the broker (simulating a Phase 2 merge).
    fs::write(
        repo_dir.join("src/cli/merged_after_open.rs"),
        "pub fn merged_feature() -> usize { 7 }\n",
    )
    .expect("write merged file");
    git_run(&repo_dir, &["add", "."]);
    git_run(&repo_dir, &["commit", "-q", "-m", "post-open merge"]);

    // Now spawn a fenced fix-up worker whose fence only covers `src/core/**`.
    let add_worker = mcp_call(
        &client,
        &mcp_url,
        &coord_token,
        "swarm",
        json!({
            "action": "add",
            "name": "post-merge-builder",
            "role": "builder",
            "workspace": "share",
            "brief": "Fix-up inside src/core/**",
            "owned_paths": ["src/core/**"]
        }),
    )
    .await;
    assert_eq!(add_worker["result"]["isError"], false);
    let worker_token = member_token(&broker, "post-merge-builder");
    let worker_wt = std::path::PathBuf::from(
        add_worker["result"]["structuredContent"]["workspace_path"]
            .as_str()
            .expect("worker workspace"),
    );

    // Worker edits ONLY an in-fence file and commits it.
    fs::write(
        worker_wt.join("src/core/inside.rs"),
        "pub fn inside_helper() -> usize { 100 }\n",
    )
    .expect("edit in-fence file");
    git_run(&worker_wt, &["add", "."]);
    git_run(&worker_wt, &["commit", "-q", "-m", "in-fence fix"]);

    // Calling run_check without explicit base_sha MUST use per-worker spawn base_sha and PASS
    // (must NOT flag `src/cli/merged_after_open.rs` from before the worker was spawned!).
    let res = mcp_call(
        &client,
        &mcp_url,
        &worker_token,
        "run_check",
        json!({ "run_jigs": false }),
    )
    .await;
    assert_eq!(res["result"]["isError"], false);
    let report = &res["result"]["structuredContent"];
    assert_eq!(
        report["status"], "pass",
        "post-merge fenced worker with only in-fence edits must pass: {report}"
    );
    assert_eq!(report["blast_radius"]["ownership_violations"], json!([]));
    assert_eq!(report["blast_radius"]["files_changed"], json!(1));

    broker.prune_run_worktrees();
    server.abort();
}

#[tokio::test]
async fn b2b_fenced_worker_cannot_bypass_fence_with_head_or_invalid_base_sha() {
    let tmp = TempDir::new().expect("tempdir");
    let repo_dir = tmp.path().join("repo");
    let run_dir = tmp.path().join("run");
    let _initial_sha = init_clean_repo(&repo_dir);

    let (broker, coord_token) =
        SwarmBroker::open_with_models_config(repo_dir, run_dir, ModelsConfig::default())
            .expect("open broker");
    let broker = Arc::new(broker);
    let app = build_mcp_router(Arc::clone(&broker));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local addr");
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let mcp_url = format!("http://{addr}/mcp");
    let client = reqwest::Client::new();

    let add_worker = mcp_call(
        &client,
        &mcp_url,
        &coord_token,
        "swarm",
        json!({
            "action": "add",
            "name": "fenced-b2b",
            "role": "builder",
            "workspace": "share",
            "brief": "Only edit src/core/**",
            "owned_paths": ["src/core/**"]
        }),
    )
    .await;
    assert_eq!(add_worker["result"]["isError"], false);
    let worker_token = member_token(&broker, "fenced-b2b");
    let worker_wt = std::path::PathBuf::from(
        add_worker["result"]["structuredContent"]["workspace_path"]
            .as_str()
            .expect("worker workspace"),
    );

    // Worker edits an out-of-fence file and commits it so `git diff HEAD` is empty.
    fs::write(
        worker_wt.join("src/cli/outside.rs"),
        "pub fn outside_helper() -> usize { 4242 }\n",
    )
    .expect("edit out-of-fence");
    git_run(&worker_wt, &["add", "."]);
    git_run(&worker_wt, &["commit", "-q", "-m", "out-of-fence commit"]);

    // Attempted self-bypass 1: calling `run_check{base_sha: "HEAD"}` MUST STILL fail with OwnershipViolation.
    let head_res = mcp_call(
        &client,
        &mcp_url,
        &worker_token,
        "run_check",
        json!({ "base_sha": "HEAD", "run_jigs": false }),
    )
    .await;
    assert_eq!(head_res["result"]["isError"], false);
    let head_report = &head_res["result"]["structuredContent"];
    assert_eq!(
        head_report["status"], "code_failure",
        "base_sha=HEAD must not bypass owned_paths fence: {head_report}"
    );
    assert!(
        head_report["static_findings"]
            .as_array()
            .expect("static_findings")
            .iter()
            .any(|f| f["kind"] == "ownership_violation" && f["path"] == "src/cli/outside.rs"),
        "expected OwnershipViolation even with base_sha=HEAD, got {head_report}"
    );
    assert_eq!(
        head_report["blast_radius"]["ownership_violations"],
        json!(["src/cli/outside.rs"])
    );

    // Attempted self-bypass 2: calling `run_check{base_sha: "nope"}` MUST fail closed with MissingTool (never pass!).
    let nope_res = mcp_call(
        &client,
        &mcp_url,
        &worker_token,
        "run_check",
        json!({ "base_sha": "nope", "run_jigs": false }),
    )
    .await;
    assert_eq!(nope_res["result"]["isError"], false);
    let nope_report = &nope_res["result"]["structuredContent"];
    assert_eq!(
        nope_report["status"], "missing_tool",
        "invalid base_sha=nope must fail closed with missing_tool, got {nope_report}"
    );
    assert_eq!(
        nope_report["blast_radius"]["ownership_violations"],
        json!(["src/cli/outside.rs"])
    );

    broker.prune_run_worktrees();
    server.abort();
}

/// Worker tokens are never returned over MCP; tests read them from the broker.
fn member_token(broker: &SwarmBroker, name: &str) -> String {
    broker
        .list_members_with_tokens()
        .expect("members")
        .into_iter()
        .find(|(m, _)| m.name.as_str() == name)
        .map(|(_, token)| token)
        .expect("member token")
}
