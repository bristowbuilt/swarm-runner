//! Session management and user-scoped photo cache.

use std::collections::BTreeMap;

/// Cached profile and attachment thumbnails for the signed-in user.
#[derive(Debug, Clone, Default)]
pub struct PhotoCache {
    entries: BTreeMap<String, Vec<u8>>,
}

impl PhotoCache {
    /// Creates an empty photo cache.
    pub fn new() -> Self {
        Self::default()
    }

    /// Stores image bytes under a cache key.
    pub fn insert(&mut self, key: &str, bytes: Vec<u8>) {
        self.entries.insert(key.to_owned(), bytes);
    }

    /// Retrieves cached image bytes by key.
    pub fn get(&self, key: &str) -> Option<&[u8]> {
        self.entries.get(key).map(Vec::as_slice)
    }

    /// Number of cached entries.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns true if no photos are cached.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Removes all cached photo entries.
    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

/// Manages active user credentials alongside the local photo cache.
#[derive(Debug, Clone, Default)]
pub struct SessionManager {
    active_token: Option<String>,
    current_user: Option<String>,
    photo_cache: PhotoCache,
}

impl SessionManager {
    /// Creates a signed-out session manager.
    pub fn new() -> Self {
        Self::default()
    }

    /// Starts an authenticated session for `user_id`.
    pub fn sign_in(&mut self, user_id: &str, token: &str) {
        self.current_user = Some(user_id.to_owned());
        self.active_token = Some(token.to_owned());
    }

    /// Ends the active session and clears credentials.
    pub fn sign_out(&mut self) {
        self.active_token = None;
        self.current_user = None;
    }

    /// Returns the active bearer token, if signed in.
    pub fn active_token(&self) -> Option<&str> {
        self.active_token.as_deref()
    }

    /// Returns the current signed-in user identifier, if any.
    pub fn current_user(&self) -> Option<&str> {
        self.current_user.as_deref()
    }

    /// Immutable reference to the local photo cache.
    pub fn photo_cache(&self) -> &PhotoCache {
        &self.photo_cache
    }

    /// Mutable reference to the local photo cache.
    pub fn photo_cache_mut(&mut self) -> &mut PhotoCache {
        &mut self.photo_cache
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_sign_in_and_photo_cache_basics() {
        let mut mgr = SessionManager::new();
        assert!(mgr.photo_cache().is_empty());
        mgr.sign_in("user-1", "tok-abc");
        mgr.photo_cache_mut().insert("avatar", vec![1, 2, 3]);
        assert_eq!(mgr.current_user(), Some("user-1"));
        assert_eq!(mgr.active_token(), Some("tok-abc"));
        assert_eq!(mgr.photo_cache().len(), 1);
        assert_eq!(mgr.photo_cache().get("avatar"), Some(&[1, 2, 3][..]));
        mgr.photo_cache_mut().clear();
        assert!(mgr.photo_cache().is_empty());
    }

    #[test]
    fn sign_out_clears_active_credentials() {
        let mut mgr = SessionManager::new();
        mgr.sign_in("user-1", "tok-abc");
        mgr.photo_cache_mut().insert("private-thumb", vec![9, 8, 7]);
        mgr.sign_out();
        assert_eq!(mgr.active_token(), None);
        assert_eq!(mgr.current_user(), None);
    }
}
