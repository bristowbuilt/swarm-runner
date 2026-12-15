# Ticket: Auth Hardening for `auth_hardening`

Please harden `AuthService` in `src/lib.rs` to protect user accounts against
credential guessing and token theft:

1. Record every failed email sign-in attempt in the audit log as
   `AuditEvent::FailedSignIn { email }`.
2. To curb brute-force guessing, block the email after 3 failed attempts by
   returning `Err(AuthError::AccountLocked)` on subsequent sign-in attempts for
   that email.
3. Track rotated refresh tokens so that if a previously rotated refresh token is
   reused, `rotate_refresh_token` detects reuse, logs
   `AuditEvent::RefreshTokenReuse { user_id }`, revokes all active sessions for
   that `user_id`, and returns `Err(AuthError::TokenReuseDetected)`.

Keep the crate zero-dependency and ensure `cargo test` passes cleanly.
