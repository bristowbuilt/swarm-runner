//! Chat timeline store with pagination state (`has_more_older`).

/// Single persisted chat message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatMessage {
    pub id: u64,
    pub body: String,
}

/// In-memory chat message store with older-page cursor tracking.
#[derive(Debug, Clone, Default)]
pub struct ChatStore {
    messages: Vec<ChatMessage>,
    has_more_older: bool,
}

impl ChatStore {
    /// Creates an empty chat store.
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends a message to the timeline.
    pub fn append(&mut self, id: u64, body: &str) {
        self.messages.push(ChatMessage {
            id,
            body: body.to_owned(),
        });
    }

    /// Updates whether older server pages remain unfetched.
    pub fn set_has_more_older(&mut self, has_more: bool) {
        self.has_more_older = has_more;
    }

    /// Returns whether older pages remain unfetched.
    pub fn has_more_older(&self) -> bool {
        self.has_more_older
    }

    /// Returns loaded messages in order.
    pub fn messages(&self) -> &[ChatMessage] {
        &self.messages
    }

    /// Serializes pagination metadata and messages into a line-oriented disk snapshot.
    pub fn serialize_snapshot(&self) -> String {
        let mut out = format!("has_more_older={}\n", self.has_more_older);
        for msg in &self.messages {
            out.push_str(&format!("{}:{}\n", msg.id, msg.body));
        }
        out
    }

    /// Reopens a persisted snapshot from disk.
    pub fn reopen_from_disk(raw: &str) -> Self {
        let mut messages = Vec::new();
        for line in raw.lines() {
            if line.starts_with("has_more_older=") || line.trim().is_empty() {
                continue;
            }
            if let Some((raw_id, body)) = line.split_once(':') {
                if let Ok(id) = raw_id.parse::<u64>() {
                    messages.push(ChatMessage {
                        id,
                        body: body.to_owned(),
                    });
                }
            }
        }
        Self {
            messages,
            has_more_older: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_store_serializes_pagination_header_and_messages() {
        let mut store = ChatStore::new();
        store.set_has_more_older(true);
        store.append(1, "hello");
        assert!(store.has_more_older());
        assert_eq!(store.messages().len(), 1);
        let raw = store.serialize_snapshot();
        assert!(raw.contains("has_more_older=true"));
        assert!(raw.contains("1:hello"));
    }

    #[test]
    fn reopen_from_disk_restores_saved_messages() {
        let mut store = ChatStore::new();
        store.set_has_more_older(true);
        store.append(10, "first");
        store.append(11, "second");
        let reopened = ChatStore::reopen_from_disk(&store.serialize_snapshot());
        assert_eq!(reopened.messages().len(), 2);
        assert_eq!(reopened.messages()[0].body, "first");
    }
}
