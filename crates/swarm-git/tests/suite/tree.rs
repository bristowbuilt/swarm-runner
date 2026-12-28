//! Tree-OID exclusion hashing, spec blob hashes and reads at a commit.

use swarm_git::tree::{
    changed_files_between, compute_code_tree_oid, hash_spec_files, is_clean_worktree,
    list_commits_between, list_files_at_commit, read_file_at_commit, rev_parse, unified_diff,
};

use crate::common::{Fixture, TestResult, commit_all, head, sh_git, write};

#[tokio::test]
async fn code_tree_oid_ignores_formal_and_bench_artifacts_only() -> TestResult {
    let fx = Fixture::new()?;
    let c0 = head(&fx.repo)?;
    let t0 = compute_code_tree_oid(&fx.repo, c0.as_str()).await?;
    assert_eq!(t0.as_str().len(), 40);

    write(
        &fx.repo,
        ".swarm/formal/Spec.tla",
        "---- MODULE Spec ----\n",
    )?;
    let c1 = commit_all(&fx.repo, "formal")?;
    write(&fx.repo, ".swarm/bench/run.rs", "fn main() {}\n")?;
    let c2 = commit_all(&fx.repo, "bench")?;
    assert_eq!(compute_code_tree_oid(&fx.repo, c1.as_str()).await?, t0);
    assert_eq!(compute_code_tree_oid(&fx.repo, c2.as_str()).await?, t0);

    write(&fx.repo, ".swarm/notes.md", "kept\n")?;
    let c3 = commit_all(&fx.repo, "other swarm file")?;
    let t3 = compute_code_tree_oid(&fx.repo, c3.as_str()).await?;
    assert_ne!(t3, t0, "only formal/bench are excluded");

    write(&fx.repo, "src/lib.rs", "pub fn b() {}\n")?;
    let c4 = commit_all(&fx.repo, "source")?;
    assert_ne!(compute_code_tree_oid(&fx.repo, c4.as_str()).await?, t3);

    // No index or work tree mutation.
    assert!(is_clean_worktree(&fx.repo).await?);
    let _ = compute_code_tree_oid(&fx.repo, "HEAD").await?;
    assert!(is_clean_worktree(&fx.repo).await?);
    let index_now = std::fs::read(fx.repo.join(".git/index"))?;
    let _ = compute_code_tree_oid(&fx.repo, c1.as_str()).await?;
    assert_eq!(std::fs::read(fx.repo.join(".git/index"))?, index_now);
    Ok(())
}

#[tokio::test]
async fn spec_hashes_reads_and_listings() -> TestResult {
    let fx = Fixture::new()?;
    write(&fx.repo, "tests/spec_a.rs", "#[test] fn a() {}\n")?;
    write(&fx.repo, "tests/spec_b.rs", "#[test] fn b() {}\n")?;
    write(&fx.repo, ".swarm.toml", "[project]\nname = \"x\"\n")?;
    let c1 = commit_all(&fx.repo, "specs")?;
    sh_git(&fx.repo, &["rm", "-q", "tests/spec_b.rs"])?;
    let c2 = commit_all(&fx.repo, "drop b")?;

    let paths = vec![
        "tests/spec_a.rs".to_owned(),
        "./tests//spec_b.rs".to_owned(),
        "tests".to_owned(),
    ];
    let at_c1 = hash_spec_files(&fx.repo, c1.as_str(), &paths).await?;
    assert_eq!(at_c1.len(), 2, "directories are not blobs: {at_c1:?}");
    let expected = sh_git(&fx.repo, &["rev-parse", &format!("{c1}:tests/spec_a.rs")])?;
    assert_eq!(at_c1["tests/spec_a.rs"].as_str(), expected);
    for oid in at_c1.values() {
        let s = oid.as_str();
        assert!(
            s.len() == 40
                && s.bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        );
    }
    let at_c2 = hash_spec_files(&fx.repo, c2.as_str(), &paths).await?;
    assert_eq!(at_c2.keys().collect::<Vec<_>>(), ["tests/spec_a.rs"]);
    assert!(
        hash_spec_files(&fx.repo, "HEAD", &["../escape".to_owned()])
            .await
            .is_err()
    );

    let toml = read_file_at_commit(&fx.repo, c1.as_str(), ".swarm.toml").await?;
    assert_eq!(toml.as_deref(), Some(&b"[project]\nname = \"x\"\n"[..]));
    assert_eq!(
        read_file_at_commit(&fx.repo, c2.as_str(), "tests/spec_b.rs").await?,
        None
    );
    assert_eq!(
        read_file_at_commit(&fx.repo, c2.as_str(), "tests").await?,
        None
    );

    assert_eq!(
        list_files_at_commit(&fx.repo, c1.as_str(), "tests").await?,
        ["tests/spec_a.rs", "tests/spec_b.rs"]
    );
    let all = list_files_at_commit(&fx.repo, c2.as_str(), "").await?;
    assert_eq!(
        all,
        [".gitignore", ".swarm.toml", "src/lib.rs", "tests/spec_a.rs"]
    );
    Ok(())
}

#[tokio::test]
async fn range_queries() -> TestResult {
    let fx = Fixture::new()?;
    let c0 = head(&fx.repo)?;
    write(&fx.repo, "a.txt", "a\n")?;
    let c1 = commit_all(&fx.repo, "a")?;
    write(&fx.repo, "src/lib.rs", "pub fn z() {}\n")?;
    let c2 = commit_all(&fx.repo, "z")?;

    assert_eq!(
        changed_files_between(&fx.repo, c0.as_str(), "HEAD").await?,
        ["a.txt", "src/lib.rs"]
    );
    assert_eq!(
        list_commits_between(&fx.repo, c0.as_str(), "HEAD").await?,
        [c1, c2.clone()]
    );
    let diff = unified_diff(&fx.repo, c0.as_str(), c2.as_str()).await?;
    assert!(diff.contains("+pub fn z() {}"), "{diff}");
    assert!(diff.contains("diff --git a/a.txt b/a.txt"), "{diff}");
    assert_eq!(rev_parse(&fx.repo, "main").await?, c2);
    assert!(rev_parse(&fx.repo, "-n").await.is_err());

    write(&fx.repo, "untracked.txt", "x\n")?;
    assert!(!is_clean_worktree(&fx.repo).await?);
    Ok(())
}

#[tokio::test]
async fn linguist_generated_paths_handles_large_path_lists_without_deadlock() -> TestResult {
    let fx = Fixture::new()?;
    write(
        &fx.repo,
        ".gitattributes",
        "*.gen.rs linguist-generated=true\n",
    )?;
    let c1 = commit_all(&fx.repo, "gitattributes")?;
    // >200 KiB of paths exceeds OS pipe buffers on both stdin and stdout.
    let mut paths: Vec<String> = (0..4000)
        .map(|i| format!("src/very/deep/module/path/generated_file_{i:04}.gen.rs"))
        .collect();
    paths.push("src/handwritten.rs".to_owned());
    let found = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        swarm_git::tree::linguist_generated_paths(&fx.repo, c1.as_str(), &paths),
    )
    .await
    .map_err(|elapsed| {
        format!("git_bytes_with_stdin deadlocked on large path list: {elapsed}")
    })??;
    assert_eq!(found.len(), 4000);
    assert!(!found.contains("src/handwritten.rs"));
    Ok(())
}

#[tokio::test]
async fn bracketed_path_reads_and_diffs_are_literal() -> TestResult {
    let fx = Fixture::new()?;
    let route = "app/[id].tsx";
    let base = head(&fx.repo)?;
    write(&fx.repo, route, "literal\n")?;
    write(&fx.repo, "app/i.tsx", "sibling\n")?;
    let tip = commit_all(&fx.repo, "routes")?;
    let actual = hash_spec_files(&fx.repo, tip.as_str(), &[route.into()]).await?;
    assert_eq!(actual.keys().collect::<Vec<_>>(), [route]);
    assert_eq!(
        read_file_at_commit(&fx.repo, tip.as_str(), route)
            .await?
            .as_deref(),
        Some(&b"literal\n"[..])
    );
    let paths = changed_files_between(&fx.repo, base.as_str(), tip.as_str()).await?;
    assert_eq!(paths, [route, "app/i.tsx"]);
    Ok(())
}
