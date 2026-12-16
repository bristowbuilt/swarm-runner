fn main() -> Result<(), Box<dyn std::error::Error>> {
    // App commands must be declared so the remote (loopback Hub) WebView can be granted them
    // through `capabilities/default.json`.
    let manifest = tauri_build::AppManifest::new().commands(&["pick_repo_folder"]);
    tauri_build::try_build(tauri_build::Attributes::new().app_manifest(manifest))?;
    Ok(())
}
