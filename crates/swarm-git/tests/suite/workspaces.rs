//! Run-root isolation: concurrent runs on one repo never touch each other or the owner.

use swarm_git::{RunWorkspaces, run_branch_name};

use crate::common::{Fixture, TestResult, head, repo_id, rid, sh_git, ticket_commit, tid};

#[tokio::test]
async fn concurrent_runs_are_isolated_from_each_other_and_the_owner() -> TestResult {
    let fx = Fixture::new()?;
    let base = head(&fx.repo)?;
    let owner_status = sh_git(&fx.repo, &["status", "--porcelain"])?;

    let (a, b) = tokio::try_join!(fx.run("run-a"), fx.run("run-b"))?;
    assert_ne!(a.run_root_path(), b.run_root_path());
    assert_eq!(a.run_branch(), "swarm/run-a");
    assert_eq!(a.base_sha(), &base);

    let (ta, tb) = tokio::try_join!(
        ticket_commit(&a, "t1", &base, "src/a.rs", "a\n"),
        ticket_commit(&b, "t1", &base, "src/b.rs", "b\n"),
    )?;
    let (ma, mb) = tokio::try_join!(
        a.prepare_speculative_merge(&ta),
        b.prepare_speculative_merge(&tb)
    )?;
    let (swarm_git::MergePrep::Ready(ma), swarm_git::MergePrep::Ready(mb)) = (ma, mb) else {
        return Err("unexpected conflict".into());
    };
    let none: [swarm_core::ids::CommitSha; 0] = [];
    tokio::try_join!(ma.commit(&none, &[]), mb.commit(&none, &[]))?;

    assert!(a.run_root_path().join("src/a.rs").is_file());
    assert!(!a.run_root_path().join("src/b.rs").exists());
    assert!(b.run_root_path().join("src/b.rs").is_file());
    assert!(!b.run_root_path().join("src/a.rs").exists());

    // The owner's checkout, branch and HEAD are untouched.
    assert_eq!(head(&fx.repo)?, base);
    assert_eq!(sh_git(&fx.repo, &["status", "--porcelain"])?, owner_status);
    assert_eq!(sh_git(&fx.repo, &["branch", "--show-current"])?, "main");
    assert!(!fx.repo.join("src/a.rs").exists());
    Ok(())
}

#[tokio::test]
async fn open_existing_reattaches_and_remove_cleans_everything() -> TestResult {
    let fx = Fixture::new()?;
    let base = head(&fx.repo)?;
    let ws = fx.run("run-x").await?;
    let builder = ws.create_ticket_worktree(&tid("t9")?, &base, true).await?;
    assert!(builder.join("src/lib.rs").is_file());
    assert!(
        builder.join(".git").is_file(),
        "builder is a linked worktree"
    );
    assert!(
        RunWorkspaces::init_run_root(fx.layout(), &fx.repo, &repo_id()?, &rid("run-x")?, "main")
            .await
            .is_err(),
        "init refuses an existing run"
    );

    let reopened =
        RunWorkspaces::open_existing(fx.layout(), &fx.repo, &repo_id()?, &rid("run-x")?, base)
            .await?;
    assert_eq!(reopened.run_root_path(), ws.run_root_path());

    ws.remove_ticket_worktree(&tid("t9")?).await?;
    assert!(!builder.exists());
    let run_dir = ws.run_dir().to_path_buf();
    ws.remove_run_workspaces().await?;
    assert!(!run_dir.exists());
    let branch = format!("refs/heads/{}", run_branch_name(&rid("run-x")?));
    assert!(sh_git(&fx.repo, &["show-ref", "--verify", &branch]).is_err());
    let listing = sh_git(&fx.repo, &["worktree", "list", "--porcelain"])?;
    assert_eq!(listing.matches("worktree ").count(), 1, "{listing}");
    Ok(())
}

#[tokio::test]
async fn rejects_non_repo_and_bad_revs() -> TestResult {
    let fx = Fixture::new()?;
    let not_repo = fx.ws_root.join("plain");
    std::fs::create_dir_all(&not_repo)?;
    let err =
        RunWorkspaces::init_run_root(fx.layout(), &not_repo, &repo_id()?, &rid("r")?, "main").await;
    assert!(matches!(err, Err(swarm_git::GitError::NotARepo(_))));
    for bad in ["--output=x", "nope", ""] {
        let err =
            RunWorkspaces::init_run_root(fx.layout(), &fx.repo, &repo_id()?, &rid("r")?, bad).await;
        assert!(
            matches!(err, Err(swarm_git::GitError::InvalidRef(_))),
            "{bad}"
        );
    }
    Ok(())
}

#[test]
fn repo_id_from_path_is_stable_and_distinct() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let (x, y) = (tmp.path().join("a/My Repo"), tmp.path().join("b/My Repo"));
    std::fs::create_dir_all(&x)?;
    std::fs::create_dir_all(&y)?;
    let id = swarm_git::repo_id_from_path(&x)?;
    assert!(id.as_str().starts_with("my-repo-"), "{id}");
    assert_eq!(id, swarm_git::repo_id_from_path(&x)?);
    assert_ne!(id, swarm_git::repo_id_from_path(&y)?);
    Ok(())
}

#[tokio::test]
async fn warm_cache_clones_only_ignored_build_dirs() -> TestResult {
    let fx = Fixture::new()?;
    let base = head(&fx.repo)?;
    crate::common::write(&fx.repo, "target/debug/app", "bin")?;
    crate::common::write(&fx.repo, "target/debug/incremental/s", "stale")?;
    crate::common::write(&fx.repo, "node_modules/x/index.js", "not ignored")?;
    let ws = fx.run("run-w").await?;
    let wt = ws.create_ticket_worktree(&tid("t1")?, &base, true).await?;
    let cloned = wt.join("target/debug/app").is_file();
    assert_eq!(cloned, cfg!(target_os = "macos"));
    assert!(!wt.join("target/debug/incremental").exists());
    assert!(
        !wt.join("node_modules").exists(),
        "only git-ignored dirs are warmed"
    );
    assert!(
        fx.repo.join("target/debug/incremental/s").is_file(),
        "source untouched"
    );
    Ok(())
}

#[tokio::test]
async fn remove_ticket_worktree_removes_sibling_caches_but_keeps_run_root() -> TestResult {
    let fx = Fixture::new()?;
    let base = head(&fx.repo)?;
    let ws = fx.run("run-rm").await?;
    let wt = ws.create_ticket_worktree(&tid("t1")?, &base, false).await?;
    let target = ws.prepare_check_target_dir(&wt).await?;
    let scratch = ws.prepare_check_swift_scratch_dir(&wt).await?;
    assert!(target.is_dir() && scratch.is_dir());
    assert!(scratch.to_string_lossy().ends_with(".swift-build"));
    ws.remove_ticket_worktree(&tid("t1")?).await?;
    assert!(!wt.exists() && !target.exists() && !scratch.exists());
    assert!(ws.run_root_path().is_dir());
    Ok(())
}

#[tokio::test]
async fn sweep_builder_worktrees_removes_all_builders_and_caches() -> TestResult {
    let fx = Fixture::new()?;
    let base = head(&fx.repo)?;
    let ws = fx.run("run-sweep").await?;
    let mut caches = Vec::new();
    for t in ["t1", "t2"] {
        let wt = ws.create_ticket_worktree(&tid(t)?, &base, false).await?;
        caches.push(ws.prepare_check_swift_scratch_dir(&wt).await?);
        caches.push(ws.prepare_check_target_dir(&wt).await?);
    }
    assert_eq!(ws.sweep_builder_worktrees().await, 2);
    assert!(caches.iter().all(|c| !c.exists()));
    assert!(!ws.builders_dir().join("t1").exists());
    assert!(ws.run_root_path().is_dir());
    assert_eq!(ws.sweep_builder_worktrees().await, 0);
    Ok(())
}

#[tokio::test]
async fn commit_worktree_excludes_dot_build_dirs() -> TestResult {
    let fx = Fixture::new()?;
    let base = head(&fx.repo)?;
    let ws = fx.run("run-build").await?;
    let wt = ws.create_ticket_worktree(&tid("t1")?, &base, false).await?;
    crate::common::write(&wt, "src/new.rs", "pub fn n() {}\n")?;
    crate::common::write(&wt, ".build/debug/a.o", "obj")?;
    crate::common::write(&wt, "ios/.build/debug/b.o", "obj")?;
    crate::common::write(&wt, "pkg/sub/.build/c.o", "obj")?;
    let sha = ws.commit_worktree(&wt, "A", "a@example.com", "msg").await?;
    let files = sh_git(&fx.repo, &["ls-tree", "-r", "--name-only", sha.as_str()])?;
    assert!(files.lines().any(|l| l == "src/new.rs"), "{files}");
    assert!(!files.contains(".build"), "{files}");
    Ok(())
}

#[tokio::test]
async fn check_worktree_cleanup_removes_swift_scratch() -> TestResult {
    let fx = Fixture::new()?;
    let base = head(&fx.repo)?;
    let ws = fx.run("run-chk").await?;
    let check = ws.create_check_worktree("c", &base).await?;
    let scratch = ws.prepare_check_swift_scratch_dir(check.path()).await?;
    assert_eq!(scratch, check.swift_scratch_dir());
    let path = check.path().to_path_buf();
    check.cleanup().await?;
    assert!(!scratch.exists() && !path.exists());
    let check = ws.create_check_worktree("d", &base).await?;
    let scratch = ws.prepare_check_swift_scratch_dir(check.path()).await?;
    drop(check);
    assert!(!scratch.exists());
    Ok(())
}

#[tokio::test]
async fn detached_temp_worktree_create_in_uses_parent_and_create_uses_temp_dir() -> TestResult {
    let fx = Fixture::new()?;
    let base = head(&fx.repo)?;
    let parent = fx.ws_root.join("nested/check-worktrees");
    assert!(!parent.exists());

    let wt =
        swarm_git::cache::DetachedTempWorktree::create_in(&parent, &fx.repo, &base, "chk").await?;
    let canon_parent = swarm_sandbox::win::canonicalize(&parent)?;
    assert!(
        wt.path().starts_with(&canon_parent),
        "{} not under {}",
        wt.path().display(),
        canon_parent.display()
    );
    assert!(wt.path().join("src/lib.rs").is_file());
    assert!(wt.path().join(".git").is_file());
    let wt_path = wt.path().to_path_buf();
    wt.cleanup().await;
    assert!(!wt_path.exists());
    assert!(parent.is_dir());

    let tmp_wt = swarm_git::cache::DetachedTempWorktree::create(&fx.repo, &base, "chk-tmp").await?;
    let canon_tmp = swarm_sandbox::win::canonicalize(&std::env::temp_dir())?;
    assert!(
        tmp_wt.path().starts_with(&canon_tmp),
        "{} not under {}",
        tmp_wt.path().display(),
        canon_tmp.display()
    );
    let tmp_path = tmp_wt.path().to_path_buf();
    tmp_wt.cleanup().await;
    assert!(!tmp_path.exists());
    Ok(())
}

#[tokio::test]
async fn retarget_ticket_worktree_ignores_untracked_swift_build_dir() -> TestResult {
    let fx = Fixture::new()?;
    let base = head(&fx.repo)?;
    let ws = fx.run("run-retarget").await?;
    let ticket = tid("t1")?;
    let wt = ws.create_ticket_worktree(&ticket, &base, false).await?;

    crate::common::write(ws.run_root_path(), "src/upstream.rs", "pub fn u() {}\n")?;
    let new_base = crate::common::commit_all(ws.run_root_path(), "advance run root")?;

    // `.gitignore` covers only `target/`, so these `.build/` dirs are genuinely untracked.
    crate::common::write(&wt, ".build/debug/a.o", "obj")?;
    crate::common::write(&wt, "ios/.build/debug/b.o", "obj")?;

    crate::common::write(&wt, "src/untracked.rs", "pub fn d() {}\n")?;
    let err = ws.retarget_ticket_worktree(&ticket, &new_base).await;
    assert!(matches!(err, Err(swarm_git::GitError::DirtyWorktree(_))));
    std::fs::remove_file(wt.join("src/untracked.rs"))?;

    let retargeted = ws.retarget_ticket_worktree(&ticket, &new_base).await?;
    assert_eq!(retargeted, wt);
    assert!(wt.join("src/upstream.rs").is_file());
    assert!(wt.join(".build/debug/a.o").is_file());
    assert!(wt.join("ios/.build/debug/b.o").is_file());
    Ok(())
}

#[tokio::test]
async fn check_dep_seed_keeps_third_party_deps_and_strips_workspace_crates() -> TestResult {
    let fx = Fixture::new()?;
    let base = head(&fx.repo)?;
    crate::common::write(
        &fx.repo,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/*\"]\n",
    )?;
    crate::common::write(
        &fx.repo,
        "crates/my-app/Cargo.toml",
        "[package]\nname = \"my-app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )?;
    crate::common::write(&fx.repo, "crates/my-app/src/lib.rs", "pub fn a() {}\n")?;
    crate::common::commit_all(&fx.repo, "workspace manifest")?;
    let ws = fx.run("run-seed").await?;

    let target = fx.repo.join("target");
    crate::common::write(&target, "debug/build/serde/abc/out/libserde.rmeta", "dep")?;
    crate::common::write(&target, "debug/.fingerprint/serde-123/lib-serde", "fp")?;
    crate::common::write(&target, "debug/deps/libserde-123.rmeta", "dep")?;
    crate::common::write(&target, "debug/build/my-app/def/out/lib.rmeta", "ws")?;
    crate::common::write(&target, "debug/build/my_app/ghi/out/lib.rmeta", "ws")?;
    crate::common::write(&target, "debug/.fingerprint/my-app-456/lib", "ws")?;
    crate::common::write(&target, "debug/.fingerprint/my_app-789/lib", "ws")?;
    crate::common::write(&target, "debug/deps/libmy_app-789.rmeta", "ws")?;
    crate::common::write(&target, "debug/incremental/my_app-0/s", "inc")?;

    let wt = ws.create_check_worktree("seed", &base).await?;
    let wt_target = wt.target_dir().to_path_buf();
    let warmed = swarm_git::cache::warm_check_target_dir(
        &fx.repo,
        &wt_target,
        &ws.run_dir().join("check-dep-seed"),
    )
    .await?;
    assert_eq!(warmed, cfg!(target_os = "macos"));
    if cfg!(target_os = "macos") {
        assert!(
            wt_target
                .join("debug/build/serde/abc/out/libserde.rmeta")
                .is_file()
        );
        assert!(
            wt_target
                .join("debug/.fingerprint/serde-123/lib-serde")
                .is_file()
        );
        assert!(wt_target.join("debug/deps/libserde-123.rmeta").is_file());
        assert!(!wt_target.join("debug/build/my-app").exists());
        assert!(!wt_target.join("debug/build/my_app").exists());
        assert!(!wt_target.join("debug/.fingerprint/my-app-456").exists());
        assert!(!wt_target.join("debug/.fingerprint/my_app-789").exists());
        assert!(!wt_target.join("debug/deps/libmy_app-789.rmeta").exists());
        assert!(!wt_target.join("debug/incremental").exists());
        // Source target stays untouched.
        assert!(
            target
                .join("debug/build/my-app/def/out/lib.rmeta")
                .is_file()
        );

        // Add workspace artifacts back and verify promote strips them into check-dep-seed.
        crate::common::write(&wt_target, "debug/build/my_app/new/out/lib.rmeta", "ws2")?;
        crate::common::write(&wt_target, "debug/incremental/new/s", "inc2")?;
        let seed_dir = ws.run_dir().join("check-dep-seed");
        assert!(swarm_git::cache::promote_check_dep_seed(&fx.repo, &wt_target, &seed_dir).await?);
        assert!(
            seed_dir
                .join("debug/build/serde/abc/out/libserde.rmeta")
                .is_file()
        );
        assert!(!seed_dir.join("debug/build/my_app").exists());
        assert!(!seed_dir.join("debug/incremental").exists());
        ws.cleanup_check_worktrees().await?;
        assert!(!seed_dir.exists());
    } else {
        ws.cleanup_check_worktrees().await?;
    }
    Ok(())
}
