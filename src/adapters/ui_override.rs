//! Serve the UI pages from disk instead of the copies baked into the binary.
//!
//! Set `SWARM_RUNNER_UI_DIR` to a directory laid out like the repo's `ui/` folder
//! (`hub/index.tmpl.html` plus partials, and `index.html`). Each page load then re-reads that
//! directory, so a UI edit shows up on browser refresh with no rebuild or restart.
//!
//! The directory comes only from the process environment, is read once when the router is
//! built, and only the assembled page is served: nothing in a request selects a path. If the
//! override is unset the embedded page is served. If the override is set but missing,
//! unreadable, empty or has a symlink under `hub/` (refused so a link loop cannot recurse), the
//! embedded page is served unchanged and a log line says why. The folder is the owner's own, so
//! this is not a sandbox: whoever can write it already chooses what the page says.

use std::borrow::Cow;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::response::Html;
use axum::routing::{MethodRouter, get};

use crate::adapters::hub_assembly::assemble_hub;

pub const UI_DIR_ENV: &str = "SWARM_RUNNER_UI_DIR";

/// The override directory from `SWARM_RUNNER_UI_DIR`, if set to a non-empty value.
pub fn ui_dir_from_env() -> Option<PathBuf> {
    std::env::var_os(UI_DIR_ENV)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Whether a fallback `reason` is news for this page: true when it differs from the last one
/// logged. `last` is cleared when the page next loads cleanly, so breaking the same file twice
/// in one editing session is reported twice, while a page that stays broken logs once even
/// though it is re-read on every request.
fn is_new_reason(last: &mut Option<String>, reason: &str) -> bool {
    if last.as_deref() == Some(reason) {
        return false;
    }
    *last = Some(reason.to_owned());
    true
}

/// An empty page is a broken override (for example a file caught mid-save), not a page to serve.
fn reject_empty(html: String) -> std::io::Result<String> {
    if html.trim().is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "page is empty",
        ));
    }
    Ok(html)
}

/// `GET` route serving the Hub page: assembled from `<ui_dir>/hub` on every request when an
/// override is given, otherwise (or on any failure) the embedded `embedded` page.
pub fn hub_page_route<S>(ui_dir: Option<PathBuf>, embedded: &'static str) -> MethodRouter<S>
where
    S: Clone + Send + Sync + 'static,
{
    page_route(ui_dir, embedded, "hub/", |dir| {
        assemble_hub(&dir.join("hub"))
    })
}

/// `GET` route serving the single-file board page from `<ui_dir>/index.html`, with the same
/// fallback rules as [`hub_page_route`].
pub fn board_page_route<S>(ui_dir: Option<PathBuf>, embedded: &'static str) -> MethodRouter<S>
where
    S: Clone + Send + Sync + 'static,
{
    page_route(ui_dir, embedded, "index.html", |dir| {
        fs::read_to_string(dir.join("index.html"))
    })
}

/// `what` names the part of the override this page reads, so the log says which one failed.
fn page_route<S, F>(
    ui_dir: Option<PathBuf>,
    embedded: &'static str,
    what: &'static str,
    load: F,
) -> MethodRouter<S>
where
    S: Clone + Send + Sync + 'static,
    F: Fn(&Path) -> std::io::Result<String> + Send + Sync + 'static,
{
    let Some(dir) = ui_dir else {
        return get(move || async move { Html(Cow::Borrowed(embedded)) });
    };
    let dir: Arc<Path> = dir.into();
    let load = Arc::new(load);
    let last_logged = Arc::new(Mutex::new(None::<String>));
    get(move || {
        let dir = Arc::clone(&dir);
        let load = Arc::clone(&load);
        let last_logged = Arc::clone(&last_logged);
        async move {
            let shown = dir.display().to_string();
            let loaded =
                tokio::task::spawn_blocking(move || load(&dir).and_then(reject_empty)).await;
            let failure = match loaded {
                Ok(Ok(html)) => {
                    if let Ok(mut last) = last_logged.lock() {
                        *last = None;
                    }
                    return Html(Cow::Owned(html));
                }
                Ok(Err(err)) => err.to_string(),
                Err(_) => "page load task failed".to_owned(),
            };
            let reason = format!("{UI_DIR_ENV}={shown}: {what}: {failure}");
            // Logged at `error` so it shows under the default filter (`RUST_LOG` unset).
            if last_logged
                .lock()
                .map_or(true, |mut last| is_new_reason(&mut last, &reason))
            {
                tracing::error!("{reason}; serving embedded UI instead");
            }
            Html(Cow::Borrowed(embedded))
        }
    })
}

#[cfg(test)]
mod tests {
    use super::is_new_reason;

    #[test]
    fn fallback_is_logged_once_until_the_page_recovers() {
        let mut last = None;
        assert!(is_new_reason(&mut last, "broken"));
        assert!(!is_new_reason(&mut last, "broken"));
        assert!(is_new_reason(&mut last, "broken differently"));
        last = None; // what a clean load does
        assert!(is_new_reason(&mut last, "broken"));
    }
}
