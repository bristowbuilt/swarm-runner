//! Embeds the built web UI (`ui/dist`) into the binary when it exists. Without a build, the
//! Hub serves its built-in status page instead, except in a release build, which fails unless
//! `SWARM_ALLOW_EMPTY_UI=1` (so a shipped binary never lacks its UI by accident).

use std::fmt::Write as _;
use std::io;
use std::path::{Path, PathBuf};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR")?);
    let dist_dir = manifest_dir.join("../../ui/dist");
    println!("cargo:rerun-if-changed={}", dist_dir.display());
    println!("cargo:rerun-if-env-changed=SWARM_ALLOW_EMPTY_UI");

    let mut files = Vec::new();
    if dist_dir.join("index.html").is_file() {
        collect(&dist_dir, &dist_dir, &mut files)?;
    } else if std::env::var("PROFILE").as_deref() == Ok("release")
        && std::env::var("SWARM_ALLOW_EMPTY_UI").as_deref() != Ok("1")
    {
        return Err(format!(
            "release build without the web UI ({} is missing): run \
             `npm --prefix ui ci && npm --prefix ui run build` first, or set \
             SWARM_ALLOW_EMPTY_UI=1 to ship the status page only",
            dist_dir.join("index.html").display()
        )
        .into());
    }
    files.sort();

    let mut out = String::from("pub(crate) const EMBEDDED_UI: &[(&str, &[u8])] = &[\n");
    for (rel, abs) in &files {
        // `{:?}` writes a valid Rust string literal, escaping Windows backslashes too.
        let abs = abs.to_string_lossy();
        writeln!(out, "    ({rel:?}, include_bytes!({abs:?})),")?;
    }
    out.push_str("];\n");

    let out_dir = PathBuf::from(std::env::var("OUT_DIR")?);
    std::fs::write(out_dir.join("embedded_ui.rs"), out)?;
    Ok(())
}

/// Every regular file under `dir` as (forward-slash path relative to `root`, absolute path).
fn collect(root: &Path, dir: &Path, files: &mut Vec<(String, PathBuf)>) -> io::Result<()> {
    println!("cargo:rerun-if-changed={}", dir.display());
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        let kind = std::fs::symlink_metadata(&path)?.file_type();
        if kind.is_dir() {
            collect(root, &path, files)?;
        } else if kind.is_file() {
            println!("cargo:rerun-if-changed={}", path.display());
            let rel = path
                .strip_prefix(root)
                .map_err(io::Error::other)?
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            files.push((rel, path));
        }
    }
    Ok(())
}
