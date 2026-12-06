//! Drift guard keeping `scripts/install-app.sh`'s `Info.plist` heredoc byte-for-byte
//! identical to the PDD-verified `render_macos_info_plist` contract (`INV-S3`).

use std::fs;
use std::path::Path;

use swarm_runner::core::desktop::{MacOsBundleConfig, render_macos_info_plist};

fn extract_install_script_plist_template(script: &str) -> Result<&str, String> {
    const START_MARKER: &str = r#"<?xml version="1.0" encoding="UTF-8"?>"#;
    const END_MARKER: &str = "</plist>\n";

    let start = script
        .find(START_MARKER)
        .ok_or_else(|| "scripts/install-app.sh is missing XML plist header".to_owned())?;
    let after_start = &script[start..];
    let end_rel = after_start
        .find(END_MARKER)
        .ok_or_else(|| "scripts/install-app.sh is missing closing </plist> tag".to_owned())?;
    Ok(&after_start[..end_rel + END_MARKER.len()])
}

#[test]
fn install_app_script_info_plist_matches_render_macos_info_plist() -> Result<(), String> {
    let script_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("scripts")
        .join("install-app.sh");
    let script = fs::read_to_string(&script_path)
        .map_err(|err| format!("failed to read {}: {err}", script_path.display()))?;
    let template = extract_install_script_plist_template(&script)?;

    assert!(
        template.contains("${VERSION_XML}"),
        "scripts/install-app.sh plist heredoc must interpolate ${{VERSION_XML}}"
    );

    for version in ["0.1.0", "9.8.7-rc.1"] {
        let rendered_by_script = template.replace("${VERSION_XML}", version);
        let expected = render_macos_info_plist(&MacOsBundleConfig::swarm_runner_default(version));
        assert_eq!(
            rendered_by_script, expected,
            "scripts/install-app.sh Info.plist heredoc drifted from render_macos_info_plist for version {version}"
        );
    }

    Ok(())
}
