//! Argument building and per-turn sandbox policy: prompts never on argv, blind turns leave no
//! transcript and read none, read-only shells without an OS sandbox are denied.

use swarm_core::ports::DriverKind;
use swarm_core::types::SandboxMode;
use swarm_drivers::acp::AcpProtocol;
use swarm_drivers::pool::WireProtocol;
use swarm_drivers::stream::turn_policy;
use swarm_drivers::{claude_cli, codex_cli, pi_rpc};

use crate::support::{R, Scene};

const PROMPT: &str = "secret prompt text";

#[test]
fn claude_args_keep_the_prompt_off_argv_and_lock_down_blind_and_read_only_turns() -> R {
    let scene = Scene::new()?;
    let mut req = scene.request(DriverKind::ClaudeCli, "claude", PROMPT)?;
    let args = claude_cli::build_args(&req);
    assert!(!args.iter().any(|a| a.contains(PROMPT)), "{args:?}");
    assert!(!args.contains(&"--no-session-persistence".to_owned()));
    assert!(
        args.windows(4).any(|w| w
            == [
                "--setting-sources",
                "project,local",
                "--settings",
                r#"{"autoMemoryEnabled":false}"#
            ]),
        "{args:?}"
    );

    req.sandbox.read_only = true;
    let off = claude_cli::build_args(&req);
    assert!(
        off.contains(&"Bash,Write,Edit,MultiEdit,NotebookEdit".to_owned()),
        "{off:?}"
    );
    req.sandbox.mode = SandboxMode::Enforced;
    let enforced = claude_cli::build_args(&req);
    assert!(
        enforced.contains(&"Write,Edit,MultiEdit,NotebookEdit".to_owned()),
        "{enforced:?}"
    );

    req.blinded = true;
    req.session_id = Some("leaked-sess".to_owned());
    let blind = claude_cli::build_args(&req);
    assert!(
        blind.contains(&"--no-session-persistence".to_owned()),
        "{blind:?}"
    );
    assert!(blind.contains(&"Read,Glob,Grep".to_owned()), "{blind:?}");
    assert!(
        !blind.contains(&"--resume".to_owned()),
        "blind claude turn must never pass --resume: {blind:?}"
    );
    assert!(
        !blind.contains(&"leaked-sess".to_owned()),
        "blind claude turn must never leak session id: {blind:?}"
    );
    Ok(())
}

#[test]
fn codex_args_read_the_prompt_from_stdin_after_the_resumed_session() -> R {
    let scene = Scene::new()?;
    let mut req = scene.request(DriverKind::CodexCli, "codex", PROMPT)?;
    let args = codex_cli::build_args(&req, &[]);
    assert!(!args.iter().any(|a| a.contains(PROMPT)), "{args:?}");
    assert_eq!(args.last().map(String::as_str), Some("-"));
    req.session_id = Some("thread-9".to_owned());
    let resumed = codex_cli::build_args(&req, &[]);
    assert!(resumed.ends_with(&[
        "resume".to_owned(),
        "--".to_owned(),
        "thread-9".to_owned(),
        "-".to_owned()
    ]));
    let off = |args: &[String], what: &str| args.windows(2).any(|w| w == ["--disable", what]);
    assert!(resumed.contains(&"--ignore-user-config".to_owned()));
    assert!(off(&resumed, "apps") && !off(&resumed, "shell_tool"));

    req.blinded = true;
    let blind = codex_cli::build_args(&req, &[]);
    assert!(off(&blind, "shell_tool") && off(&blind, "unified_exec") && off(&blind, "apps"));
    assert!(blind.contains(&"agents.enabled=false".to_owned()));
    assert!(blind.contains(&"--ephemeral".to_owned()) && !blind.contains(&"resume".to_owned()));
    Ok(())
}

#[test]
fn codex_turn_policy_adds_no_generic_session_writes() -> R {
    let scene = Scene::new()?;
    let req = scene.request(DriverKind::CodexCli, "codex", PROMPT)?;
    assert_eq!(
        turn_policy(&req).writable_session_dirs,
        Vec::<String>::new()
    );
    Ok(())
}

#[test]
fn pi_blind_turns_run_without_session_mcp_skills_or_prompt_templates() -> R {
    let scene = Scene::new()?;
    let mut req = scene.request(DriverKind::PiRpc, "pi", PROMPT)?;
    let open = pi_rpc::build_args(&req);
    for flag in [
        "--no-session",
        "--no-mcp",
        "--no-skills",
        "--no-prompt-templates",
    ] {
        assert!(
            !open.contains(&flag.to_owned()),
            "open had {flag}: {open:?}"
        );
    }
    req.blinded = true;
    req.session_id = Some("leaked-sess".to_owned());
    let blind = pi_rpc::build_args(&req);
    for flag in [
        "--no-session",
        "--no-mcp",
        "--no-skills",
        "--no-prompt-templates",
    ] {
        assert!(
            blind.contains(&flag.to_owned()),
            "blind missing {flag}: {blind:?}"
        );
    }
    assert!(
        !blind.contains(&"--session".to_owned()),
        "blind pi turn must never pass --session: {blind:?}"
    );
    assert!(
        !blind.contains(&"leaked-sess".to_owned()),
        "blind pi turn must never leak session id: {blind:?}"
    );
    Ok(())
}

#[test]
fn acp_blind_command_disables_default_customizations_without_duplicating() -> R {
    let scene = Scene::new()?;
    let flag = "--include-default-customizations=false";
    let mut req = scene.request(DriverKind::Acp, "agy", PROMPT)?;
    req.command = None;
    let (prog, open_args) = AcpProtocol.command(&req)?;
    assert_eq!(prog, "agy");
    assert!(!open_args.contains(&flag.to_owned()), "{open_args:?}");

    req.blinded = true;
    let (_, blind_args) = AcpProtocol.command(&req)?;
    assert_eq!(
        blind_args.iter().filter(|a| a.as_str() == flag).count(),
        1,
        "{blind_args:?}"
    );

    req.command = Some(vec!["agy".to_owned(), "acp".to_owned(), flag.to_owned()]);
    let (_, dedup_args) = AcpProtocol.command(&req)?;
    assert_eq!(
        dedup_args.iter().filter(|a| a.as_str() == flag).count(),
        1,
        "{dedup_args:?}"
    );
    Ok(())
}

#[test]
fn blind_turns_cannot_read_transcripts_and_others_may_write_their_own() -> R {
    let Some(home) = swarm_sandbox::platform::user_home_dir() else {
        return Ok(());
    };
    let scene = Scene::new()?;
    let home = |rel: &str| home.join(rel).to_string_lossy().into_owned();
    let stores = [
        ".claude/projects",
        ".claude/sessions",
        ".claude/debug",
        ".claude/todos",
        ".claude/history.jsonl",
        ".claude/file-history",
        ".claude/plans",
        ".claude/shell-snapshots",
        ".claude/session-env",
        ".claude/tasks",
        ".claude/paste-cache",
        ".claude/memory",
        ".codex/sessions",
        ".codex/archived_sessions",
        ".codex/log",
        ".codex/history.jsonl",
        ".codex/shell_snapshots",
        ".pi/agent/sessions",
    ]
    .map(home);

    let mut req = scene.request(DriverKind::ClaudeCli, "claude", PROMPT)?;
    req.sandbox.read_only = true;
    let open = turn_policy(&req);
    assert_eq!(open.denied_read_paths, Vec::<String>::new());
    assert!(
        open.writable_session_dirs
            .contains(&home(".claude/projects"))
    );
    assert!(
        !open
            .writable_session_dirs
            .contains(&home(".codex/sessions"))
    );

    req.blinded = true;
    let blind = turn_policy(&req);
    assert_eq!(blind.writable_session_dirs, Vec::<String>::new());
    for store in &stores {
        assert!(
            blind.denied_read_paths.contains(store),
            "{store} in {blind:?}"
        );
    }
    Ok(())
}

#[test]
fn pi_turns_blind_or_not_may_write_pis_config_lock_dirs_only() -> R {
    let Some(home) = swarm_sandbox::platform::user_home_dir() else {
        return Ok(());
    };
    let scene = Scene::new()?;
    let pi_agent = home.join(".pi/agent");
    let lock = |name: &str| pi_agent.join(name).to_string_lossy().into_owned();
    let home = |rel: &str| home.join(rel).to_string_lossy().into_owned();
    let mut req = scene.request(DriverKind::PiRpc, "pi", PROMPT)?;
    req.blinded = true;
    let blind = turn_policy(&req);
    assert!(
        blind
            .writable_session_dirs
            .contains(&lock("auth.json.lock"))
    );
    assert!(
        blind
            .writable_session_dirs
            .contains(&lock("trust.json.lock"))
    );
    assert!(
        !blind
            .writable_session_dirs
            .contains(&home(".pi/agent/sessions"))
    );
    assert!(!blind.writable_session_dirs.contains(&home(".pi/agent")));
    assert!(
        blind
            .denied_read_paths
            .contains(&home(".pi/agent/sessions"))
    );
    Ok(())
}

#[test]
fn pi_lock_dirs_resolve_pi_coding_agent_dir_with_home_fallback() -> R {
    let Some(home) = swarm_sandbox::platform::user_home_dir() else {
        return Ok(());
    };
    let scene = Scene::new()?;
    let custom = scene.base.join("custom-pi-agent");
    let custom_str = crate::support::path_str(&custom)?;
    let lock_files = [
        "auth.json.lock",
        "trust.json.lock",
        "settings.json.lock",
        "models-store.json.lock",
    ];
    let default_dir = home.join(".pi/agent");

    for blinded in [false, true] {
        let mut req = scene.request(DriverKind::PiRpc, "pi", PROMPT)?;
        req.blinded = blinded;
        req.env.insert(
            "PI_CODING_AGENT_DIR".to_owned(),
            format!("  {custom_str}  "),
        );
        let policy = turn_policy(&req);
        for name in lock_files {
            let expected = custom.join(name).to_string_lossy().into_owned();
            let default_lock = default_dir.join(name).to_string_lossy().into_owned();
            assert!(
                policy.writable_session_dirs.contains(&expected),
                "blinded={blinded}: missing {expected} in {policy:?}"
            );
            assert!(
                !policy.writable_session_dirs.contains(&default_lock),
                "blinded={blinded}: unexpected {default_lock} in {policy:?}"
            );
        }
        assert!(
            !policy.writable_session_dirs.contains(&custom_str),
            "blinded={blinded}: agent dir itself must stay unwritable: {policy:?}"
        );
    }

    for blank in ["", "   "] {
        let mut req = scene.request(DriverKind::PiRpc, "pi", PROMPT)?;
        req.blinded = true;
        req.env
            .insert("PI_CODING_AGENT_DIR".to_owned(), blank.to_owned());
        let policy = turn_policy(&req);
        for name in lock_files {
            let expected = default_dir.join(name).to_string_lossy().into_owned();
            assert!(
                policy.writable_session_dirs.contains(&expected),
                "blank={blank:?}: missing {expected} in {policy:?}"
            );
        }
        assert_eq!(policy.writable_session_dirs.len(), lock_files.len());
    }

    let mut claude_req = scene.request(DriverKind::ClaudeCli, "claude", PROMPT)?;
    claude_req.blinded = true;
    claude_req
        .env
        .insert("PI_CODING_AGENT_DIR".to_owned(), custom_str);
    assert_eq!(
        turn_policy(&claude_req).writable_session_dirs,
        Vec::<String>::new()
    );
    Ok(())
}

#[test]
fn acp_turns_write_their_session_stores_and_blind_turns_read_none() -> R {
    let Some(home) = swarm_sandbox::platform::user_home_dir() else {
        return Ok(());
    };
    let scene = Scene::new()?;
    let home = |rel: &str| home.join(rel).to_string_lossy().into_owned();
    let mut req = scene.request(DriverKind::Acp, "antigravity", PROMPT)?;
    let open = turn_policy(&req);
    for rel in [
        "conversations",
        "brain",
        "log",
        "annotations",
        "crashes",
        "cache",
    ] {
        let dir = home(&format!(".gemini/antigravity-cli/{rel}"));
        assert!(
            open.writable_session_dirs.contains(&dir),
            "{dir} in {open:?}"
        );
    }
    for rel in ["bin", "settings.json"] {
        let dir = home(&format!(".gemini/antigravity-cli/{rel}"));
        assert!(
            !open.writable_session_dirs.contains(&dir),
            "{dir} in {open:?}"
        );
    }

    req.blinded = true;
    let blind = turn_policy(&req);
    assert_eq!(blind.writable_session_dirs, Vec::<String>::new());
    for rel in [
        "conversations",
        "brain",
        "annotations",
        "implicit",
        "log",
        "cli.log",
        "crashes",
        "conversation_summaries.db",
        "conversation_summaries.db-wal",
        "conversation_summaries.db-shm",
        "jetbox_summaries_proto.pb",
        "cache/conversation_metadata.json",
        "cache/last_conversations.json",
        "mcp",
        "settings.json",
        "daemon",
        "presence",
    ] {
        let store = home(&format!(".gemini/antigravity-cli/{rel}"));
        assert!(
            blind.denied_read_paths.contains(&store),
            "{store} in {blind:?}"
        );
    }
    for untouched in ["cache", "cache/acp-auth-state.json"] {
        let path = home(&format!(".gemini/antigravity-cli/{untouched}"));
        assert!(
            !blind.denied_read_paths.contains(&path),
            "{path} must remain readable for ACP auth: {blind:?}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn agent_lines_are_capped_at_one_mebibyte() -> R {
    use swarm_drivers::stream::{LineReader, MAX_LINE_BYTES};
    let mut raw = vec![b'x'; MAX_LINE_BYTES * 3];
    raw.extend_from_slice(b"\nnext\r\ntail");
    let mut lines = LineReader::new(raw.as_slice());
    let huge = lines.next_line().await?.ok_or("no first line")?;
    assert_eq!(huge.len(), MAX_LINE_BYTES);
    assert_eq!(lines.next_line().await?.as_deref(), Some("next"));
    assert_eq!(lines.next_line().await?.as_deref(), Some("tail"));
    assert_eq!(lines.next_line().await?, None);
    Ok(())
}
