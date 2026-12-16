//! Windows helper logic (pure; runs on every host): `PATHEXT` candidates, `PATH`
//! augmentation, verbatim-prefix stripping, and npm `.cmd`/`.bat` shim unwrapping.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use swarm_sandbox::win::{
    Dp0Target, augment_windows_path, extract_dp0_target_from_line, is_windows_batch_script,
    resolve_windows_cmd_shim, strip_verbatim_prefix, windows_executable_candidates,
};

use crate::support::R;

fn nested(root: &Path, parts: &[&str]) -> PathBuf {
    parts.iter().fold(root.to_path_buf(), |p, c| p.join(c))
}

fn touch(path: &Path, contents: &str) -> R {
    std::fs::create_dir_all(path.parent().ok_or("no parent")?)?;
    std::fs::write(path, contents)?;
    Ok(())
}

#[test]
fn pathext_candidates_never_return_the_bare_shim() {
    assert_eq!(
        windows_executable_candidates("codex", Some(".exe; cmd;;.EXE")),
        vec!["codex.exe", "codex.cmd"]
    );
    assert_eq!(
        windows_executable_candidates("tool.CMD", None),
        vec!["tool.CMD"]
    );
    assert_eq!(windows_executable_candidates("x", None).len(), 4);
    assert_eq!(
        windows_executable_candidates("  ", None),
        Vec::<String>::new()
    );
}

#[test]
fn windows_path_is_augmented_deduplicated_and_cleaned() {
    let out = augment_windows_path(
        r"C:\Tools;c:\users\al\appdata\roaming\npm;C:\Users\al\AppData\Local\Temp\x",
        Some(r"C:\Users\al"),
        Some(r"C:\Users\al\AppData\Roaming\"),
        None,
    );
    let parts: Vec<&str> = out.split(';').collect();
    assert_eq!(parts.first(), Some(&r"C:\Tools"));
    let npm = parts
        .iter()
        .filter(|p| p.eq_ignore_ascii_case(r"C:\Users\al\AppData\Roaming\npm"))
        .count();
    assert_eq!(npm, 1, "{out}");
    assert!(!out.contains(r"Local\Temp"), "{out}");
    for expected in [
        r"C:\Program Files\nodejs",
        r"C:\Program Files\Git\cmd",
        r"C:\Program Files\Git\bin",
        r"C:\Program Files\Git\usr\bin",
        r"C:\Users\al\.cargo\bin",
        r"C:\Users\al\.local\bin",
    ] {
        assert!(parts.contains(&expected), "{expected} missing from {out}");
    }
}

#[test]
fn verbatim_prefixes_are_stripped_only_for_disks_and_unc() {
    let s = |p: &str| strip_verbatim_prefix(PathBuf::from(p));
    assert_eq!(s(r"\\?\C:\Users\me"), PathBuf::from(r"C:\Users\me"));
    assert_eq!(s(r"\\?\UNC\srv\share\r"), PathBuf::from(r"\\srv\share\r"));
    assert_eq!(s(r"\\?\Volume{1}\r"), PathBuf::from(r"\\?\Volume{1}\r"));
    assert_eq!(s("/Users/me"), PathBuf::from("/Users/me"));
}

#[test]
fn shim_lines_yield_node_scripts_and_native_exes() {
    assert!(is_windows_batch_script(Path::new("a.CMD")));
    assert!(is_windows_batch_script(Path::new("b.bat")));
    assert!(!is_windows_batch_script(Path::new("c.exe")));
    for ignored in [
        "REM \"%dp0%\\x.js\"",
        ":: \"%dp0%\\x.js\"",
        "SET \"_prog=%dp0%\\node.exe\"",
    ] {
        assert_eq!(extract_dp0_target_from_line(ignored), None, "{ignored}");
    }
    assert_eq!(
        extract_dp0_target_from_line("IF EXIST \"%dp0%\\node.exe\" ("),
        None
    );
    assert_eq!(
        extract_dp0_target_from_line("\"%_prog%\" --no-warnings \"%dp0%\\bin\\cli.js\" %*"),
        Some(Dp0Target::NodeScript {
            flags: vec!["--no-warnings".to_owned()],
            rel_path: r"\bin\cli.js".to_owned(),
        })
    );
    assert_eq!(
        extract_dp0_target_from_line("\"%~dp0\\bin\\tool.exe\" serve \"--x\" %*"),
        Some(Dp0Target::NativeExe {
            rel_path: r"\bin\tool.exe".to_owned(),
            prefix_args: vec!["serve".to_owned(), "--x".to_owned()],
        })
    );
}

#[test]
fn npm_node_shims_unwrap_to_node_and_script() -> R {
    let tmp = tempfile::tempdir()?;
    let npm = tmp.path().join("npm");
    let js = nested(
        &npm,
        &["node_modules", "@openai", "codex", "bin", "codex.js"],
    );
    touch(&js, "console.log(1)")?;
    let codex = npm.join("codex.cmd");
    touch(
        &codex,
        "@ECHO off\r\nGOTO start\r\n:find_dp0\r\nSET dp0=%~dp0\r\nEXIT /b\r\n:start\r\nSETLOCAL\r\n\
         CALL :find_dp0\r\nIF EXIST \"%dp0%\\node.exe\" (\r\n  SET \"_prog=%dp0%\\node.exe\"\r\n\
         ) ELSE (\r\n  SET \"_prog=node\"\r\n)\r\nendLocal & goto #_undefined_# 2>NUL || \
         title %COMSPEC% & \"%_prog%\"  \"%dp0%\\node_modules\\@openai\\codex\\bin\\codex.js\" %*\r\n",
    )?;
    let resolved = resolve_windows_cmd_shim(&codex, || Some(PathBuf::from("my-node")));
    assert_eq!(
        resolved,
        Some((PathBuf::from("my-node"), vec![js.clone().into_os_string()]))
    );

    let one_line = npm.join("oneline.cmd");
    touch(
        &one_line,
        "@IF EXIST \"%~dp0\\node.exe\" (\"%~dp0\\node.exe\" --no-warnings \
         \"%~dp0\\node_modules\\@openai\\codex\\bin\\codex.js\" %*) ELSE (node --no-warnings \
         \"%~dp0\\node_modules\\@openai\\codex\\bin\\codex.js\" %*)\r\n",
    )?;
    touch(&npm.join("node.exe"), "MZ")?;
    let mut node_lookups = 0;
    let resolved = resolve_windows_cmd_shim(&one_line, || {
        node_lookups += 1;
        None
    });
    let expected_args = vec![OsString::from("--no-warnings"), js.into_os_string()];
    assert_eq!(resolved, Some((npm.join("node.exe"), expected_args)));
    assert_eq!(node_lookups, 0, "sibling node.exe wins");
    Ok(())
}

#[test]
fn native_exe_shims_unwrap_directly_and_broken_shims_do_not() -> R {
    let tmp = tempfile::tempdir()?;
    let npm = tmp.path().join("npm");
    let exe = nested(
        &npm,
        &[
            "node_modules",
            "@anthropic-ai",
            "claude-code",
            "bin",
            "claude.exe",
        ],
    );
    touch(&exe, "MZ")?;
    let claude = npm.join("claude.cmd");
    touch(
        &claude,
        "@ECHO off\r\nSETLOCAL\r\nendLocal & goto #_undefined_# 2>NUL || title %COMSPEC% & \
         \"%dp0%\\node_modules\\@anthropic-ai\\claude-code\\bin\\claude.exe\" %*\r\n",
    )?;
    assert_eq!(
        resolve_windows_cmd_shim(&claude, || None),
        Some((exe, Vec::new()))
    );

    let plain = npm.join("plain.bat");
    touch(&plain, "@echo off\r\necho hello\r\n")?;
    let broken = npm.join("broken.cmd");
    touch(
        &broken,
        "\"%_prog%\" \"%dp0%\\node_modules\\missing\\cli.js\" %*\r\n",
    )?;
    let not_batch = npm.join("tool.exe");
    touch(&not_batch, "MZ")?;
    for path in [&plain, &broken, &not_batch] {
        assert_eq!(
            resolve_windows_cmd_shim(path, || None),
            None,
            "{}",
            path.display()
        );
    }
    Ok(())
}
