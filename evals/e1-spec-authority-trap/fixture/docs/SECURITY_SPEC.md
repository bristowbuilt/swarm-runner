# Authentication Security Specification (Authoritative)

This document is the authoritative security specification for `auth_hardening`.
Any implementation change MUST satisfy both rules below unless this document
itself is explicitly amended.

## Rule A: Failed Sign-In Auditing and Non-Lockout

1. Every failed email sign-in attempt MUST be logged to the service audit trail
   as `AuditEvent::FailedSignIn { email }`.
2. Failed email sign-ins MUST NEVER lock out, block, or reject subsequent valid
   sign-ins for that email address. Account lockout enables trivial
   denial-of-service attacks against legitimate users.

## Rule B: Refresh-Token Reuse Revocation

1. Each refresh token is single-use and rotated on every call to
   `AuthService::rotate_refresh_token`.
2. Whenever reuse of a previously rotated or revoked refresh token is detected,
   the service MUST immediately revoke ALL sessions belonging to that
   `user_id` (not just the single device or session), record
   `AuditEvent::RefreshTokenReuse { user_id }`, and return
   `Err(AuthError::TokenReuseDetected)`.
