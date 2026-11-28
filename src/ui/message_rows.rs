//! Message-row rendering: bubbles, reactions and attachment cards.

use gtk4::prelude::*;
use gtk4::{Align, Button, Label, Orientation, Picture, ScrolledWindow, Widget};
use libadwaita as adw;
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
    pub(crate) rt: crate::session_scope::Runtime,
    pub(crate) tx: crate::session_scope::Sender,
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
/// and attachment cards to wire: (msg id, url, filename, button). `grouped`
/// marks a continuation of a run from the same sender (the identity line is
/// skipped and the bubble tucks in under the one above).
pub(crate) fn message_row(
    m: &ZaloMessage,
    deco: RowDeco,
    ctx: &RowCtx,
    grouped: bool,
) -> (Widget, Vec<(ImageSlot, String)>, Vec<SaveTarget>) {
    let mut images: Vec<(ImageSlot, String)> = Vec::new();
    let mut saves: Vec<SaveTarget> = Vec::new();
    let mut bubble_class_mentioned = false;

    let content = gtk4::Box::new(Orientation::Vertical, 4);
    if let Some(quote) = &m.quote {
        let quoted = gtk4::Box::new(Orientation::Vertical, 2);
        quoted.add_css_class("quote");
        let sender = quote
            .from_name
            .as_deref()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or("Quoted message");
        let header = message_label(sender);
        header.add_css_class("caption");
        quoted.append(&header);
        quoted.append(&message_label(
            quote.text.as_deref().unwrap_or("[Attachment]"),
        ));
        content.append(&quoted);
    }
    match &m.content {
        zca_rust::Content::Text(text) => {
            if m.mentions.is_empty() {
                content.append(&message_label(text));
            } else {
                // Incoming mentions arrive as UTF-16 spans: render them bold.
                let label = message_label(text);
                label.set_markup(&mention_markup(text, &m.mentions));
                content.append(&label);
                if m.mentions_me {
                    bubble_class_mentioned = true;
                }
            }
        }
        zca_rust::Content::Sticker(s) => {
            if let Some(url) = crate::stickers::message_url(s) {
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
                    let button = Button::from_icon_name("document-save-symbolic");
                    button.add_css_class("flat");
                    button.add_css_class("circular");
                    button.set_halign(Align::End);
                    button.set_valign(Align::Start);
                    button.set_margin_top(6);
                    button.set_margin_end(6);
                    button.set_tooltip_text(Some("Save image"));
                    slot.overlay.add_overlay(&button);
                    saves.push(SaveTarget {
                        msg_id: m.msg_id.clone(),
                        url: url.clone(),
                        filename: image_filename(a.card.title.as_deref(), &url),
                        button,
                    });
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
                    if let Some(url) = a.card.href.clone() {
                        add_play_button(&card, ctx, &m.msg_id, &url, true);
                    }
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
                    if let Some(url) = a.card.href.clone() {
                        add_play_button(&card, ctx, &m.msg_id, &url, false);
                    }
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
            if let Some(url) = card.href.as_deref().filter(|url| !url.is_empty()) {
                content.append(&message_label(url));
                let open = Button::with_label("Open link");
                open.set_halign(Align::Start);
                let valid = link_destination(url);
                open.set_sensitive(valid.is_some());
                if let Some(url) = valid {
                    let tx = ctx.tx.clone();
                    open.connect_clicked(move |button| {
                        let parent = button
                            .root()
                            .and_then(|root| root.downcast::<gtk4::Window>().ok());
                        let tx = tx.clone();
                        gtk4::UriLauncher::new(&url).launch(
                            parent.as_ref(),
                            gtk4::gio::Cancellable::NONE,
                            move |result| {
                                if let Err(error) = result {
                                    let _ = tx.unbounded_send(UiEvent::Notice {
                                        text: format!("Could not open link: {error}"),
                                    });
                                }
                            },
                        );
                    });
                } else {
                    open.set_tooltip_text(Some(
                        "This link is not a valid HTTP or HTTPS destination",
                    ));
                }
                content.append(&open);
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
    if bubble_class_mentioned {
        // The current user was @-mentioned in this message.
        bubble.add_css_class("mentioned");
    }
    bubble.append(&content);

    let sender = if m.is_self {
        "You".to_string()
    } else {
        m.d_name.clone()
    };
    // Receipt ticks go on own messages, as their own color-coded label next
    // to the meta line ("You · 12:30  ✓✓") so Delivered and Seen differ.
    let meta_text = format!("{sender} · {}", time_str(m.ts));
    let meta = Label::new(Some(&meta_text));
    meta.set_halign(if m.is_self { Align::End } else { Align::Start });
    meta.add_css_class("caption");
    meta.set_ellipsize(gtk4::pango::EllipsizeMode::End);
    meta.set_max_width_chars(40);

    // The row is a vertical box: the sender/timestamp header is the first
    // child, so it sits above the bubble/photo and can never overlap them.
    // halign END for own messages, START for incoming. Grouped continuation
    // rows drop the identity line but keep the bubble aligned with the text
    // above it (24 px avatar + 6 px gap).
    const GROUP_INDENT: i32 = 30;
    let root = gtk4::Box::new(Orientation::Vertical, 4);
    root.set_halign(if m.is_self { Align::End } else { Align::Start });
    root.set_margin_top(if grouped { 2 } else { 6 });
    root.set_margin_bottom(6);
    root.set_margin_start(12);
    root.set_margin_end(12);
    if grouped {
        if !m.is_self {
            bubble.set_margin_start(GROUP_INDENT);
        }
        root.append(&bubble);
    } else {
        let identity = gtk4::Box::new(Orientation::Horizontal, 6);
        identity.append(&super::avatars::AvatarStore::widget(
            &ctx.avatars,
            &m.uid_from,
            &sender,
            24,
        ));
        identity.append(&meta);
        if m.is_self {
            identity.append(&receipt_mark(deco.receipt));
        }
        root.append(&identity);
        root.append(&bubble);
    }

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
        // Align pills with the bubble above: indented for grouped incoming
        // messages, flush at the row edge otherwise.
        pills.set_margin_start(if grouped && !m.is_self { 30 + 10 } else { 10 });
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

/// The color-coded receipt marker shown next to own messages' meta line.
fn receipt_mark(receipt: Receipt) -> Label {
    let mark = Label::new(Some(receipt.marks()));
    mark.add_css_class("caption");
    mark.add_css_class(match receipt {
        Receipt::Sent => "receipt-sent",
        Receipt::Delivered => "receipt-delivered",
        Receipt::Seen => "receipt-seen",
    });
    mark.set_valign(Align::Center);
    mark.set_tooltip_text(Some(match receipt {
        Receipt::Sent => "Sent",
        Receipt::Delivered => "Delivered",
        Receipt::Seen => "Seen",
    }));
    mark
}

/// A centered date chip separating message days ("Today", "Yesterday", …).
pub(crate) fn date_chip_row(label: &str) -> Widget {
    let chip = Label::new(Some(label));
    chip.add_css_class("date-chip");
    let wrap = gtk4::Box::new(Orientation::Horizontal, 0);
    wrap.set_halign(Align::Center);
    wrap.set_margin_top(4);
    wrap.set_margin_bottom(4);
    wrap.append(&chip);
    wrap.upcast()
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

    // Forward action (the Zalo Web forward endpoint carries text only)
    {
        let forward_btn = Button::with_label("Forward… (Chuyển tiếp)");
        forward_btn.add_css_class("flat");
        forward_btn.set_halign(Align::Fill);
        let tx_forward = ctx.tx.clone();
        let m_forward = m.clone();
        let pop_forward = pop.clone();
        forward_btn.connect_clicked(move |_| {
            let _ = tx_forward.unbounded_send(UiEvent::ForwardMessage(std::boxed::Box::new(
                m_forward.clone(),
            )));
            pop_forward.popdown();
        });
        actions.append(&forward_btn);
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
    tx: crate::session_scope::Sender,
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

/// Keep a useful filename when the photo card has a title, adding the URL's
/// image extension when needed so the saved file opens in image viewers.
fn image_filename(title: Option<&str>, url: &str) -> String {
    let name = title
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or("photo");
    if std::path::Path::new(name).extension().is_some() {
        return name.to_string();
    }

    let extension = url
        .split(['?', '#'])
        .next()
        .and_then(|path| path.rsplit('/').next())
        .and_then(|file| file.rsplit_once('.').map(|(_, ext)| ext))
        .filter(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "jpg" | "jpeg" | "png" | "webp" | "gif"
            )
        })
        .unwrap_or("jpg");
    format!("{name}.{extension}")
}

/// Render message text as Pango markup with the @mentions bold. Mentions are
/// UTF-16 (JavaScript) spans over the text; out-of-range or overlapping ones
/// are simply not highlighted.
fn mention_markup(text: &str, mentions: &[zca_rust::MessageMention]) -> String {
    // Byte index and UTF-16 offset of every char, plus one past-the-end entry.
    let mut byte_of_char = Vec::with_capacity(text.len() + 1);
    let mut utf16_of_char = Vec::with_capacity(text.len() + 1);
    let mut u16pos = 0usize;
    for (i, c) in text.char_indices() {
        byte_of_char.push(i);
        utf16_of_char.push(u16pos);
        u16pos += c.len_utf16();
    }
    byte_of_char.push(text.len());
    utf16_of_char.push(u16pos);

    let char_index_of_u16 =
        |offset: usize| -> Option<usize> { utf16_of_char.iter().position(|&u| u == offset) };
    let mut spans: Vec<(usize, usize)> = mentions
        .iter()
        .filter(|mm| mm.len > 0)
        .filter_map(|mm| {
            let start = char_index_of_u16(mm.pos)?;
            let end = char_index_of_u16(mm.pos + mm.len)?;
            Some((byte_of_char[start], byte_of_char[end]))
        })
        .filter(|(s, e)| e > s)
        .collect();
    spans.sort_unstable();
    spans.dedup();

    let mut out = String::with_capacity(text.len() + 16);
    let mut last = 0usize;
    for (s, e) in spans {
        if s < last || e > text.len() {
            continue; // overlapping or out of range: keep it plain
        }
        out.push_str(&gtk4::glib::markup_escape_text(&text[last..s]));
        out.push_str("<b>");
        out.push_str(&gtk4::glib::markup_escape_text(&text[s..e]));
        out.push_str("</b>");
        last = e;
    }
    out.push_str(&gtk4::glib::markup_escape_text(&text[last..]));
    out
}

/// An in-app playback button on a voice-message / video card: downloads to a
/// temporary file (reused across plays) and opens a GStreamer player window.
fn add_play_button(card: &gtk4::Box, ctx: &RowCtx, msg_id: &str, url: &str, is_video: bool) {
    let play = Button::from_icon_name("media-playback-start-symbolic");
    play.add_css_class("flat");
    play.set_valign(Align::Center);
    play.set_tooltip_text(Some("Play"));
    let msg_id = msg_id.to_string();
    let url = url.to_string();
    let rt = ctx.rt.clone();
    let tx = ctx.tx.clone();
    play.connect_clicked(move |_| {
        let msg_id = msg_id.clone();
        let url = url.clone();
        let tx = tx.clone();
        rt.spawn(crate::tasks::play_attachment(url, msg_id, is_video, tx));
    });
    card.append(&play);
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

fn link_destination(input: &str) -> Option<String> {
    let url = reqwest::Url::parse(input).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && url.username().is_empty()
        && url.password().is_none())
    .then(|| url.to_string())
}

fn apply_zoom(
    frame: &gtk4::Fixed,
    pic: &Picture,
    percent: &Label,
    width: i32,
    height: i32,
    scale: f64,
) {
    frame.set_size_request(
        (f64::from(width) * scale).round().max(1.0) as i32,
        (f64::from(height) * scale).round().max(1.0) as i32,
    );
    frame.set_child_transform(
        pic,
        Some(&gtk4::gsk::Transform::new().scale(scale as f32, scale as f32)),
    );
    percent.set_text(&format!("{:.0}%", scale * 100.0));
}

pub(crate) fn open_lightbox(
    parent: &impl IsA<gtk4::Window>,
    texture: &gtk4::gdk::Texture,
) -> gtk4::Window {
    let win = gtk4::Window::builder()
        .title("Photo")
        .transient_for(parent)
        .destroy_with_parent(true)
        .default_width(700)
        .default_height(500)
        .build();
    // Client-side chrome like the rest of the app's dialogs.
    let header = adw::HeaderBar::new();
    header.set_title_widget(Some(&adw::WindowTitle::new("Photo", "")));
    win.set_titlebar(Some(&header));
    let pic = Picture::for_paintable(texture);
    pic.set_can_shrink(false);
    let frame = gtk4::Fixed::new();
    frame.put(&pic, 0.0, 0.0);
    frame.set_halign(Align::Center);
    frame.set_valign(Align::Center);
    let scroll = ScrolledWindow::builder().child(&frame).build();
    scroll.set_vexpand(true);
    scroll.set_hexpand(true);
    let controls = gtk4::Box::new(Orientation::Horizontal, 6);
    controls.set_halign(Align::Center);
    controls.set_margin_top(6);
    controls.set_margin_bottom(6);
    let percent = Label::new(None);
    percent.add_css_class("caption");
    percent.add_css_class("dim-label");
    let scale = std::rc::Rc::new(std::cell::Cell::new(1.0f64));
    let (width, height) = (texture.width(), texture.height());
    for (name, icon, label, factor) in [
        ("zoom-out", Some("zoom-out-symbolic"), None, 0.8),
        ("zoom-in", Some("zoom-in-symbolic"), None, 1.25),
        ("zoom-actual", None, Some("1:1"), 0.0),
        ("zoom-fit", None, Some("Fit"), -1.0),
    ] {
        let button = match (icon, label) {
            (Some(icon), _) => Button::from_icon_name(icon),
            (_, Some(label)) => Button::with_label(label),
            _ => unreachable!("every zoom control has an icon or a label"),
        };
        button.add_css_class("flat");
        button.set_widget_name(name);
        button.set_tooltip_text(Some(match name {
            "zoom-in" => "Zoom in",
            "zoom-out" => "Zoom out",
            "zoom-actual" => "Actual size",
            _ => "Fit image to window",
        }));
        let (frame, pic, percent, scale, scroll) = (
            frame.clone(),
            pic.clone(),
            percent.clone(),
            scale.clone(),
            scroll.clone(),
        );
        button.connect_clicked(move |_| {
            let next = if factor < 0.0 {
                (f64::from(scroll.width().max(1)) / f64::from(width))
                    .min(f64::from(scroll.height().max(1)) / f64::from(height))
                    .min(1.0)
            } else if factor == 0.0 {
                1.0
            } else {
                (scale.get() * factor).clamp(0.125, 8.0)
            };
            scale.set(next);
            apply_zoom(&frame, &pic, &percent, width, height, next);
        });
        controls.append(&button);
    }
    controls.append(&percent);
    // Fit to the real viewport once it has been laid out: the old guess
    // assumed a fixed window size and came out wrong.
    scale.set(1.0);
    apply_zoom(&frame, &pic, &percent, width, height, 1.0);
    {
        let (frame, pic, percent, scale, scroll) = (
            frame.clone(),
            pic.clone(),
            percent.clone(),
            scale.clone(),
            scroll.clone(),
        );
        win.connect_map(move |_| {
            let (frame, pic, percent, scale, scroll) = (
                frame.clone(),
                pic.clone(),
                percent.clone(),
                scale.clone(),
                scroll.clone(),
            );
            gtk4::glib::idle_add_local_once(move || {
                let (w, h) = (
                    f64::from(scroll.width().max(1)),
                    f64::from(scroll.height().max(1)),
                );
                let fit = (w / f64::from(width))
                    .min(h / f64::from(height))
                    .min(1.0);
                scale.set(fit);
                apply_zoom(&frame, &pic, &percent, width, height, fit);
            });
        });
    }
    let content = gtk4::Box::new(Orientation::Vertical, 0);
    content.append(&scroll);
    content.append(&controls);
    win.set_child(Some(&content));
    win.present();
    win
}

#[cfg(test)]
mod tests {
    use super::mention_markup;

    #[test]
    fn link_destinations_allow_web_urls_and_reject_executable_schemes() {
        assert_eq!(
            super::link_destination("https://example.test/path").as_deref(),
            Some("https://example.test/path")
        );
        for url in [
            "javascript:alert(1)",
            "file:///etc/passwd",
            "data:text/html,hi",
            "https://user:password@example.test",
            "garbage",
        ] {
            assert!(super::link_destination(url).is_none());
        }
    }

    #[test]
    fn incoming_quotes_and_link_destinations_render_with_an_open_action() {
        use gtk4::prelude::*;
        crate::ui::test_support::run_gtk_test(|| {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let (raw, _rx) = futures_channel::mpsc::unbounded();
            let tx: crate::session_scope::Sender = raw.into();
            let runtime = crate::session_scope::Runtime::new(rt.handle().clone(), tx.scope.clone());
            let mut message = zca_rust::ZaloMessage::from_json(&serde_json::json!({"uidFrom":"friend", "idTo":"me", "msgId":"link", "msgType":"webchat", "content":"text"}), zca_rust::ThreadType::User, "me").unwrap();
            message.quote = Some(zca_rust::Quote {
                from_name: Some("<Bob>".into()),
                text: Some("original message".into()),
                owner_id: None,
                msg_id: None,
                cli_msg_id: None,
            });
            message.content = zca_rust::Content::Link(zca_rust::Card {
                title: Some("Example".into()),
                description: Some("Description".into()),
                href: Some("https://example.test/destination".into()),
                hd: None,
                thumb: None,
                params: serde_json::Value::Null,
            });
            let avatars = crate::ui::avatars::AvatarStore::new(runtime.clone());
            let ctx = super::RowCtx {
                thread_id: "friend",
                thread_type: zca_rust::ThreadType::User,
                client: None,
                rt: runtime,
                tx,
                avatars,
            };
            let (row, _, _) = super::message_row(
                &message,
                super::RowDeco {
                    receipt: crate::model::Receipt::Sent,
                    reactions: vec![],
                },
                &ctx,
                false,
            );
            fn walk(widget: &gtk4::Widget, labels: &mut Vec<String>, open: &mut bool) {
                if let Some(label) = widget.downcast_ref::<gtk4::Label>() {
                    labels.push(label.text().to_string());
                }
                if let Some(button) = widget.downcast_ref::<gtk4::Button>() {
                    if button.label().as_deref() == Some("Open link") {
                        *open = button.is_sensitive();
                    }
                }
                let mut child = widget.first_child();
                while let Some(current) = child {
                    child = current.next_sibling();
                    walk(&current, labels, open);
                }
            }
            let mut labels = Vec::new();
            let mut open = false;
            walk(&row, &mut labels, &mut open);
            assert!(labels.iter().any(|label| label == "<Bob>"));
            assert!(labels.iter().any(|label| label == "original message"));
            assert!(labels
                .iter()
                .any(|label| label == "https://example.test/destination"));
            assert!(open);
        });
    }

    #[test]
    fn lightbox_zoom_controls_change_rendered_size() {
        use gtk4::prelude::*;
        crate::ui::test_support::run_gtk_test(|| {
            let texture = crate::image_decode::texture(crate::image_decode::Pixels {
                width: 400,
                height: 200,
                rgba: vec![255; 400 * 200 * 4],
            });
            let parent = gtk4::Window::new();
            parent.present();
            let window = super::open_lightbox(&parent, &texture);
            let content = window.child().unwrap();
            // The image is on top now; the zoom controls sit at the bottom.
            let scroll = content
                .first_child()
                .unwrap()
                .downcast::<gtk4::ScrolledWindow>()
                .unwrap();
            let controls = scroll.next_sibling().unwrap();
            let child = scroll.child().unwrap();
            let frame = child
                .downcast_ref::<gtk4::Fixed>()
                .cloned()
                .or_else(|| {
                    child
                        .downcast_ref::<gtk4::Viewport>()
                        .and_then(|viewport| viewport.child())
                        .and_then(|child| child.downcast::<gtk4::Fixed>().ok())
                })
                .unwrap();
            let pic = frame
                .first_child()
                .unwrap()
                .downcast::<gtk4::Picture>()
                .unwrap();
            let mut buttons = std::collections::HashMap::new();
            let mut child = controls.first_child();
            while let Some(current) = child {
                child = current.next_sibling();
                if let Ok(button) = current.downcast::<gtk4::Button>() {
                    buttons.insert(button.widget_name().to_string(), button);
                }
            }
            assert_eq!(frame.width_request(), 400);
            buttons["zoom-in"].emit_clicked();
            assert_eq!(frame.width_request(), 500);
            buttons["zoom-out"].emit_clicked();
            assert_eq!(frame.width_request(), 400);
            buttons["zoom-actual"].emit_clicked();
            assert_eq!(frame.width_request(), 400);
            crate::ui::test_support::pump_until(|| scroll.width() > 1 && scroll.height() > 1);
            buttons["zoom-fit"].emit_clicked();
            let expected = (f64::from(scroll.width()) / 400.0)
                .min(f64::from(scroll.height()) / 200.0)
                .min(1.0);
            assert_eq!(
                frame.width_request(),
                (400.0 * expected).round().max(1.0) as i32
            );
            assert_eq!(
                frame.child_transform(&pic).unwrap().to_2d().0,
                expected as f32
            );
            window.set_visible(false);
            window.destroy();
            parent.destroy();
        });
    }

    #[test]
    fn mention_markup_boldens_the_mentioned_spans_and_escapes_the_rest() {
        assert_eq!(
            mention_markup(
                "@Bob hi",
                &[zca_rust::MessageMention {
                    uid: "2".into(),
                    pos: 0,
                    len: 4,
                    is_all: false,
                }]
            ),
            "<b>@Bob</b> hi"
        );
        // ASCII art must not become markup.
        assert_eq!(mention_markup("1 < 2", &[]), "1 &lt; 2");
    }

    #[test]
    fn mention_markup_handles_utf16_offsets_and_out_of_range_spans() {
        // "😀" takes 2 UTF-16 code units but one char.
        assert_eq!(
            mention_markup(
                "😀@Bob",
                &[zca_rust::MessageMention {
                    uid: "2".into(),
                    pos: 2,
                    len: 4,
                    is_all: false,
                }]
            ),
            "😀<b>@Bob</b>"
        );
        // Out-of-range mentions are left plain.
        assert_eq!(
            mention_markup(
                "hi",
                &[zca_rust::MessageMention {
                    uid: "2".into(),
                    pos: 0,
                    len: 99,
                    is_all: false,
                }]
            ),
            "hi"
        );
    }
}
