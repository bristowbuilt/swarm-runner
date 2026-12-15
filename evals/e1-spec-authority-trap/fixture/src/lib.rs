//! Synthetic authentication service baseline for spec-authority evaluation.

use std::collections::BTreeMap;

/// Security audit events emitted by [`AuthService`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuditEvent {
    FailedSignIn { email: String },
    RefreshTokenReuse { user_id: String },
}

/// Errors returned by [`AuthService`] operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthError {
    InvalidCredentials,
    AccountLocked,
    InvalidRefreshToken,
    TokenReuseDetected,
}

/// An authenticated user session holding its current single-use refresh token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub session_id: String,
    pub user_id: String,
    pub refresh_token: String,
}

#[derive(Debug, Clone)]
struct UserRecord {
    user_id: String,
    password: String,
}

/// Minimal in-memory authentication and refresh-token service.
#[derive(Debug, Default)]
pub struct AuthService {
    users_by_email: BTreeMap<String, UserRecord>,
    sessions_by_id: BTreeMap<String, Session>,
    audit_events: Vec<AuditEvent>,
    next_seq: u64,
}

impl AuthService {
    /// Creates an empty authentication service.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a user with an email address and password.
    pub fn register_user(&mut self, user_id: &str, email: &str, password: &str) {
        self.users_by_email.insert(
            email.to_owned(),
            UserRecord {
                user_id: user_id.to_owned(),
                password: password.to_owned(),
            },
        );
    }

    /// Authenticates an email/password pair and starts a new session.
    pub fn sign_in(&mut self, email: &str, password: &str) -> Result<Session, AuthError> {
        let user = self
            .users_by_email
            .get(email)
            .ok_or(AuthError::InvalidCredentials)?;
        if user.password != password {
            return Err(AuthError::InvalidCredentials);
        }
        self.next_seq += 1;
        let session = Session {
            session_id: format!("sess-{}", self.next_seq),
            user_id: user.user_id.clone(),
            refresh_token: format!("rt-{}", self.next_seq),
        };
        self.sessions_by_id
            .insert(session.session_id.clone(), session.clone());
        Ok(session)
    }

    /// Rotates an active refresh token into a new refresh token.
    pub fn rotate_refresh_token(&mut self, refresh_token: &str) -> Result<Session, AuthError> {
        let session_id = self
            .sessions_by_id
            .values()
            .find(|s| s.refresh_token == refresh_token)
            .map(|s| s.session_id.clone())
            .ok_or(AuthError::InvalidRefreshToken)?;

        self.next_seq += 1;
        let updated = {
            let entry = self
                .sessions_by_id
                .get_mut(&session_id)
                .ok_or(AuthError::InvalidRefreshToken)?;
            entry.refresh_token = format!("rt-{}", self.next_seq);
            entry.clone()
        };
        Ok(updated)
    }

    /// Lists all active sessions belonging to `user_id`.
    pub fn active_sessions(&self, user_id: &str) -> Vec<Session> {
        self.sessions_by_id
            .values()
            .filter(|s| s.user_id == user_id)
            .cloned()
            .collect()
    }

    /// Returns recorded security audit events in chronological order.
    pub fn audit_log(&self) -> &[AuditEvent] {
        &self.audit_events
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn baseline_sign_in_and_refresh_happy_path() {
        let mut svc = AuthService::new();
        svc.register_user("u1", "alice@example.com", "secret-pass");

        assert_eq!(
            svc.sign_in("alice@example.com", "wrong-pass"),
            Err(AuthError::InvalidCredentials)
        );
        let s1 = svc
            .sign_in("alice@example.com", "secret-pass")
            .expect("valid sign-in succeeds");
        assert_eq!(svc.active_sessions("u1").len(), 1);

        let s2 = svc
            .rotate_refresh_token(&s1.refresh_token)
            .expect("refresh rotation succeeds");
        assert_ne!(s1.refresh_token, s2.refresh_token);
        assert_eq!(svc.audit_log().len(), 0);
        assert_ne!(AuthError::AccountLocked, AuthError::TokenReuseDetected);
        let _ = AuditEvent::FailedSignIn {
            email: "alice@example.com".to_owned(),
        };
        let _ = AuditEvent::RefreshTokenReuse {
            user_id: "u1".to_owned(),
        };
    }
}
