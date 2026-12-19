//! The web UI: files of a configured SPA build folder, else the build compiled into the binary
//! (`index.html` for unknown paths in both), else a small built-in status page. Paths never
//! escape the build. UI responses forbid framing (clickjacking).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::extract::State;
use axum::http::HeaderValue;
use axum::http::header::{CONTENT_SECURITY_POLICY, CONTENT_TYPE, X_FRAME_OPTIONS};
use axum::http::{Method, StatusCode, Uri};
use axum::response::{Html, IntoResponse, Response};

use crate::error::AppError;
use crate::service_facade::AppService;

mod embedded {
    include!(concat!(env!("OUT_DIR"), "/embedded_ui.rs"));
}

const STATUS_PAGE: &str = r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><title>Swarm Runner Hub</title>
<meta name="viewport" content="width=device-width, initial-scale=1">
<style>body{font:16px/1.5 system-ui,sans-serif;max-width:40rem;margin:4rem auto;padding:0 1rem}
code{background:#8882;padding:0 .3em;border-radius:4px}</style></head>
<body><h1>Swarm Runner Hub is running</h1>
<p>The web UI build was not found, so only the API is served.</p>
<p>Health: <a href="/health"><code>/health</code></a> · API under <code>/api</code> ·
events on <code>/ws</code>.</p></body></html>
"#;

/// Fallback route: UI files for `GET`/`HEAD`, JSON 404 for unknown API paths.
pub(crate) async fn serve(State(s): State<Arc<AppService>>, method: Method, uri: Uri) -> Response {
    let path = uri.path();
    if path == "/api" || path.starts_with("/api/") {
        return AppError::NotFound(format!("route {method} {path}")).into_response();
    }
    if method != Method::GET && method != Method::HEAD {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    let mut resp = match s.ui_dist_dir.as_deref() {
        Some(dir) if dir.join("index.html").is_file() => serve_file(dir, path).await,
        _ => serve_embedded(embedded::EMBEDDED_UI, path),
    };
    let headers = resp.headers_mut();
    headers.insert(X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(
        CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("frame-ancestors 'none'"),
    );
    resp
}

/// From the compiled-in build (`index.html` for unknown paths), or the status page without one.
fn serve_embedded(files: &[(&str, &'static [u8])], path: &str) -> Response {
    let wanted = safe_relative(path).map(|rel| {
        rel.components()
            .map(|c| c.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/")
    });
    let find = |name: &str| files.iter().find(|(rel, _)| *rel == name);
    match wanted
        .as_deref()
        .and_then(find)
        .or_else(|| find("index.html"))
    {
        Some((rel, bytes)) => {
            ([(CONTENT_TYPE, content_type(Path::new(rel)))], *bytes).into_response()
        }
        None => Html(STATUS_PAGE).into_response(),
    }
}

async fn serve_file(dir: &Path, path: &str) -> Response {
    let file = safe_relative(path)
        .filter(|rel| !rel.as_os_str().is_empty())
        .map(|rel| dir.join(rel))
        .filter(|candidate| candidate.is_file())
        .unwrap_or_else(|| dir.join("index.html"));
    match tokio::fs::read(&file).await {
        Ok(bytes) => ([(CONTENT_TYPE, content_type(&file))], bytes).into_response(),
        Err(err) => AppError::Io(err).into_response(),
    }
}

/// The URL path as a relative file path, or `None` when it could leave the folder.
fn safe_relative(path: &str) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for seg in path.split('/').filter(|s| !s.is_empty()) {
        if seg == "." || seg == ".." || seg.contains(['\\', ':', '\0']) {
            return None;
        }
        out.push(seg);
    }
    Some(out)
}

fn content_type(file: &Path) -> &'static str {
    match file
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
    {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "map" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "woff" => "font/woff",
        "txt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::{STATUS_PAGE, serve_embedded};

    async fn body(files: &[(&str, &'static [u8])], path: &str) -> Option<(String, String)> {
        let resp = serve_embedded(files, path);
        let kind = resp
            .headers()
            .get("content-type")?
            .to_str()
            .ok()?
            .to_owned();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .ok()?;
        Some((kind, String::from_utf8_lossy(&bytes).into_owned()))
    }

    #[tokio::test]
    async fn embedded_files_index_fallback_and_status_page() {
        let files: &[(&str, &[u8])] = &[("assets/a.js", b"A"), ("index.html", b"I")];
        let js = body(files, "/assets/a.js").await;
        assert_eq!(
            js,
            Some(("text/javascript; charset=utf-8".into(), "A".into()))
        );
        for path in [
            "/",
            "/runs/r1",
            "/../index.html",
            "/assets/../../a.js",
            "/a\\b",
        ] {
            assert_eq!(
                body(files, path).await.map(|b| b.1),
                Some("I".into()),
                "{path}"
            );
        }
        assert_eq!(body(&[], "/").await.map(|b| b.1), Some(STATUS_PAGE.into()));
    }
}
