//! Blind exports carry files only: no `.git` file or directory anywhere.

use std::path::Path;

use crate::common::{Fixture, Res, TestResult, commit_all, head, write};

fn find_git_entries(root: &Path) -> Res<Vec<String>> {
    let mut found = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            if name == ".git" {
                found.push(entry.path().display().to_string());
            }
            if entry.file_type()?.is_dir() {
                stack.push(entry.path());
            }
        }
    }
    Ok(found)
}

#[tokio::test]
async fn export_has_files_and_zero_git_metadata() -> TestResult {
    let fx = Fixture::new()?;
    write(&fx.repo, "nested/deep/file.txt", "deep\n")?;
    let c1 = commit_all(&fx.repo, "nested")?;
    let ws = fx.run("run-b").await?;

    let export = ws.export_blind_tree(c1.as_str(), "judge-1").await?;
    let root = export.path().to_path_buf();
    assert!(root.starts_with(ws.blind_export_root()));
    assert!(
        !root.starts_with(ws.run_dir()),
        "exports live outside the run dir"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("nested/deep/file.txt"))?,
        "deep\n"
    );
    assert!(root.join("src/lib.rs").is_file());
    assert_eq!(find_git_entries(&root)?, Vec::<String>::new());
    assert!(!root.join(".git").exists());

    assert!(
        ws.export_blind_tree("HEAD", "judge-1").await.is_err(),
        "ids are unique"
    );
    assert!(ws.export_blind_tree("HEAD", "../up").await.is_err());
    export.cleanup().await?;
    assert!(!root.exists());

    let dropped = ws
        .export_blind_tree(head(&fx.repo)?.as_str(), "judge-2")
        .await?;
    let path = dropped.path().to_path_buf();
    drop(dropped);
    assert!(!path.exists());
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn escaping_symlinks_fail_the_export_closed() -> TestResult {
    let fx = Fixture::new()?;
    std::os::unix::fs::symlink("../../../../../../etc/hosts", fx.repo.join("escape"))?;
    std::os::unix::fs::symlink("src/lib.rs", fx.repo.join("inside"))?;
    let bad = commit_all(&fx.repo, "escaping link")?;
    let ws = fx.run("run-s").await?;
    let err = ws.export_blind_tree(bad.as_str(), "judge-1").await;
    assert!(
        matches!(err, Err(swarm_git::GitError::InvalidPath(_))),
        "{err:?}"
    );
    assert!(
        !ws.blind_export_root().join("judge-1").exists(),
        "failed export is removed"
    );

    std::fs::remove_file(fx.repo.join("escape"))?;
    let ok = commit_all(&fx.repo, "inside link only")?;
    let export = ws.export_blind_tree(ok.as_str(), "judge-2").await?;
    assert_eq!(
        std::fs::read_to_string(export.path().join("inside"))?,
        "pub fn a() {}\n"
    );
    Ok(())
}
