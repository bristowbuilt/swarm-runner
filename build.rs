use std::env;
use std::error::Error;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

#[path = "src/adapters/hub_assembly.rs"]
mod hub_assembly;

const HUB_UI_DIR: &str = "ui/hub";

fn main() -> Result<(), Box<dyn Error>> {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR")?);
    let out_dir = PathBuf::from(env::var("OUT_DIR")?);

    emit_build_fingerprint(&manifest_dir);

    let hub_dir = manifest_dir.join(HUB_UI_DIR);
    if !hub_dir.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("missing Hub UI directory '{}'", hub_dir.display()),
        )
        .into());
    }

    println!("cargo:rerun-if-changed={HUB_UI_DIR}");

    let (dirs, files) = hub_assembly::collect_entries(&hub_dir)?;
    for rel in dirs.iter().chain(&files) {
        println!("cargo:rerun-if-changed={HUB_UI_DIR}/{rel}");
    }

    let assembled = hub_assembly::assemble_hub(&hub_dir)?;

    let out_path = out_dir.join("hub.html");
    fs::write(&out_path, assembled).map_err(|err| {
        io::Error::new(
            err.kind(),
            format!("failed to write '{}': {err}", out_path.display()),
        )
    })?;

    Ok(())
}

fn emit_build_fingerprint(manifest_dir: &Path) {
    let git_sha = resolve_git_sha(manifest_dir).unwrap_or_else(|| "unknown".to_owned());
    let build_time = format_utc_now();
    println!("cargo:rustc-env=SWARM_GIT_SHA={git_sha}");
    println!("cargo:rustc-env=SWARM_BUILD_TIME={build_time}");
}

fn resolve_git_sha(manifest_dir: &Path) -> Option<String> {
    let (git_dir, common_dir) = resolve_git_dirs(manifest_dir);
    let head_path = git_dir.as_ref().map(|d| d.join("HEAD"));

    if manifest_dir.join(".git/HEAD").is_file() {
        println!("cargo:rerun-if-changed=.git/HEAD");
    } else if let Some(ref hp) = head_path
        && hp.is_file()
    {
        println!("cargo:rerun-if-changed={}", hp.display());
    }

    if let Some(ref hp) = head_path
        && let Ok(head_raw) = fs::read_to_string(hp)
    {
        let trimmed = head_raw.trim();
        if let Some(ref_rel) = trimmed.strip_prefix("ref:") {
            let ref_rel = ref_rel.trim();
            if !ref_rel.is_empty() {
                if let Some(sha) = resolve_ref_sha(
                    git_dir.as_deref(),
                    common_dir.as_deref(),
                    manifest_dir,
                    ref_rel,
                ) {
                    return Some(sha);
                }
            }
        } else if let Some(short) = normalize_short_sha(trimmed) {
            return Some(short);
        }
    }

    git_rev_parse_short_head(manifest_dir)
}

fn resolve_git_dirs(manifest_dir: &Path) -> (Option<PathBuf>, Option<PathBuf>) {
    let dot_git = manifest_dir.join(".git");
    if dot_git.is_dir() {
        return (Some(dot_git.clone()), Some(dot_git));
    }
    if dot_git.is_file()
        && let Ok(raw) = fs::read_to_string(&dot_git)
        && let Some(rest) = raw.trim().strip_prefix("gitdir:")
    {
        let target = PathBuf::from(rest.trim());
        let git_dir = if target.is_absolute() {
            target
        } else {
            manifest_dir.join(target)
        };
        let common_dir = fs::read_to_string(git_dir.join("commondir"))
            .ok()
            .map_or_else(
                || git_dir.clone(),
                |c| {
                    let p = PathBuf::from(c.trim());
                    if p.is_absolute() { p } else { git_dir.join(p) }
                },
            );
        return (Some(git_dir), Some(common_dir));
    }
    (None, None)
}

fn resolve_ref_sha(
    git_dir: Option<&Path>,
    common_dir: Option<&Path>,
    manifest_dir: &Path,
    ref_rel: &str,
) -> Option<String> {
    let mut candidates = Vec::new();
    if let Some(gd) = git_dir {
        candidates.push(gd.join(ref_rel));
    }
    if let Some(cd) = common_dir
        && Some(cd) != git_dir
    {
        candidates.push(cd.join(ref_rel));
    }
    for ref_file in candidates {
        if ref_file.is_file() {
            let rerun_path = ref_file.strip_prefix(manifest_dir).map_or_else(
                |_| ref_file.display().to_string(),
                |r| r.display().to_string(),
            );
            println!("cargo:rerun-if-changed={rerun_path}");
            if let Ok(raw) = fs::read_to_string(&ref_file)
                && let Some(short) = normalize_short_sha(raw.trim())
            {
                return Some(short);
            }
        }
    }

    if let Some(cd) = common_dir {
        let packed = cd.join("packed-refs");
        if packed.is_file() {
            let rerun_path = packed.strip_prefix(manifest_dir).map_or_else(
                |_| packed.display().to_string(),
                |r| r.display().to_string(),
            );
            println!("cargo:rerun-if-changed={rerun_path}");
            if let Ok(raw) = fs::read_to_string(&packed) {
                for line in raw.lines() {
                    let line = line.trim();
                    if line.is_empty() || line.starts_with('#') || line.starts_with('^') {
                        continue;
                    }
                    if let Some((sha, name)) = line.split_once(' ')
                        && name.trim() == ref_rel
                        && let Some(short) = normalize_short_sha(sha.trim())
                    {
                        return Some(short);
                    }
                }
            }
        }
    }
    None
}

fn normalize_short_sha(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.len() >= 7 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(trimmed[..7].to_ascii_lowercase())
    } else {
        None
    }
}

fn git_rev_parse_short_head(manifest_dir: &Path) -> Option<String> {
    let out = Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .current_dir(manifest_dir)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if sha.is_empty() { None } else { Some(sha) }
}

fn format_utc_now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let days = secs / 86_400;
    let rem = secs % 86_400;
    let hour = rem / 3_600;
    let min = (rem % 3_600) / 60;
    let sec = rem % 60;

    // Howard Hinnant's civil-from-days conversion for non-negative Unix days (1970-01-01+).
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + u64::from(month <= 2);

    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}Z")
}
