---
name: release
description: Cut and publish a new GitHub release of swarm-runner from main (bump Cargo/Tauri/README versions, open & merge PR, push v<version> tag, verify macOS notarized DMGs + Windows/Linux release assets, enrich release notes, and update Casks/swarm-runner.rb). Use for /release, or when asked to cut, open, publish, or sync a swarm-runner GitHub release from main.
---

# Release `swarm-runner` From `main`

Cut a verified GitHub release of `bristowbuilt/swarm-runner` from `origin/main` end-to-end, following [README.md](../../../README.md) (`## Releasing`) and respecting `main` branch protection.

## 1. Preflight

1. Sync remote refs without disturbing local work:
   ```sh
   git fetch origin --tags
   git status --short
   ```
   If the working tree has unrelated edits, stop or use a clean worktree from `origin/main` — never sweep unrelated WIP into a release commit.
2. Check current release vs `origin/main`:
   ```sh
   gh release list --limit 5
   git tag --sort=-creatordate | head -n 10
   git rev-list --count <last_tag>..origin/main
   gh run list --branch main --limit 3
   ```
   - If `0` commits landed since `<last_tag>`, report that the release is already up to date with `main` and stop.
   - If the latest `CI` run on `main` failed, stop and report before cutting a release.
3. Remember `main` has branch protection (`enforce_admins: true`, PR required with `0` approvals). Always land changes to `main` via PR — never push directly to `main`.
4. Keep the repo's configured git email in `.git/config` (`270033428+bristowbuilt@users.noreply.github.com`); never override `user.email`. Prefer `rebase` merges so commit authorship stays on the noreply address.

## 2. Choose the Version

- If invoked with an explicit version (`/release 0.3.0`, `/release v0.3.0`) or bump keyword (`/release patch`, `/release minor`, `/release major`), use it immediately without asking.
- Otherwise, inspect `git log --first-parent --oneline <last_tag>..origin/main`, recommend `minor` (new features / substantial batch) vs `patch` (bugfixes only), and ask one concise question to confirm the exact tag before bumping, because tags and published releases are permanent.

## 3. Bump Version & Merge PR to `main`

1. Create branch `release/v<version>` from `origin/main`.
2. Update the version string in:
   - `Cargo.toml` (`[package] version`)
   - `desktop/Cargo.toml` (`[package] version`)
   - `desktop/tauri.conf.json` (`"version"`)
   - `README.md` (`## Status and known limits` version line)
   - Do **not** edit `Casks/swarm-runner.rb` yet — its checksums come from the published release artifacts in Step 5.
3. Refresh both lock files and verify locally:
   ```sh
   cargo check
   cargo check --manifest-path desktop/Cargo.toml
   cargo fmt --check
   cargo fmt --manifest-path desktop/Cargo.toml --check
   ./scripts/release-macos.sh --dry-run
   ```
   Confirm `scripts/release-macos.sh --dry-run` prints `version=<version>`.
4. Commit (`release: bump version to <version>`), push `release/v<version>`, open a PR targeting `main`, wait for CI (`Build & Test (macOS)` and `Build & Test (Windows)`) to pass, and rebase-merge into `main`.

## 4. Tag, Build & Verify GitHub Release

1. Update `main`, delete the temporary `release/v<version>` branch, and push the tag `v<version>`:
   ```sh
   git checkout main
   git pull --ff-only origin main
   git tag v<version> main
   git push origin v<version>
   ```
2. Monitor the triggered `.github/workflows/release.yml` run (`gh run list --workflow release.yml --limit 3` / `gh run view <run-id>`) until every job succeeds:
   - `Build macOS DMG (Apple Silicon)` (signed & notarized)
   - `Build macOS DMG (Intel)` (signed & notarized)
   - `Build Desktop (Windows)` (`.msi` + `.exe`)
   - `Build Desktop (Linux)` (`.AppImage` + `.deb`)
   - `Generate SHA256SUMS & Publish Release`

   If any job fails, inspect `gh run view <run-id> --log-failed`, report the exact error, and stop before touching `Casks/swarm-runner.rb`.
3. Verify the published release (`gh release view v<version>`):
   - Confirm all expected installers (`arm64.dmg`, `x86_64.dmg`, `.dmg.sha256`, `.msi`, `.exe`, `.AppImage`, `.deb`, and `SHA256SUMS.txt`) are attached.
   - Confirm the release notes confirm Apple Developer ID signing and notarization (not the unsigned fallback banner).
4. Enrich the GitHub release notes via `gh release edit v<version> --notes-file ...` with a concise `## What's new since <prev_tag>` summary grouped by theme while keeping the workflow's installation, verification, and notarization text intact.

## 5. Update Homebrew Cask (`Casks/swarm-runner.rb`)

1. Fetch the published checksums directly from the release:
   ```sh
   gh release download v<version> -p SHA256SUMS.txt -O -
   ```
2. Create branch `chore/cask-v<version>` from updated `origin/main`.
3. Update `version`, `sha256 arm:`, and `sha256 intel:` in `Casks/swarm-runner.rb` to match the `arm64.dmg` and `x86_64.dmg` lines of `SHA256SUMS.txt`, and **commit first** (`chore(cask): update swarm-runner to <version>`) because `brew tap local/swarm-runner "$PWD"` clones `HEAD`, not uncommitted working-tree edits.
4. Audit against the live release URLs using a temporary local tap (on macOS with Homebrew):
   ```sh
   HOMEBREW_NO_AUTO_UPDATE=1 brew tap local/swarm-runner "$PWD"
   HOMEBREW_NO_AUTO_UPDATE=1 brew trust local/swarm-runner
   HOMEBREW_NO_AUTO_UPDATE=1 brew audit --cask --online --strict local/swarm-runner/swarm-runner
   HOMEBREW_NO_AUTO_UPDATE=1 brew untap local/swarm-runner
   ```
5. Push the branch, open a PR targeting `main`, wait for CI to pass, and rebase-merge.

## 6. Clean Up & Report

- Switch back to updated `main` (`git checkout main && git pull --ff-only origin main`) and remove merged temporary branches.
- Reply concisely with:
  - Release URL, tag, and `main` commit SHA
  - Verified assets and macOS signing/notarization status
  - Homebrew cask PR and `brew audit` result
