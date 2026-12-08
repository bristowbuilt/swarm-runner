//! Small Windows fixes that every caller routes through.
//!
//! - `canonicalize` drops the `\\?\` prefix `std::fs::canonicalize` adds on Windows: `cmd.exe`
//!   refuses such a folder as its working directory and silently runs in `C:\Windows` instead.
//! - `shell_program` finds Git for Windows' `sh.exe` when `sh` is not on PATH (it only is inside
//!   Git Bash), so checks work in a Hub started from Explorer or the desktop app.

use std::path::{Path, PathBuf};

/// `std::fs::canonicalize`, minus the Windows `\\?\C:\` verbatim disk prefix and mapping
/// `\\?\UNC\server\share` to `\\server\share`.
pub fn canonicalize(path: impl AsRef<Path>) -> std::io::Result<PathBuf> {
    std::fs::canonicalize(path).map(strip_verbatim_disk_prefix)
}

/// Strips Windows verbatim prefixes: `\\?\C:\...` -> `C:\...` and `\\?\UNC\server\share` ->
/// `\\server\share`. Leaves other verbatim namespaces (such as `\\?\Volume{...}`) and Unix paths
/// untouched.
pub(crate) fn strip_verbatim_disk_prefix(path: PathBuf) -> PathBuf {
    let Some(s) = path.to_str() else {
        return path;
    };
    let Some(rest) = s.strip_prefix(r"\\?\") else {
        return path;
    };
    if let Some(unc_rest) = rest
        .get(..4)
        .filter(|prefix| prefix.eq_ignore_ascii_case(r"UNC\"))
        .map(|_| &rest[4..])
        .filter(|tail| !tail.is_empty())
    {
        return PathBuf::from(format!(r"\\{unc_rest}"));
    }
    if rest.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
        && rest.as_bytes().get(1) == Some(&b':')
    {
        return PathBuf::from(rest);
    }
    path
}

/// The program to run `sh -c` scripts with.
pub fn shell_program() -> PathBuf {
    if cfg!(windows)
        && super::find_executable_in_path("sh", &[]).is_none()
        && let Some(sh) =
            super::find_executable_in_path("git", &[]).and_then(|git| git_bash_sh(&git))
    {
        return sh;
    }
    PathBuf::from("sh")
}

/// Git for Windows keeps `git.exe` in `<root>\cmd`, `<root>\bin` or `<root>\mingw64\bin`, and
/// `sh.exe` in `<root>\usr\bin` (or `<root>\bin`).
fn git_bash_sh(git: &Path) -> Option<PathBuf> {
    git.ancestors()
        .skip(2)
        .take(2)
        .flat_map(|root| [root.join("usr").join("bin"), root.join("bin")])
        .map(|dir| dir.join("sh.exe"))
        .find(|sh| sh.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_verbatim_disk_and_unc_prefixes() {
        let s = |p: &str| strip_verbatim_disk_prefix(PathBuf::from(p));
        assert_eq!(
            s(r"\\?\C:\Users\me\repo"),
            PathBuf::from(r"C:\Users\me\repo")
        );
        assert_eq!(s(r"\\?\UNC\server\share"), PathBuf::from(r"\\server\share"));
        assert_eq!(
            s(r"\\?\UNC\server\share\repo"),
            PathBuf::from(r"\\server\share\repo")
        );
        assert_eq!(
            s(r"\\?\Volume{1234}\repo"),
            PathBuf::from(r"\\?\Volume{1234}\repo")
        );
        assert_eq!(s("/Users/me/repo"), PathBuf::from("/Users/me/repo"));
    }

    #[test]
    #[allow(
        clippy::expect_used,
        reason = "test set-up fails loudly with the reason"
    )]
    fn finds_git_bash_sh_from_any_git_exe_location() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let root = tmp.path().join("Git");
        let sh = root.join("usr").join("bin").join("sh.exe");
        std::fs::create_dir_all(sh.parent().expect("parent")).expect("mkdir");
        std::fs::write(&sh, "").expect("write sh.exe");
        for git in [
            ["cmd", "git.exe"].as_slice(),
            &["mingw64", "bin", "git.exe"],
        ] {
            let git: PathBuf = git.iter().fold(root.clone(), |p, c| p.join(c));
            assert_eq!(git_bash_sh(&git), Some(sh.clone()), "{}", git.display());
        }
        assert_eq!(
            git_bash_sh(&tmp.path().join("elsewhere").join("git.exe")),
            None
        );
    }
}
