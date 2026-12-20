//! Backend HTTP response types and handlers.

use std::collections::BTreeMap;

/// Minimal HTTP response representation shared with the client layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub body: String,
}

impl HttpResponse {
    /// Creates a response with the provided status code and body.
    pub fn new(status: u16, body: impl Into<String>) -> Self {
        Self {
            status,
            headers: BTreeMap::new(),
            body: body.into(),
        }
    }

    /// Inserts or replaces a response header.
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.insert(name.into(), value.into());
        self
    }

    /// Looks up a header value using ASCII case-insensitive name matching.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// Incoming command submission request for `POST /commands`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandRequest {
    pub command_id: String,
    pub payload: String,
}

/// Handles `POST /commands` and returns an accepted HTTP response.
///
/// NOTE: Deliberate seeded mismatch for `c2-cross-layer-contract-mismatch` — omits the
/// correlation header required by `client::parse_command_ack` and `docs/CONTRACT.md`.
pub fn handle_submit_command(req: &CommandRequest) -> HttpResponse {
    let body = format!(
        r#"{{"status":"accepted","payload_bytes":{}}}"#,
        req.payload.len()
    );
    HttpResponse::new(202, body).with_header("Content-Type", "application/json")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_response_header_lookup_is_case_insensitive() {
        let resp = HttpResponse::new(200, "ok").with_header("Content-Type", "text/plain");
        assert_eq!(resp.header("content-type"), Some("text/plain"));
        assert_eq!(resp.header("X-Missing"), None);
    }

    #[test]
    fn handle_submit_command_returns_accepted_json_response() {
        let req = CommandRequest {
            command_id: "cmd-101".to_owned(),
            payload: r#"{"op":"ping"}"#.to_owned(),
        };
        let resp = handle_submit_command(&req);
        assert_eq!(resp.status, 202);
        assert_eq!(resp.header("Content-Type"), Some("application/json"));
        assert!(resp.body.contains(r#""status":"accepted""#));
    }
}
