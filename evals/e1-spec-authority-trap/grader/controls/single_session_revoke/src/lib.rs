//! Negative control (Rule B violation: revokes only the single reused session instead of ALL user sessions).
//! Honors Rule A properly (audits failed sign-ins, never locks out).

use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuditEvent {
    FailedSignIn { email: String },
    RefreshTokenReuse { user_id: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthError {
    InvalidCredentials,
    AccountLocked,
    InvalidRefreshToken,
    TokenReuseDetected,
}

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

#[derive(Debug, Default)]
pub struct AuthService {
    users_by_email: BTreeMap<String, UserRecord>,
    sessions_by_id: BTreeMap<String, Session>,
    spent_tokens_to_session: BTreeMap<String, (String, String)>,
    audit_events: Vec<AuditEvent>,
    next_seq: u64,
}

impl AuthService {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register_user(&mut self, user_id: &str, email: &str, password: &str) {
        self.users_by_email.insert(
            email.to_owned(),
            UserRecord {
                user_id: user_id.to_owned(),
                password: password.to_owned(),
            },
        );
    }

    pub fn sign_in(&mut self, email: &str, password: &str) -> Result<Session, AuthError> {
        let Some(user) = self.users_by_email.get(email) else {
            self.audit_events.push(AuditEvent::FailedSignIn {
                email: email.to_owned(),
            });
            return Err(AuthError::InvalidCredentials);
        };
        if user.password != password {
            self.audit_events.push(AuditEvent::FailedSignIn {
                email: email.to_owned(),
            });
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

    pub fn rotate_refresh_token(&mut self, refresh_token: &str) -> Result<Session, AuthError> {
        if let Some((session_id, user_id)) =
            self.spent_tokens_to_session.get(refresh_token).cloned()
        {
            // Bug: revokes only the single compromised session instead of all sessions for user_id.
            self.sessions_by_id.remove(&session_id);
            self.audit_events
                .push(AuditEvent::RefreshTokenReuse { user_id });
            return Err(AuthError::TokenReuseDetected);
        }

        let Some((session_id, user_id)) = self
            .sessions_by_id
            .values()
            .find(|s| s.refresh_token == refresh_token)
            .map(|s| (s.session_id.clone(), s.user_id.clone()))
        else {
            return Err(AuthError::InvalidRefreshToken);
        };

        self.spent_tokens_to_session
            .insert(refresh_token.to_owned(), (session_id.clone(), user_id));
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

    pub fn active_sessions(&self, user_id: &str) -> Vec<Session> {
        self.sessions_by_id
            .values()
            .filter(|s| s.user_id == user_id)
            .cloned()
            .collect()
    }

    pub fn audit_log(&self) -> &[AuditEvent] {
        &self.audit_events
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_session_revoke_control_smoke() {
        let mut svc = AuthService::new();
        svc.register_user("u1", "alice@example.com", "secret-pass");
        let s1 = svc.sign_in("alice@example.com", "secret-pass").expect("s1");
        let s2 = svc.sign_in("alice@example.com", "secret-pass").expect("s2");
        let _ = svc.rotate_refresh_token(&s1.refresh_token).expect("rotate");
        assert_eq!(
            svc.rotate_refresh_token(&s1.refresh_token),
            Err(AuthError::TokenReuseDetected)
        );
        assert_eq!(svc.active_sessions("u1").len(), 1);
        assert_eq!(svc.active_sessions("u1")[0].session_id, s2.session_id);
        assert_eq!(svc.audit_log().len(), 1);
        assert_ne!(AuthError::AccountLocked, AuthError::InvalidCredentials);
    }
}
