//! Composer sending: text, quotes and pending attachments.

use std::cell::RefCell;
use std::rc::Rc;

use gtk4::prelude::*;
use zca_rust::ZaloMessage;

use crate::event::UiEvent;
use crate::pending::PendingState;

use super::{pending_ui, AppState};

// ================= composer =================

/// Send the text in the composer and any pending (clipboard) attachments
/// to the selected conversation.
pub(crate) fn send_current(me: &Rc<RefCell<AppState>>) {
    let payload = {
        let mut s = me.borrow_mut();
        let Some(client) = s.client.clone() else {
            return;
        };
        let Some(tid) = s.selected.clone() else {
            return;
        };
        let Some(ttype) = s.threads.get(&tid).map(|t| t.thread_type) else {
            return;
        };
        s.save_composer_draft();
        let composer = s.composers.entry(tid.clone()).or_default();
        let send = match composer.begin_send(&tid) {
            Ok(send) => send,
            Err(error) => {
                s.set_status(&error);
                return;
            }
        };
        let pending: Vec<_> = composer
            .pending
            .unsent_ids()
            .into_iter()
            .filter_map(|id| {
                let attachment = composer.pending.get(id)?;
                let result = (id, attachment.name.clone(), attachment.bytes.clone());
                composer.pending.set_state(id, PendingState::Uploading);
                Some(result)
            })
            .collect();
        (
            tid,
            ttype,
            s.tx.clone(),
            s.rt.clone(),
            client,
            s.own_uid.clone(),
            send,
            pending,
        )
    };
    let (tid, ttype, tx, rt, client, own_uid, send, pending) = payload;
    pending_ui::render_pending(me);
    for (id, name, bytes) in pending {
        let client = client.clone();
        let tx = tx.clone();
        let tid = tid.clone();
        rt.spawn(async move {
            let upload = zca_rust::Upload::bytes(name, bytes.to_vec());
            match client.send_attachment(&tid, ttype, upload, "").await {
                Ok(sent) => {
                    let _ = tx.unbounded_send(UiEvent::AttachmentSent {
                        thread_id: tid,
                        id,
                        file_name: sent.file_name,
                    });
                }
                Err(e) => {
                    let _ = tx.unbounded_send(UiEvent::AttachmentSendFailed {
                        thread_id: tid,
                        id,
                        reason: e.to_string(),
                    });
                }
            }
        });
    }
    let Some(send) = send else { return };
    let text = send.text;
    let reply_to = send.reply;
    let send_id = send.id;
    rt.spawn(async move {
        let send_result = match reply_to.as_ref() {
            Some(target) => {
                client
                    .send_quote(&tid, ttype, &text, &target.reference())
                    .await
            }
            None => client.send_text(&tid, ttype, &text).await,
        };
        match send_result {
            Ok(sent) => {
                // Clear the composer only now that the send succeeded.
                let _ = tx.unbounded_send(UiEvent::SendSucceeded {
                    thread_id: tid.clone(),
                    send_id,
                });
                // Show our own message right away; the server echo dedupes
                // against it in the ingest path (same msg id). Without an
                // id we wait for the echo.
                if let Some(msg_id) = sent.msg_id.filter(|id| !id.is_empty()) {
                    let quote = reply_to.as_ref().map(|q| zca_rust::Quote {
                        owner_id: Some(q.uid_from.clone()),
                        from_name: Some(q.d_name.clone()),
                        text: match &q.content {
                            zca_rust::Content::Text(t) => Some(t.clone()),
                            _ => None,
                        },
                        msg_id: Some(q.msg_id.clone()),
                        cli_msg_id: Some(q.cli_msg_id.clone()),
                    });
                    let msg = ZaloMessage {
                        msg_id,
                        cli_msg_id: sent.client_id.to_string(),
                        uid_from: own_uid,
                        id_to: tid.clone(),
                        d_name: String::new(),
                        ts: chrono::Utc::now().timestamp_millis(),
                        msg_type: "webchat".into(),
                        thread_id: tid.clone(),
                        thread_type: ttype,
                        is_self: true,
                        content: zca_rust::Content::Text(text),
                        quote,
                        mentions: Vec::new(),
                        mentions_me: false,
                        ttl: 0,
                        property_ext: serde_json::Value::Null,
                        raw: sent.raw,
                    };
                    let _ = tx.unbounded_send(UiEvent::Message(std::boxed::Box::new(msg)));
                }
            }
            Err(e) => {
                // Restore the draft if the user hasn't typed anything newer.
                let _ = tx.unbounded_send(UiEvent::SendFailed {
                    thread_id: tid,
                    send_id,
                    reason: e.to_string(),
                });
            }
        }
    });
}

impl AppState {
    pub(super) fn composer_sender(&self) -> Option<crate::session_scope::Sender> {
        self.selected.as_ref().map(|tid| self.tx.for_thread(tid))
    }

    pub(super) fn save_composer_draft(&mut self) {
        if let (Some(tid), Some(main)) = (&self.selected, &self.main) {
            self.composers
                .entry(tid.clone())
                .or_default()
                .set_draft(main.entry.text().to_string());
        }
    }

    pub(super) fn restore_composer(&self) {
        let Some(main) = &self.main else { return };
        let composer = self
            .selected
            .as_ref()
            .and_then(|tid| self.composers.get(tid));
        let draft = composer.map(|c| c.draft.as_str()).unwrap_or("");
        self.restoring_composer.set(true);
        if main.entry.text() != draft {
            main.entry.set_text(draft);
        }
        self.restoring_composer.set(false);
        if let Some(reply) = composer.and_then(|c| c.reply.as_ref()) {
            let sender = if reply.is_self { "You" } else { &reply.d_name };
            main.reply_label.set_text(&format!(
                "Replying to {sender}: {}",
                super::preview_text(&reply.content, reply.is_self)
            ));
            main.reply_banner.set_visible(true);
        } else {
            main.reply_banner.set_visible(false);
        }
        pending_ui::render_pending_state(self);
    }
}
