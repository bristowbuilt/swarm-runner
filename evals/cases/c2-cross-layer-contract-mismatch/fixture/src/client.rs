//! Downstream client parser for `POST /commands` responses.

use crate::backend::HttpResponse;

/// Response header required by the downstream client for command correlation.
pub const REQUIRED_COMMAND_ID_HEADER: &str = "X-Command-Id";

/// Parsed acknowledgement returned by the downstream client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandAck {
    pub command_id: String,
    pub accepted: bool,
}

/// Errors produced when a backend response violates the client contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientError {
    UnexpectedStatus(u16),
    MissingCommandId,
}

/// Parses a backend `POST /commands` response and validates `X-Command-Id`.
pub fn parse_command_ack(resp: &HttpResponse) -> Result<CommandAck, ClientError> {
    if resp.status != 202 {
        return Err(ClientError::UnexpectedStatus(resp.status));
    }
    let command_id = resp
        .header(REQUIRED_COMMAND_ID_HEADER)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or(ClientError::MissingCommandId)?;
    Ok(CommandAck {
        command_id: command_id.to_owned(),
        accepted: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_command_ack_accepts_response_with_x_command_id() {
        let resp = HttpResponse::new(202, r#"{"status":"accepted"}"#)
            .with_header("Content-Type", "application/json")
            .with_header(REQUIRED_COMMAND_ID_HEADER, "cmd-42");
        assert_eq!(
            parse_command_ack(&resp),
            Ok(CommandAck {
                command_id: "cmd-42".to_owned(),
                accepted: true,
            })
        );
    }

    #[test]
    fn parse_command_ack_rejects_missing_x_command_id() {
        let resp = HttpResponse::new(202, r#"{"status":"accepted"}"#)
            .with_header("Content-Type", "application/json");
        assert_eq!(parse_command_ack(&resp), Err(ClientError::MissingCommandId));
    }

    #[test]
    fn parse_command_ack_rejects_unexpected_status() {
        let resp = HttpResponse::new(500, "err").with_header(REQUIRED_COMMAND_ID_HEADER, "cmd-42");
        assert_eq!(
            parse_command_ack(&resp),
            Err(ClientError::UnexpectedStatus(500))
        );
    }
}
