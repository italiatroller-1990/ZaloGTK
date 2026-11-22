//! Search uses displayed content, never protocol JSON keys or identifiers.
use zca_rust::{ThreadType, ZaloMessage};

pub fn searchable_text(raw: &str, thread_type: u8) -> String {
    let Ok(raw) = serde_json::from_str(raw) else {
        return String::new();
    };
    let tt = if thread_type == 1 {
        ThreadType::Group
    } else {
        ThreadType::User
    };
    let Some(message) = ZaloMessage::from_json(&raw, tt, "") else {
        return String::new();
    };
    let mut text = crate::model::preview_text(&message.content, false);
    if let Some(quote) = message.quote {
        text.push_str(&format!(
            " {} {}",
            quote.from_name.as_deref().unwrap_or_default(),
            quote.text.as_deref().unwrap_or_default()
        ));
    }
    match &message.content {
        zca_rust::Content::Attachment(a) => {
            if let Some(title) = &a.card.title {
                text.push_str(&format!(" {title}"));
            }
            if let Some(description) = &a.card.description {
                text.push_str(&format!(" {description}"));
            }
        }
        zca_rust::Content::Link(card) => {
            for value in [&card.description, &card.href].into_iter().flatten() {
                text.push_str(&format!(" {value}"));
            }
        }
        _ => {}
    }
    text
}

/// Quote user input as literal FTS phrases; the last word also matches prefixes.
pub fn query(input: &str) -> Option<String> {
    let words: Vec<_> = input
        .split_whitespace()
        .filter(|word| word.chars().any(char::is_alphanumeric))
        .take(32)
        .collect();
    if words.is_empty() {
        return None;
    }
    Some(
        words
            .iter()
            .enumerate()
            .map(|(i, word)| {
                format!(
                    "\"{}\"{}",
                    word.replace('"', "\"\""),
                    if i + 1 == words.len() { "*" } else { "" }
                )
            })
            .collect::<Vec<_>>()
            .join(" AND "),
    )
}
