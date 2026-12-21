//! Tests for read-only export-confined `search_export` and `list_export_files` MCP tools.

use std::fs;
use std::path::Path;

use serde_json::{Value, json};
use swarm_core::ids::{MemberName, RunId};
use swarm_core::types::{MemberRecord, MemberState, RoleId, VerifierLens};
use swarm_store::{MemberSessionRow, RunStore};

use crate::mcp_export_search::{
    LIST_EXPORT_FILES, MAX_FILE_BYTES, MAX_OUTPUT_BYTES, SEARCH_EXPORT, list_export_files,
    search_export,
};
use crate::mcp_http::post_json;
use crate::mcp_server::{AgentMcpServer, allowed_tools};

type Res<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn member_record(
    name: &str,
    role: RoleId,
    lens: Option<VerifierLens>,
    blinded: bool,
    worktree: Option<&Path>,
) -> Res<MemberRecord> {
    Ok(MemberRecord {
        name: MemberName::parse(name)?,
        role,
        lens,
        blinded,
        ticket_id: None,
        provider: "anthropic".to_owned(),
        model: "claude-sonnet".to_owned(),
        worktree_path: worktree.map(|p| p.to_string_lossy().into_owned()),
        state: MemberState::Waiting,
        session_id: None,
        turns_used: 0,
        current_turn_started_at: None,
        last_activity_at: None,
    })
}

async fn rpc(url: &str, token: &str, method: &str, params: Value) -> Res<(u16, Value)> {
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
    let (status, text) = post_json(url, token, &body.to_string()).await?;
    let value = if text.trim().is_empty() {
        Value::Null
    } else {
        serde_json::from_str(&text)?
    };
    Ok((status, value))
}

async fn call_text(url: &str, token: &str, tool: &str, arguments: Value) -> Res<String> {
    let (_, reply) = rpc(
        url,
        token,
        "tools/call",
        json!({"name": tool, "arguments": arguments}),
    )
    .await?;
    assert!(reply["error"].is_null(), "unexpected RPC error: {reply}");
    Ok(reply["result"]["content"][0]["text"]
        .as_str()
        .ok_or_else(|| format!("missing text content: {reply}"))?
        .to_owned())
}

fn write_file(root: &Path, rel: &str, content: &[u8]) -> Res<()> {
    let full = root.join(rel);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(full, content)?;
    Ok(())
}

fn assert_err_code(res: &Result<String, (i64, String)>, code: i64, ctx: &str) {
    assert!(
        matches!(res, Err((c, _)) if *c == code),
        "expected error {code} for {ctx}, got {res:?}"
    );
}

async fn start_judge_server(tmp: &Path, export: &Path) -> Res<(AgentMcpServer, MemberRecord)> {
    let store = RunStore::open(tmp.join("run.db")).await?;
    let judge = member_record(
        "judge-1",
        RoleId::Verifier,
        Some(VerifierLens::BlindJudge),
        true,
        Some(export),
    )?;
    let lens_judge = member_record(
        "judge-2",
        RoleId::Verifier,
        Some(VerifierLens::BlindJudge),
        false,
        Some(export),
    )?;
    for (rec, tok) in [(&judge, "tok-j1"), (&lens_judge, "tok-j2")] {
        store
            .upsert_member(&MemberSessionRow {
                record: rec.clone(),
                auth_token: tok.to_owned(),
                session_cost_usd: 0.0,
            })
            .await?;
    }
    let server = AgentMcpServer::start(
        RunId::parse("run-exp")?,
        store,
        &tmp.join("mcp"),
        vec!["/bin/false".to_owned()],
    )
    .await?;
    Ok((server, judge))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn happy_path_search_and_list_and_non_submission() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let export = tmp.path().join("export");
    write_file(
        &export,
        "src/b.rs",
        b"fn beta() {}\nlet exact = \"alpha|beta\";\n",
    )?;
    write_file(&export, "src/a.rs", b"fn Alpha() {}\nfn gamma() {}\n")?;
    write_file(&export, "docs/guide.md", b"# alpha guide\n")?;

    let (server, judge) = start_judge_server(tmp.path(), &export).await?;
    let url = server.url();

    for tok in ["tok-j1", "tok-j2"] {
        let (_, listed) = rpc(&url, tok, "tools/list", json!({})).await?;
        let names: Vec<&str> = listed["result"]["tools"]
            .as_array()
            .ok_or("tools missing")?
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert_eq!(
            names,
            vec!["submit_blind_findings", SEARCH_EXPORT, LIST_EXPORT_FILES]
        );
    }

    server.begin_turn(&judge.name);
    assert_eq!(
        call_text(&url, "tok-j1", LIST_EXPORT_FILES, json!({})).await?,
        "docs/guide.md\nsrc/a.rs\nsrc/b.rs"
    );
    assert_eq!(
        call_text(
            &url,
            "tok-j1",
            LIST_EXPORT_FILES,
            json!({"path": "src", "glob": "src/**/*.rs"})
        )
        .await?,
        "src/a.rs\nsrc/b.rs"
    );
    assert_eq!(
        call_text(
            &url,
            "tok-j1",
            SEARCH_EXPORT,
            json!({"query": "alpha|beta"})
        )
        .await?,
        "docs/guide.md:1: # alpha guide\nsrc/b.rs:1: fn beta() {}\nsrc/b.rs:2: let exact = \"alpha|beta\";"
    );
    assert_eq!(
        call_text(
            &url,
            "tok-j1",
            SEARCH_EXPORT,
            json!({"query": "alpha|beta", "literal": true})
        )
        .await?,
        "src/b.rs:2: let exact = \"alpha|beta\";"
    );
    assert_eq!(
        call_text(
            &url,
            "tok-j1",
            SEARCH_EXPORT,
            json!({"query": "alpha", "case_insensitive": true, "glob": "src/**/*.rs"})
        )
        .await?,
        "src/a.rs:1: fn Alpha() {}\nsrc/b.rs:2: let exact = \"alpha|beta\";"
    );
    assert_eq!(
        call_text(
            &url,
            "tok-j1",
            SEARCH_EXPORT,
            json!({"query": "gamma", "path": "src/a.rs"})
        )
        .await?,
        "src/a.rs:2: fn gamma() {}"
    );
    assert!(server.end_turn(&judge.name).is_none());

    server.begin_turn(&judge.name);
    let _ = call_text(&url, "tok-j1", LIST_EXPORT_FILES, json!({})).await?;
    let _ = call_text(
        &url,
        "tok-j1",
        "submit_blind_findings",
        json!({"findings": [], "reviewed_files": ["src/a.rs"]}),
    )
    .await?;
    assert!(server.end_turn(&judge.name).is_some());

    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn role_isolation_and_idle_turn_rejection() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let export = tmp.path().join("export");
    write_file(&export, "src/lib.rs", b"pub fn ok() {}\n")?;
    let store = RunStore::open(tmp.path().join("run.db")).await?;

    let non_blind = [
        ("coordinator", RoleId::Coordinator, None),
        ("spec-1", RoleId::SpecAuthor, None),
        ("build-1", RoleId::Builder, None),
        ("plan-rev", RoleId::Verifier, Some(VerifierLens::PlanReview)),
        ("spec-rev", RoleId::Verifier, Some(VerifierLens::SpecReview)),
        ("diff-rev", RoleId::Verifier, Some(VerifierLens::DiffReview)),
        ("audit-1", RoleId::Verifier, Some(VerifierLens::TraceAudit)),
    ];
    let mut rows = Vec::new();
    for (name, role, lens) in non_blind {
        let rec = member_record(name, role, lens, false, Some(&export))?;
        let tools = allowed_tools(&rec);
        assert!(!tools.contains(&SEARCH_EXPORT) && !tools.contains(&LIST_EXPORT_FILES));
        let tok = format!("tok-{name}");
        store
            .upsert_member(&MemberSessionRow {
                record: rec.clone(),
                auth_token: tok.clone(),
                session_cost_usd: 0.0,
            })
            .await?;
        rows.push((rec, tok));
    }
    let judge = member_record(
        "judge-1",
        RoleId::Verifier,
        Some(VerifierLens::BlindJudge),
        true,
        Some(&export),
    )?;
    store
        .upsert_member(&MemberSessionRow {
            record: judge,
            auth_token: "tok-judge".to_owned(),
            session_cost_usd: 0.0,
        })
        .await?;

    let server = AgentMcpServer::start(
        RunId::parse("run-iso")?,
        store,
        &tmp.path().join("mcp"),
        vec!["/bin/false".to_owned()],
    )
    .await?;
    let url = server.url();

    for (rec, tok) in &rows {
        server.begin_turn(&rec.name);
        for (tool, args) in [
            (SEARCH_EXPORT, json!({"query": "ok"})),
            (LIST_EXPORT_FILES, json!({})),
        ] {
            let p = json!({"name": tool, "arguments": args});
            let (_, reply) = rpc(&url, tok, "tools/call", p).await?;
            assert_eq!(reply["error"]["code"], -32601, "{} -> {tool}", rec.name);
        }
        assert!(server.end_turn(&rec.name).is_none());
    }

    for (tool, args) in [
        (SEARCH_EXPORT, json!({"query": "ok"})),
        (LIST_EXPORT_FILES, json!({})),
    ] {
        let p = json!({"name": tool, "arguments": args});
        let (_, reply) = rpc(&url, "tok-judge", "tools/call", p).await?;
        assert_eq!(reply["error"]["code"], -32600, "idle judge -> {tool}");
    }

    server.shutdown().await;
    Ok(())
}

#[test]
fn containment_and_input_validation() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let export = tmp.path().join("export");
    write_file(&export, "src/ok.rs", b"let ok = 1;\n")?;
    let root = export.to_string_lossy().into_owned();

    for wt in [None, Some(""), Some("  "), Some("/nonexistent/export/xyz")] {
        assert_err_code(
            &search_export(wt, &json!({"query": "ok"})),
            -32602,
            "bad wt",
        );
        assert_err_code(&list_export_files(wt, &json!({})), -32602, "bad wt list");
    }
    let file_wt = export.join("src/ok.rs").to_string_lossy().into_owned();
    assert_err_code(
        &list_export_files(Some(&file_wt), &json!({})),
        -32602,
        "file wt",
    );

    for args in [
        json!({}),
        json!({"query": ""}),
        json!({"query": "  \t\n"}),
        json!({"query": "|||"}),
        json!({"query": 42}),
    ] {
        assert_err_code(&search_export(Some(&root), &args), -32602, "bad query");
    }

    for bad_path in [
        "",
        "   ",
        "/etc/passwd",
        "../outside",
        "src/../../outside",
        "src\0/ok.rs",
        "C:\\Windows\\System32",
        "C:/foo/bar",
        "does/not/exist",
    ] {
        assert_err_code(
            &search_export(Some(&root), &json!({"query": "ok", "path": bad_path})),
            -32602,
            bad_path,
        );
        assert_err_code(
            &list_export_files(Some(&root), &json!({"path": bad_path})),
            -32602,
            bad_path,
        );
    }
    Ok(())
}

#[test]
fn skips_protected_binary_oversized_and_escaping_symlinks() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let outside = tmp.path().join("outside");
    let export = tmp.path().join("export");
    write_file(&outside, "secret.txt", b"TOP_SECRET_OUTSIDE\n")?;
    write_file(&export, "src/ok.rs", b"let ok = 1;\n")?;
    write_file(&export, ".git/config", b"TOP_SECRET_GIT\n")?;
    write_file(&export, ".GIT/HEAD", b"TOP_SECRET_GIT_UPPER\n")?;
    write_file(&export, ".swarm/state.json", b"TOP_SECRET_SWARM\n")?;
    write_file(&export, ".Swarm/meta.txt", b"TOP_SECRET_SWARM_MIXED\n")?;
    write_file(&export, ".swarm.toml", b"TOP_SECRET_TOML\n")?;
    write_file(&export, ".SWARM.TOML", b"TOP_SECRET_TOML_UPPER\n")?;
    write_file(&export, "bin/data.bin", b"TOP_SECRET_BIN\0payload")?;
    let oversized = vec![b'x'; usize::try_from(MAX_FILE_BYTES)? + 16];
    write_file(&export, "big/huge.txt", &oversized)?;

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(outside.join("secret.txt"), export.join("escape_file.txt"))?;
        std::os::unix::fs::symlink(&outside, export.join("escape_dir"))?;
        std::os::unix::fs::symlink(export.join(".git/config"), export.join("git_link.txt"))?;
    }

    let root = export.to_string_lossy().into_owned();

    #[cfg(unix)]
    for sym in ["escape_file.txt", "escape_dir", "escape_dir/secret.txt"] {
        assert_err_code(
            &search_export(Some(&root), &json!({"query": "SECRET", "path": sym})),
            -32602,
            sym,
        );
        assert_err_code(
            &list_export_files(Some(&root), &json!({"path": sym})),
            -32602,
            sym,
        );
    }

    let listed = list_export_files(Some(&root), &json!({})).map_err(|(_, m)| m)?;
    assert_eq!(listed, "src/ok.rs");

    let found =
        search_export(Some(&root), &json!({"query": "TOP_SECRET|xxxx"})).map_err(|(_, m)| m)?;
    assert!(found.is_empty(), "leaked skipped content: {found}");

    for skipped in [".git", ".swarm", ".swarm.toml"] {
        let out = search_export(
            Some(&root),
            &json!({"query": "TOP_SECRET", "path": skipped}),
        )
        .map_err(|(_, m)| m)?;
        assert!(out.is_empty(), "leaked {skipped}: {out}");
    }
    Ok(())
}

#[test]
fn bounded_output_caps_and_truncation_notes() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let export = tmp.path().join("export");
    for i in 0..520 {
        write_file(&export, &format!("dir/f{i:04}.txt"), b"match_here\n")?;
    }
    let root = export.to_string_lossy().into_owned();

    let default_list = list_export_files(Some(&root), &json!({})).map_err(|(_, m)| m)?;
    let lines: Vec<&str> = default_list.lines().collect();
    assert_eq!(lines.len(), 201);
    assert!(lines[200].contains("truncated"));

    let capped_list =
        list_export_files(Some(&root), &json!({"max_results": 999})).map_err(|(_, m)| m)?;
    let lines: Vec<&str> = capped_list.lines().collect();
    assert_eq!(lines.len(), 501);
    assert!(lines[500].contains("truncated"));
    assert!(capped_list.len() <= MAX_OUTPUT_BYTES);

    for (args, expected_lines) in [
        (json!({"query": "match_here", "max_results": 5}), 6),
        (json!({"query": "match_here"}), 101),
        (json!({"query": "match_here", "max_results": 999}), 251),
    ] {
        let out = search_export(Some(&root), &args).map_err(|(_, m)| m)?;
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), expected_lines, "{args}");
        assert!(lines[expected_lines - 1].contains("truncated"));
        assert!(out.len() <= MAX_OUTPUT_BYTES);
    }

    for bad in [json!(0), json!(-1), json!("10")] {
        assert_err_code(
            &search_export(
                Some(&root),
                &json!({"query": "match_here", "max_results": bad}),
            ),
            -32602,
            "bad max_results",
        );
    }

    let long_line = format!("NEEDLE {}\n", "a".repeat(500));
    write_file(&export, "big_matches.txt", long_line.repeat(240).as_bytes())?;
    let bounded = search_export(
        Some(&root),
        &json!({"query": "NEEDLE", "path": "big_matches.txt", "max_results": 250}),
    )
    .map_err(|(_, m)| m)?;
    assert!(bounded.len() <= MAX_OUTPUT_BYTES);
    assert!(
        bounded
            .lines()
            .last()
            .is_some_and(|l| l.contains("truncated"))
    );
    let first = bounded.lines().next().ok_or("empty bounded output")?;
    assert!(first.ends_with("...") && first.len() < 300, "{first}");

    Ok(())
}

#[cfg(unix)]
#[test]
fn in_root_dir_symlink_resolves_deterministically_to_real_dir() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let export = tmp.path().join("export");
    write_file(&export, "real_dir/item.rs", b"pub fn alpha() {}\n")?;
    std::os::unix::fs::symlink(export.join("real_dir"), export.join("aaa_alias"))?;
    let root = export.to_string_lossy().into_owned();
    let listed = list_export_files(Some(&root), &json!({})).map_err(|(_, m)| m)?;
    assert_eq!(listed, "real_dir/item.rs");
    Ok(())
}
