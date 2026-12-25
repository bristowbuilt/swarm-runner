use super::{Binding, Bundle, File, HubStore, Path, guard};
use fs4::fs_std::FileExt as _;
use serde_json::{Value, json};
use std::fs;
use swarm_core::scheduler::RunState;
use swarm_store::HubRepoEntry;
type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn policy() -> Value {
    json!({"policy_version":"v1","max_retries":1,"actions":[],"max_concurrent":5})
}
fn demand(home: &Path, path: &Path) -> TestResult<Value> {
    let meta = home.metadata()?;
    if !meta.is_dir() {
        return Err("resource mount must be a directory".into());
    }
    #[cfg(unix)]
    let identity = {
        use std::os::unix::fs::MetadataExt as _;
        (meta.dev(), meta.ino())
    };
    #[cfg(not(unix))]
    let identity = (0, 0);
    Ok(
        json!({"policy":policy(),"slots":{"provider":1,"xcode":1,"simulator":1},
        "paths":[path],"mount":home,"mount_identity":identity,"max_cost_usd":10.0,"large_build":false,"prerequisites":[]}),
    )
}
#[test]
fn demand_requires_mount_directory() -> TestResult {
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    let mount = home.join("mount");
    assert!(demand(&mount, home).is_err());
    fs::write(&mount, "")?;
    assert!(demand(&mount, home).is_err());
    fs::remove_file(&mount)?;
    fs::create_dir(&mount)?;
    let bundle: Bundle = serde_json::from_value(demand(&mount, home)?)?;
    assert_eq!(bundle.mount, mount);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let meta = mount.metadata()?;
        assert_eq!(bundle.mount_identity, (meta.dev(), meta.ino()));
    }
    #[cfg(not(unix))]
    assert_eq!(bundle.mount_identity, (0, 0));
    Ok(())
}
fn inventory(home: &Path, repos: Value) -> TestResult<Value> {
    let mut config = json!({"capacity":{"xcode":4,"simulator":4,"provider":4}});
    config["repos"] = repos;
    write(home, &config)?;
    Ok(config)
}
fn write(home: &Path, config: &Value) -> TestResult {
    fs::write(home.join("resources.json"), serde_json::to_vec(config)?)?;
    Ok(())
}
async fn claim(hub: &HubStore, repo: &str, path: &Path, base: &str) -> TestResult<Binding> {
    let entry: HubRepoEntry = serde_json::from_value(
        json!({"id":repo,"name":repo,"path":path,"default_base_branch":"main","github_enabled":false,"created_at_utc":"now"}),
    )?;
    hub.register_repo(&entry).await?;
    let b = Binding {
        claim_key: repo.into(),
        run_id: serde_json::from_value(json!(format!("run-{repo}")))?,
        identity: json!({"repo_id":repo,"base_sha":base,"workspace_id":"ws","issue_uuid":"71a29442-b59a-4508-99cf-0865702f6301","brief_revision":"b","attempt":1,"correlation_id":"c","policy_version":"v1"}),
        policy: policy(),
    };
    let copy = b.clone();
    hub.execution_write(move |w| {
        w.claim(&copy, &swarm_store::execution::ExecutionState::default())
    })
    .await?;
    Ok(b)
}
#[cfg(unix)]
async fn state(hub: &HubStore, b: &Binding, state: &'static str) -> TestResult {
    let copy = b.clone();
    hub.execution_write(move |w| {
        w.update(&copy, |s| {
            s.projection = json!({"state":state});
            Ok(())
        })
    })
    .await?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn overlapping_paths_pause_and_release() -> TestResult {
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    let hub = HubStore::open(home.join("hub.db")).await?;
    let a = home.join("src");
    let b = a.join("nested");
    let c = home.join("src2");
    fs::create_dir_all(&b)?;
    fs::create_dir(&c)?;
    let alias = home.join("alias");
    std::os::unix::fs::symlink(&a, &alias)?;
    let sha = "a".repeat(40);
    let first = claim(&hub, "first", &a, &sha).await?;
    let second = claim(&hub, "second", &b, &sha).await?;
    let third = claim(&hub, "third", &c, &sha).await?;
    inventory(
        home,
        json!({"first":demand(home,&alias)?,"second":demand(home,&b)?,"third":demand(home,&c)?}),
    )?;
    let (left, right) = tokio::join!(
        guard(&hub, home, &first, None, false),
        guard(&hub, home, &second, None, false)
    );
    assert_ne!(left.is_ok(), right.is_ok());
    let (winner, loser, lease) = if let Ok((lease, _)) = left {
        (&first, &second, lease)
    } else {
        (&second, &first, right?.0)
    };
    assert_eq!(hub.scoped_owner(loser.run_id.clone()).await?, None);
    state(&hub, winner, "paused").await?;
    let (rotated, _) = guard(&hub, home, winner, Some(lease.clone()), true).await?;
    assert!(rotated.fence > lease.fence);
    assert!(
        guard(&hub, home, winner, Some(lease.clone()), false)
            .await
            .is_err()
    );
    assert!(hub.finish_resources(lease).await.is_err());
    let lease = rotated;
    assert!(hub.finish_resources(lease.clone()).await.is_err());
    assert!(guard(&hub, home, loser, None, false).await.is_err());
    let mut cfg: Value = serde_json::from_slice(&fs::read(home.join("resources.json"))?)?;
    for slot in ["xcode", "simulator", "provider"] {
        cfg["capacity"][slot] = json!(1);
        write(home, &cfg)?;
        assert!(guard(&hub, home, &third, None, false).await.is_err());
        cfg["capacity"][slot] = json!(4);
    }
    write(home, &cfg)?;
    let (independent, _) = guard(&hub, home, &third, None, false).await?;
    state(&hub, winner, "completed").await?;
    hub.finish_resources(lease).await?;
    let (replacement, _) = guard(&hub, home, loser, None, false).await?;
    assert_eq!(replacement.run_id, loser.run_id);
    assert_eq!(hub.scoped_owner(winner.run_id.clone()).await?, None);
    assert_eq!(
        hub.scoped_owner(third.run_id.clone()).await?,
        Some(independent)
    );
    Ok(())
}

#[tokio::test]
async fn capacity_disk_mount_budget_and_lock() -> TestResult {
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    let hub = HubStore::open(home.join("hub.db")).await?;
    let b = claim(&hub, "repo", home, &"a".repeat(40)).await?;
    let mut req = demand(home, home)?;
    #[cfg(unix)]
    {
        let mut unmounted = req.clone();
        unmounted["mount_identity"] = json!([0, 0]);
        inventory(home, json!({"repo":unmounted}))?;
        assert!(guard(&hub, home, &b, None, false).await.is_err());
        assert!(hub.scoped_owner(b.run_id.clone()).await?.is_none());
    }
    let lock = home.join("lock");
    let file = File::create(&lock)?;
    req["build_lock"] = json!(lock);
    let config = inventory(home, json!({"repo":req}))?;
    assert!(file.try_lock_exclusive()?);
    assert!(guard(&hub, home, &b, None, false).await.is_err());
    assert_eq!(hub.scoped_owner(b.run_id.clone()).await?, None);
    fs4::fs_std::FileExt::unlock(&file)?;
    let (lease, handle) = guard(&hub, home, &b, None, false).await?;
    assert!(!file.try_lock_exclusive()?);
    drop(handle);
    let renew = || guard(&hub, home, &b, Some(lease.clone()), false);
    for slot in ["provider", "simulator", "xcode"] {
        let mut bad = config.clone();
        bad["capacity"][slot] = json!(0);
        write(home, &bad)?;
        assert!(renew().await.is_err());
    }
    let mut bad = config.clone();
    bad["capacity"]
        .as_object_mut()
        .ok_or("capacity")?
        .remove("provider");
    write(home, &bad)?;
    assert!(renew().await.is_err());
    for (key, value) in [
        ("mount", json!(home.join("missing"))),
        ("max_cost_usd", json!(0)),
    ] {
        let mut bad = config.clone();
        bad["repos"]["repo"][key] = value;
        write(home, &bad)?;
        assert!(renew().await.is_err());
    }
    write(home, &config)?;
    assert!(file.try_lock_exclusive()?);
    assert!(renew().await.is_err());
    drop(file);
    renew().await?;
    let run: swarm_store::HubRunEntry = serde_json::from_value(json!({
        "id":b.run_id,"repo_id":"repo","title":"test","goal":"build","rigour":"standard",
        "state":"running","base_branch":"main","base_sha":b.identity["base_sha"],
        "run_branch":"build","run_root_path":home,"max_cost_usd":5.0,"max_turns_per_worker":10,
        "total_input_tokens":10,"total_output_tokens":10,"total_cost_usd":5.0,
        "created_at_utc":"now","updated_at_utc":"now"
    }))?;
    hub.create_run(&run).await?;
    assert!(renew().await.is_err());
    hub.update_run_budget(&b.run_id, Some(6.0), 10, "later")
        .await?;
    renew().await?;

    assert!(hub.retain_paused_resources(lease.clone()).await.is_err());
    hub.update_run_state(&b.run_id, RunState::Paused, "paused")
        .await?;
    hub.retain_paused_resources(lease.clone()).await?;
    let parked = hub
        .scoped_owner(b.run_id.clone())
        .await?
        .ok_or("missing parked lease")?;
    hub.execution_write(move |w| w.revalidate(&parked, chrono::Utc::now().timestamp_millis()))
        .await?;
    assert!(hub.finish_resources(lease.clone()).await.is_err());
    hub.update_run_state(&b.run_id, RunState::Running, "resume")
        .await?;
    renew().await?;
    let mut bundle: Bundle = serde_json::from_value(req)?;
    bundle.large_build = true;
    assert!(bundle.preflight(home, |_| Ok(49_999_999_999)).is_err());
    bundle.preflight(home, |_| Ok(50_000_000_000))?;
    Ok(())
}

fn git(root: &Path, args: &[&str]) -> TestResult<String> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()?;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(String::from_utf8(out.stdout)?.trim().into())
}

// Import a tiny standalone landed branch without using the workspace index.
fn landed(root: &Path, files: &[(&str, &str)]) -> TestResult<String> {
    use std::{
        io::Write as _,
        process::{Command, Stdio},
    };
    fs::create_dir(root)?;
    git(root, &["init", "-b", "main"])?;
    let mut child = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()?;
    let mut input = child.stdin.take().ok_or("stdin")?;
    writeln!(
        input,
        "commit refs/heads/main\ncommitter Test <test@example.com> 1700000000 +0000\ndata 4\ntest"
    )?;
    for (path, data) in files {
        writeln!(input, "M 100644 inline {path}\ndata {}\n{data}", data.len())?;
    }
    drop(input);
    assert!(child.wait()?.success());
    git(root, &["reset", "--hard", "HEAD"])?;
    git(root, &["rev-parse", "HEAD"])
}

#[tokio::test]
async fn landed_evidence_and_pin_must_stay_current() -> TestResult {
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    let hub = HubStore::open(home.join("hub.db")).await?;
    let prod = home.join("producer");
    let consumer = home.join("consumer");
    let sha = landed(&prod, &[("contract", "v1"), ("fixture", "example")])?;
    let hash = git(&prod, &["rev-parse", "HEAD:fixture"])?;
    let proof = json!({"producer":"producer","sha":sha,"contract":"contract","version":"v1","fixtures":{"fixture":hash},"pin":"pin"});
    let base = landed(&consumer, &[("pin", &proof.to_string())])?;
    claim(&hub, "producer", &prod, &sha).await?;
    let b = claim(&hub, "consumer", &consumer, &base).await?;
    let mut req = demand(home, &consumer)?;
    req["prerequisites"] = json!([proof]);
    let mut config = inventory(home, json!({"consumer":req}))?;
    for path in [prod.join("fixture"), consumer.join("pin")] {
        let original = fs::read(&path)?;
        fs::write(&path, "changed before admission")?;
        assert!(guard(&hub, home, &b, None, false).await.is_err());
        assert_eq!(hub.scoped_owner(b.run_id.clone()).await?, None);
        fs::write(path, original)?;
    }
    let lease = guard(&hub, home, &b, None, false).await?.0;
    let renew = || guard(&hub, home, &b, Some(lease.clone()), false);
    for path in [
        prod.join("contract"),
        prod.join("fixture"),
        consumer.join("pin"),
    ] {
        let orig = fs::read(&path)?;
        fs::write(&path, "changed")?;
        assert!(renew().await.is_err());
        fs::write(&path, orig)?;
        renew().await?;
    }
    config["repos"]["consumer"]["policy"]["max_retries"] = json!(2);
    write(home, &config)?;
    assert!(renew().await.is_err());
    config["repos"]["consumer"]["policy"] = policy();
    write(home, &config)?;
    renew().await?;
    // A new landed tip with the same tree invalidates the old proof.
    let tree = git(&prod, &["rev-parse", "HEAD^{tree}"])?;
    let new_tip = git(
        &prod,
        &[
            "-c",
            "user.name=T",
            "-c",
            "user.email=t@example.com",
            "commit-tree",
            &tree,
            "-p",
            &sha,
            "-m",
            "new",
        ],
    )?;
    git(&prod, &["update-ref", "refs/heads/main", &new_tip])?;
    assert!(renew().await.is_err());
    Ok(())
}
