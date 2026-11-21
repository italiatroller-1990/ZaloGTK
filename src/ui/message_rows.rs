//! Message-row rendering: bubbles, reactions and attachment cards.

use gtk4::prelude::*;
use gtk4::{Align, Button, Label, Orientation, Picture, ScrolledWindow, Widget};
use zca_rust::{Client, ReactionIcon, ThreadType, ZaloMessage};

use crate::event::UiEvent;
use crate::model::{ReactionEntry, Receipt};

use super::media::{self, add_image_slot, ImageSlot};
use super::time_str;

const REACTION_PANEL: [(&str, &str); 6] = [
    ("/-heart", "❤️"),
    ("/-strong", "👍"),
    (":>", "😆"),
    (":o", "😮"),
    (":-((", "😭"),
    (":-h", "😡"),
];
const MAX_IMAGE_W: i32 = 280;
const MIN_IMAGE_H: i32 = 120;
const MAX_IMAGE_H: i32 = 360;

/// Decoration for one row: delivery receipt and reactions.
pub(crate) struct RowDeco {
    pub(crate) receipt: Receipt,
    pub(crate) reactions: Vec<ReactionEntry>,
}

/// What a row needs to build its action popovers (right-click reactions).
pub(crate) struct RowCtx<'a> {
    pub(crate) thread_id: &'a str,
    pub(crate) thread_type: ThreadType,
    pub(crate) client: Option<Client>,
    pub(crate) rt: tokio::runtime::Handle,
    pub(crate) tx: futures_channel::mpsc::UnboundedSender<UiEvent>,
    pub(crate) avatars: std::rc::Rc<std::cell::RefCell<super::avatars::AvatarStore>>,
}

/// A downloadable attachment button waiting to be wired to the save task.
pub(crate) struct SaveTarget {
    pub(crate) msg_id: String,
    pub(crate) url: String,
    pub(crate) filename: String,
    pub(crate) button: Button,
}

/// Build one message row; returns image targets to download: (slot, url),
/// and attachment cards to wire: (msg id, url, filename, button).
pub(crate) fn message_row(
    m: &ZaloMessage,
    deco: RowDeco,
    ctx: &RowCtx,
) -> (Widget, Vec<(ImageSlot, String)>, Vec<SaveTarget>) {
    let mut images: Vec<(ImageSlot, String)> = Vec::new();
    let mut saves: Vec<SaveTarget> = Vec::new();

    let content = gtk4::Box::new(Orientation::Vertical, 4);
    match &m.content {
        zca_rust::Content::Text(text) => content.append(&message_label(text)),
        zca_rust::Content::Sticker(s) => {
            if let Some(url) = s.url.clone() {
                let slot = add_image_slot(
                    &content,
                    &m.msg_id,
                    &url,
                    &ctx.tx,
                    m.is_self,
                    media::ImageSlotSpec {
                        max_w: 128,
                        min_h: 0,
                        max_h: 128,
                    },
                );
                images.push((slot, url));
            } else {
                content.append(&message_label("[Sticker]"));
            }
        }
        zca_rust::Content::Gif(g) => {
            if let Some(url) = g.thumb.clone().or(g.url.clone()) {
                let slot = add_image_slot(
                    &content,
                    &m.msg_id,
                    &url,
                    &ctx.tx,
                    m.is_self,
                    media::ImageSlotSpec {
                        max_w: 240,
                        min_h: 0,
                        max_h: 240,
                    },
                );
                images.push((slot, url));
            } else {
                content.append(&message_label("[GIF]"));
            }
        }
        zca_rust::Content::Attachment(a) => match a.kind {
            zca_rust::AttachmentKind::Image => {
                let url = a.card.url().map(String::from);
                if let Some(url) = url {
                    let slot = add_image_slot(
                        &content,
                        &m.msg_id,
                        &url,
                        &ctx.tx,
                        m.is_self,
                        media::ImageSlotSpec {
                            max_w: MAX_IMAGE_W,
                            min_h: MIN_IMAGE_H,
                            max_h: MAX_IMAGE_H,
                        },
                    );
                    images.push((slot, url));
                } else {
                    content.append(&message_label("[Photo]"));
                }
            }
            zca_rust::AttachmentKind::Video => {
                let name = a.card.title.clone().unwrap_or_else(|| "video".into());
                if let Some((card, save)) = attachment_card(
                    m.msg_id.clone(),
                    "video-x-generic-symbolic",
                    "Video",
                    &name,
                    a.card.href.clone(),
                ) {
                    content.append(&card);
                    saves.push(save);
                } else {
                    content.append(&message_label("[Video]"));
                }
            }
            zca_rust::AttachmentKind::Audio => {
                let name = a.card.title.clone().unwrap_or_else(|| "voice".into());
                if let Some((card, save)) = attachment_card(
                    m.msg_id.clone(),
                    "audio-x-generic-symbolic",
                    "Voice message",
                    &name,
                    a.card.href.clone(),
                ) {
                    content.append(&card);
                    saves.push(save);
                } else {
                    content.append(&message_label("[Voice message]"));
                }
            }
            zca_rust::AttachmentKind::File => {
                let name = a.card.title.clone().unwrap_or_else(|| "file".into());
                if let Some((card, save)) = attachment_card(
                    m.msg_id.clone(),
                    "text-x-generic-symbolic",
                    "File",
                    &name,
                    a.card.href.clone(),
                ) {
                    content.append(&card);
                    saves.push(save);
                } else {
                    content.append(&message_label(&format!("[File] {name}")));
                }
            }
            _ => {
                if let Some((card, save)) = attachment_card(
                    m.msg_id.clone(),
                    "text-x-generic-symbolic",
                    "Attachment",
                    "attachment",
                    a.card.href.clone(),
                ) {
                    content.append(&card);
                    saves.push(save);
                } else {
                    content.append(&message_label("[Attachment]"));
                }
            }
        },
        zca_rust::Content::Link(card) => {
            let title = card.title.as_deref().unwrap_or("Link");
            content.append(&message_label(&format!("[Link] {title}")));
            if let Some(desc) = card.description.as_deref().filter(|d| !d.is_empty()) {
                content.append(&message_label(desc));
            }
        }
        zca_rust::Content::Call { duration_secs } => {
            let text = match duration_secs {
                Some(s) => format!("[Call] {}:{:02}", s / 60, s % 60),
                None => "[Call]".to_string(),
            };
            content.append(&message_label(&text));
        }
        zca_rust::Content::Notice { title } => {
            content.append(&message_label(&format!("[{title}]")))
        }
        // `Content` is non-exhaustive upstream.
        _ => content.append(&message_label("[Unsupported message]")),
    }

    let bubble = gtk4::Box::new(Orientation::Vertical, 4);
    bubble.add_css_class("bubble");
    if m.is_self {
        bubble.add_css_class("own");
    }
    bubble.append(&content);

    let sender = if m.is_self {
        "You".to_string()
    } else {
        m.d_name.clone()
    };
    // Receipt ticks go on own messages: "You · 12:30 ✓✓".
    let meta_text = if m.is_self {
        format!("{sender} · {} {}", time_str(m.ts), deco.receipt.marks())
    } else {
        format!("{sender} · {}", time_str(m.ts))
    };
    let meta = Label::new(Some(&meta_text));
    meta.set_halign(if m.is_self { Align::End } else { Align::Start });
    meta.add_css_class("caption");

    // The row is a vertical box: the sender/timestamp header is always the
    // first child, so it sits above the bubble/photo and can never overlap
    // them. halign END for own messages, START for incoming.
    let root = gtk4::Box::new(Orientation::Vertical, 4);
    root.set_halign(if m.is_self { Align::End } else { Align::Start });
    root.set_margin_top(6);
    root.set_margin_bottom(6);
    root.set_margin_start(12);
    root.set_margin_end(12);
    let identity = gtk4::Box::new(Orientation::Horizontal, 6);
    identity.append(&super::avatars::AvatarStore::widget(
        &ctx.avatars,
        &m.uid_from,
        &sender,
        24,
    ));
    identity.append(&meta);
    root.append(&identity);
    root.append(&bubble);

    // Reaction summary: one pill per icon with the number of people.
    if !deco.reactions.is_empty() {
        let mut icons: Vec<(String, String, usize)> = Vec::new(); // (icon code, emoji, count)
        let emoji = |code: &str| {
            REACTION_PANEL
                .iter()
                .find(|(c, _)| *c == code)
                .map(|(_, e)| e.to_string())
                .unwrap_or_else(|| code.to_string())
        };
        for re in &deco.reactions {
            match icons.iter_mut().find(|(c, _, _)| *c == re.icon) {
                Some((_, _, n)) => *n += 1,
                None => icons.push((re.icon.clone(), emoji(&re.icon), 1)),
            }
        }
        let pills = gtk4::Box::new(Orientation::Horizontal, 4);
        pills.set_halign(if m.is_self { Align::End } else { Align::Start });
        pills.set_margin_start(10);
        pills.set_margin_end(10);
        for (_, emoji, count) in icons {
            let text = if count > 1 {
                format!("{emoji} {count}")
            } else {
                emoji
            };
            let pill = Label::new(Some(&text));
            pill.add_css_class("reaction-pill");
            pills.append(&pill);
        }
        root.append(&pills);
    }

    // Right-click opens the message menu (reactions, reply, recall).
    if let Some(client) = ctx.client.clone() {
        let picker = reaction_picker(ctx, m, client);
        picker.set_parent(&root);
        let gesture = gtk4::GestureClick::new();
        gesture.set_button(3);
        let p = picker.clone();
        gesture.connect_released(move |_, _, _, _| {
            p.popup();
        });
        root.add_controller(gesture);
    }

    (root.upcast(), images, saves)
}

/// The right-click reaction and action picker (reactions, reply, copy, recall).
fn reaction_picker(ctx: &RowCtx, m: &ZaloMessage, client: Client) -> gtk4::Popover {
    let pop = gtk4::Popover::new();
    pop.set_autohide(true);

    let container = gtk4::Box::new(Orientation::Vertical, 6);
    container.set_margin_top(6);
    container.set_margin_bottom(6);
    container.set_margin_start(6);
    container.set_margin_end(6);

    let reaction_row = gtk4::Box::new(Orientation::Horizontal, 2);
    let client_panel = client.clone();
    let msg_id = &m.msg_id;
    let cli_msg_id = &m.cli_msg_id;
    for (code, emoji) in REACTION_PANEL {
        let label = Button::new();
        label.set_label(emoji);
        label.add_css_class("flat");
        label.add_css_class("reaction-btn");
        let tid = ctx.thread_id.to_string();
        let ttype = ctx.thread_type;
        let msg = msg_id.to_string();
        let cli = cli_msg_id.to_string();
        let tx = ctx.tx.clone();
        let rt = ctx.rt.clone();
        let client = client_panel.clone();
        let pop_close = pop.clone();
        label.connect_clicked(move |_| {
            let (client, tid, msg, cli, tx) = (
                client.clone(),
                tid.clone(),
                msg.clone(),
                cli.clone(),
                tx.clone(),
            );
            let icon = ReactionIcon::from_code(code);
            rt.spawn(async move {
                send_reaction(&client, &tid, ttype, &msg, &cli, &icon, tx).await;
            });
            pop_close.popdown();
        });
        reaction_row.append(&label);
    }
    let remove = Button::new();
    remove.set_label("✕");
    remove.add_css_class("flat");
    remove.set_tooltip_text(Some("Remove reaction"));
    let tid = ctx.thread_id.to_string();
    let ttype = ctx.thread_type;
    let msg = msg_id.to_string();
    let cli = cli_msg_id.to_string();
    let tx = ctx.tx.clone();
    let rt = ctx.rt.clone();
    let pop_close = pop.clone();
    let client_remove = client.clone();
    remove.connect_clicked(move |_| {
        let (client, tid, msg, cli, tx) = (
            client_remove.clone(),
            tid.clone(),
            msg.clone(),
            cli.clone(),
            tx.clone(),
        );
        rt.spawn(async move {
            send_reaction(&client, &tid, ttype, &msg, &cli, &ReactionIcon::None, tx).await;
        });
        pop_close.popdown();
    });
    reaction_row.append(&remove);
    container.append(&reaction_row);

    // Separator
    let sep = gtk4::Separator::new(Orientation::Horizontal);
    container.append(&sep);

    // Action buttons list
    let actions = gtk4::Box::new(Orientation::Vertical, 2);

    // Reply action
    let reply_btn = Button::with_label("Reply (Trả lời)");
    reply_btn.add_css_class("flat");
    reply_btn.set_halign(Align::Fill);
    let tx_reply = ctx.tx.clone();
    let m_reply = m.clone();
    let pop_reply = pop.clone();
    reply_btn.connect_clicked(move |_| {
        let _ = tx_reply.unbounded_send(UiEvent::SetReplyingTo(std::boxed::Box::new(
            m_reply.clone(),
        )));
        pop_reply.popdown();
    });
    actions.append(&reply_btn);

    // Copy text action
    if let zca_rust::Content::Text(text) = &m.content {
        let copy_btn = Button::with_label("Copy text");
        copy_btn.add_css_class("flat");
        copy_btn.set_halign(Align::Fill);
        let t = text.clone();
        let pop_copy = pop.clone();
        copy_btn.connect_clicked(move |_| {
            if let Some(display) = gtk4::gdk::Display::default() {
                display.clipboard().set_text(&t);
            }
            pop_copy.popdown();
        });
        actions.append(&copy_btn);
    }

    // Recall action (only for our own messages)
    if m.is_self {
        let recall_btn = Button::with_label("Recall (Thu hồi)");
        recall_btn.add_css_class("flat");
        recall_btn.add_css_class("destructive-action");
        recall_btn.set_halign(Align::Fill);
        let client_undo = client.clone();
        let tid_undo = ctx.thread_id.to_string();
        let ttype_undo = ctx.thread_type;
        let msg_undo = msg_id.to_string();
        let cli_undo = cli_msg_id.to_string();
        let tx_undo = ctx.tx.clone();
        let rt_undo = ctx.rt.clone();
        let pop_undo = pop.clone();
        recall_btn.connect_clicked(move |_| {
            let (client, tid, msg, cli, tx) = (
                client_undo.clone(),
                tid_undo.clone(),
                msg_undo.clone(),
                cli_undo.clone(),
                tx_undo.clone(),
            );
            rt_undo.spawn(async move {
                match client.undo(&tid, ttype_undo, &msg, &cli).await {
                    Ok(()) => {
                        let _ = tx.unbounded_send(UiEvent::Undo {
                            thread_id: tid,
                            msg_id: Some(msg),
                            cli_msg_id: Some(cli),
                        });
                    }
                    Err(e) => {
                        let _ = tx.unbounded_send(UiEvent::Notice {
                            text: format!("Recall failed: {e}"),
                        });
                    }
                }
            });
            pop_undo.popdown();
        });
        actions.append(&recall_btn);
    }

    container.append(&actions);
    pop.set_child(Some(&container));
    pop
}

/// Send one reaction over zca-rs and report failures back to the UI. The
/// server confirmation arrives as an event and applies the change locally.
async fn send_reaction(
    client: &Client,
    tid: &str,
    ttype: ThreadType,
    msg_id: &str,
    cli_msg_id: &str,
    icon: &ReactionIcon,
    tx: futures_channel::mpsc::UnboundedSender<UiEvent>,
) {
    if let Err(e) = client
        .add_reaction(tid, ttype, msg_id, cli_msg_id, icon)
        .await
    {
        let _ = tx.unbounded_send(UiEvent::Notice {
            text: format!("Reaction failed: {e}"),
        });
    }
}

/// An attachment card for a non-image attachment with a download URL:
/// kind icon, title and filename, plus a save button. Returns the card and
/// the save target to wire, or None when there is no download URL.
fn attachment_card(
    msg_id: String,
    icon_name: &str,
    kind_label: &str,
    filename: &str,
    href: Option<String>,
) -> Option<(gtk4::Box, SaveTarget)> {
    let url = href?;
    let card = gtk4::Box::new(Orientation::Horizontal, 10);
    card.add_css_class("attachment-card");

    let icon = gtk4::Image::from_icon_name(icon_name);
    icon.set_pixel_size(24);
    icon.set_valign(Align::Center);
    card.append(&icon);

    let texts = gtk4::Box::new(Orientation::Vertical, 2);
    texts.set_hexpand(true);
    texts.set_valign(Align::Center);
    let title = Label::new(Some(&format!("{kind_label}: {filename}")));
    title.set_halign(Align::Start);
    title.set_ellipsize(gtk4::pango::EllipsizeMode::End);
    title.add_css_class("heading");
    texts.append(&title);
    let sub = Label::new(Some("Tap save to download"));
    sub.set_halign(Align::Start);
    sub.add_css_class("dim-label");
    sub.add_css_class("caption");
    texts.append(&sub);
    card.append(&texts);

    let button = Button::from_icon_name("document-save-symbolic");
    button.add_css_class("flat");
    button.set_valign(Align::Center);
    button.set_tooltip_text(Some("Save"));
    card.append(&button);

    Some((
        card,
        SaveTarget {
            msg_id,
            url,
            filename: filename.to_string(),
            button,
        },
    ))
}

fn message_label(text: &str) -> Label {
    let label = Label::new(Some(text));
    label.set_wrap(true);
    label.set_wrap_mode(gtk4::pango::WrapMode::WordChar);
    label.set_xalign(0.0);
    label.set_selectable(true);
    label.set_max_width_chars(60);
    label
}

pub(crate) fn open_lightbox(texture: &gtk4::gdk::Texture) {
    let win = gtk4::Window::builder()
        .title("Photo")
        .default_width(700)
        .default_height(500)
        .build();
    let pic = Picture::for_paintable(texture);
    pic.set_can_shrink(true);
    let scroll = ScrolledWindow::builder().child(&pic).build();
    win.set_child(Some(&scroll));
    win.present();
}
