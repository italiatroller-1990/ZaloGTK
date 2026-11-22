//! Conversation-owned drafts and send bookkeeping. A send snapshots a revision;
//! its completion cannot erase text or a reply edited while the request ran.

use crate::pending::PendingList;
use zca_rust::ZaloMessage;

#[derive(Clone)]
pub struct TextSend {
    pub id: u64,
    pub text: String,
    pub reply: Option<ZaloMessage>,
    revision: u64,
}

pub struct ComposerState {
    pub draft: String,
    pub reply: Option<ZaloMessage>,
    pub pending: PendingList,
    pub previews: std::collections::HashMap<u64, gtk4::gdk::Texture>,
    revision: u64,
    next_send: u64,
    sending: Option<TextSend>,
}

impl Default for ComposerState {
    fn default() -> Self {
        Self {
            draft: String::new(),
            reply: None,
            pending: PendingList::new(10),
            previews: Default::default(),
            revision: 0,
            next_send: 0,
            sending: None,
        }
    }
}

impl ComposerState {
    pub fn cancel_inflight(&mut self) {
        self.sending = None;
        let uploading: Vec<_> = self
            .pending
            .items()
            .iter()
            .filter(|a| matches!(a.state, crate::pending::PendingState::Uploading))
            .map(|a| a.id)
            .collect();
        for id in uploading {
            self.pending.set_state(
                id,
                crate::pending::PendingState::Failed("Session changed; send again to retry".into()),
            );
        }
    }
    pub fn set_draft(&mut self, draft: String) {
        if self.draft != draft {
            self.draft = draft;
            self.revision += 1;
        }
    }

    pub fn set_reply(&mut self, reply: Option<ZaloMessage>) {
        self.reply = reply;
        self.revision += 1;
    }

    pub fn begin_send(&mut self, thread_id: &str) -> Result<Option<TextSend>, String> {
        if self.sending.is_some() || self.draft.trim().is_empty() {
            return Ok(None);
        }
        if self
            .reply
            .as_ref()
            .is_some_and(|m| m.thread_id != thread_id)
        {
            return Err("The reply belongs to a different conversation".into());
        }
        self.next_send += 1;
        let send = TextSend {
            id: self.next_send,
            text: self.draft.clone(),
            reply: self.reply.clone(),
            revision: self.revision,
        };
        self.sending = Some(send.clone());
        Ok(Some(send))
    }

    pub fn finish_send(&mut self, id: u64, success: bool) -> bool {
        if self.sending.as_ref().is_none_or(|send| send.id != id) {
            return false;
        }
        let send = self.sending.take().expect("matching send");
        if success && self.revision == send.revision {
            self.draft.clear();
            self.reply = None;
            self.revision += 1;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn reply(thread: &str) -> ZaloMessage {
        ZaloMessage::from_json(&serde_json::json!({"uidFrom":"friend", "idTo":"me", "msgId":"quote", "ts":1, "msgType":"webchat", "content":"quoted"}), zca_rust::ThreadType::User, "me").map(|mut m| { m.thread_id = thread.into(); m }).unwrap()
    }

    #[test]
    fn conversations_keep_drafts_replies_attachments_and_upload_states_separate() {
        let mut a = ComposerState::default();
        let mut b = ComposerState::default();
        a.set_draft("Alice draft".into());
        a.set_reply(Some(reply("a")));
        let attachment = a
            .pending
            .add("a.txt".into(), "text/plain".into(), vec![1], 10)
            .unwrap();
        a.pending
            .set_state(attachment, crate::pending::PendingState::Uploading);
        b.set_draft("Bob draft".into());
        b.set_reply(Some(reply("b")));
        let send = a.begin_send("a").unwrap().unwrap();
        assert!(
            a.begin_send("a").unwrap().is_none(),
            "double Enter must not duplicate text"
        );
        a.finish_send(send.id, false);
        assert_eq!(a.draft, "Alice draft");
        assert_eq!(a.reply.as_ref().unwrap().thread_id, "a");
        assert!(matches!(
            a.pending.get(attachment).unwrap().state,
            crate::pending::PendingState::Uploading
        ));
        let retry = a.begin_send("a").unwrap().unwrap();
        a.finish_send(retry.id, true);
        assert!(a.draft.is_empty());
        assert!(a.reply.is_none());
        assert_eq!(b.draft, "Bob draft");
        assert_eq!(b.reply.as_ref().unwrap().thread_id, "b");
        assert!(b.pending.is_empty());
    }

    #[test]
    fn successful_old_send_preserves_newer_edits_and_rejects_wrong_reply_thread() {
        let mut composer = ComposerState::default();
        composer.set_draft("old".into());
        composer.set_reply(Some(reply("a")));
        assert!(composer.begin_send("b").is_err());
        let send = composer.begin_send("a").unwrap().unwrap();
        composer.set_draft("new".into());
        composer.set_reply(Some(reply("a")));
        assert!(!composer.finish_send(send.id + 1, true));
        assert!(composer.finish_send(send.id, true));
        assert_eq!(composer.draft, "new");
        assert!(composer.reply.is_some());
    }
}
