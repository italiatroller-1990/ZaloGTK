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
        let Some(main) = &s.main else { return };
        let Some(selected) = s.selected.clone() else {
            return;
        };
        let Some(t) = s.threads.get(&selected) else {
            return;
        };
        let text = main.entry.text().to_string();
        let entry = main.entry.clone();
        let reply_banner = main.reply_banner.clone();
        let client = s.client.clone();
        let own_uid = s.own_uid.clone();
        let tx = s.tx.clone();
        let rt = s.rt.clone();
        let ttype = t.thread_type;
        let reply_to = s.replying_to.take();
        if reply_to.is_some() {
            reply_banner.set_visible(false);
        }
        // Snapshot the pending attachments and mark them uploading, so a
        // double Enter cannot start the same upload twice.
        let pending: Vec<(u64, String, Vec<u8>)> = s
            .pending
            .unsent_ids()
            .into_iter()
            .filter_map(|id| {
                let (name, bytes) = {
                    let att = s.pending.get(id)?;
                    (att.name.clone(), att.bytes.clone())
                };
                s.pending.set_state(id, PendingState::Uploading);
                Some((id, name, bytes))
            })
            .collect();
        (
            entry, selected, ttype, text, tx, rt, client, own_uid, reply_to, pending,
        )
    };
    let (_entry, tid, ttype, text, tx, rt, client, own_uid, reply_to, pending) = payload;
    let has_text = !text.trim().is_empty();
    if !has_text && pending.is_empty() {
        return;
    }
    // Don't clear the entry yet: only clear after a successful send so a
    // failure doesn't destroy the draft.
    let Some(client) = client else { return };
    if !pending.is_empty() {
        pending_ui::render_pending(me);
    }
    // Pending clipboard images go through the same upload pipeline as
    // picked files, straight from memory (no temporary files).
    for (id, name, bytes) in pending {
        let client = client.clone();
        let tx = tx.clone();
        let tid = tid.clone();
        rt.spawn(async move {
            let upload = zca_rust::Upload::bytes(name, bytes);
            match client.send_attachment(&tid, ttype, upload, "").await {
                Ok(sent) => {
                    let _ = tx.unbounded_send(UiEvent::AttachmentSent {
                        id,
                        file_name: sent.file_name,
                    });
                }
                Err(e) => {
                    let _ = tx.unbounded_send(UiEvent::AttachmentSendFailed {
                        id,
                        reason: e.to_string(),
                    });
                }
            }
        });
    }
    if !has_text {
        return;
    }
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
                let _ = tx.unbounded_send(UiEvent::SendSucceeded { text: text.clone() });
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
                    draft: text,
                    reason: e.to_string(),
                });
            }
        }
    });
}
