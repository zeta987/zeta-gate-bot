//! Extract sender content and reply context from the original Bot API JSON.

use serde_json::Value;

use crate::model::{Authored, TextEntity};
use crate::spam::{contact_link, contact_text};

use super::rich::{self, RichContent};
use super::types::parse_entities;

pub fn authored(raw: &Value) -> Authored {
    extract_authored(raw, true)
}

pub(crate) fn head_authored(raw: &Value) -> Authored {
    extract_authored(raw, false)
}

fn extract_authored(raw: &Value, include_carrier: bool) -> Authored {
    let message = raw
        .get("message")
        .filter(|value| value.is_object())
        .or_else(|| raw.get("edited_message"))
        .filter(|value| value.is_object())
        .unwrap_or(raw);
    let rich = RichContent::from_message(&message["rich_message"]);
    let text = message["text"].as_str();
    let caption = message["caption"].as_str();
    let rich_text_selected = text.is_none() && caption.is_none() && !rich.text.is_empty();
    let own_text = [text, caption, Some(&rich.text)]
        .into_iter()
        .flatten()
        .any(|text| !text.trim().is_empty());
    let use_carrier = include_carrier && !own_text;
    let contact = &message["contact"];
    let (text, entities, carrier, contact_user_id) = if use_carrier && contact.is_object() {
        (
            contact_fields(contact),
            Vec::new(),
            Some("contact"),
            contact["user_id"].as_i64(),
        )
    } else if use_carrier && message["poll"].is_object() {
        let (text, entities) = poll_text(&message["poll"]);
        (text, entities, Some("poll"), None)
    } else if use_carrier && message["venue"].is_object() {
        (
            join_fields(&message["venue"], ["title", "address"], "\n"),
            Vec::new(),
            Some("venue"),
            None,
        )
    } else if let Some(text) = text {
        (text.to_owned(), parse_entities(&message["entities"]), None, None)
    } else if let Some(caption) = caption {
        (
            caption.to_owned(),
            parse_entities(&message["caption_entities"]),
            None,
            None,
        )
    } else {
        (rich.text, rich.entities, None, None)
    };

    let quote = &message["quote"];
    let quote_text = quote["text"]
        .as_str()
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
        .or_else(|| RichContent::from_quote(&quote["rich_texts"]));

    let external = &message["external_reply"];
    let external_reply_text = external["text"]
        .as_str()
        .or_else(|| external["caption"].as_str())
        .map(str::to_owned)
        .or_else(|| {
            let rich = RichContent::from_message(&external["rich_message"]);
            (!rich.text.is_empty()).then_some(rich.text)
        })
        .or_else(|| external["link_preview_options"]["url"].as_str().map(str::to_owned));

    let keyboard_urls = message["reply_markup"]["inline_keyboard"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_array)
        .flatten()
        .filter_map(rich::button_url)
        .map(str::to_owned);
    let mut button_urls = rich.button_urls;
    button_urls.extend(keyboard_urls);

    Authored {
        text,
        entities,
        from_rich_message: rich_text_selected && carrier.is_none(),
        has_rich_message: !message["rich_message"].is_null(),
        carrier: carrier.map(str::to_owned),
        contact_user_id,
        quote_text,
        external_reply_text,
        forwarded: !message["forward_origin"].is_null(),
        via_bot: message["via_bot"]["username"]
            .as_str()
            .map(|name| name.trim_start_matches('@'))
            .filter(|name| !name.is_empty())
            .map(str::to_ascii_lowercase),
        button_urls,
        // Same as HEAD: a contact, poll or venue object counts as media.
        has_media: rich.has_media || rich::has_media(message),
    }
}

fn join_fields(value: &Value, fields: [&str; 2], separator: &str) -> String {
    fields
        .into_iter()
        .filter_map(|field| value[field].as_str())
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join(separator)
}

fn contact_fields(contact: &Value) -> String {
    let mut values = vec![contact_text(&join_fields(contact, ["first_name", "last_name"], " "))];
    let vcard = contact["vcard"].as_str().unwrap_or_default();
    let mut lines = vcard.lines().flat_map(|line| line.split('\r')).peekable();
    while let Some(line) = lines.next() {
        let mut unfolded = line.to_owned();
        loop {
            let soft_break = unfolded.ends_with('=')
                && vcard_property(&unfolded).is_some_and(|(_, _, quoted_printable)| quoted_printable);
            let Some(continuation) = lines.next_if(|line| soft_break || line.starts_with([' ', '\t'])) else {
                break;
            };
            if soft_break {
                unfolded.pop();
            }
            unfolded.push_str(continuation.strip_prefix([' ', '\t']).unwrap_or(continuation));
        }
        let Some((name, value, quoted_printable)) = vcard_property(&unfolded) else {
            continue;
        };
        let name = name.to_ascii_uppercase();
        if !matches!(
            name.as_str(),
            "NOTE" | "URL" | "ORG" | "TITLE" | "EMAIL" | "IMPP" | "X-SOCIALPROFILE" | "NICKNAME" | "ADR"
        ) {
            continue;
        }
        let decoded;
        let value = if quoted_printable {
            decoded = decode_quoted_printable(value);
            decoded.as_str()
        } else {
            value
        };
        let value = decode_vcard_text(value, name == "ADR");
        if matches!(name.as_str(), "URL" | "IMPP" | "X-SOCIALPROFILE") {
            values.extend(contact_link(&value));
        } else {
            values.push(contact_text(&value));
        }
    }
    values
        .iter()
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn vcard_property(line: &str) -> Option<(&str, &str, bool)> {
    // A quoted parameter can contain a colon or semicolon.
    let mut quoted = false;
    let (header, value) = line.split_once(|c| {
        if c == '"' {
            quoted = !quoted;
        }
        c == ':' && !quoted
    })?;
    let mut parts = header.split(|c| {
        if c == '"' {
            quoted = !quoted;
        }
        c == ';' && !quoted
    });
    let name = parts.next()?.rsplit('.').next()?;
    let quoted_printable = parts.any(|parameter| {
        parameter.eq_ignore_ascii_case("QUOTED-PRINTABLE")
            || parameter.split_once('=').is_some_and(|(name, value)| {
                name.eq_ignore_ascii_case("ENCODING")
                    && value.trim_matches('"').eq_ignore_ascii_case("QUOTED-PRINTABLE")
            })
    });
    Some((name, value, quoted_printable))
}

fn decode_quoted_printable(value: &str) -> String {
    let mut input = value.as_bytes();
    let mut output = Vec::with_capacity(input.len());
    while let [byte, rest @ ..] = input {
        if let [b'=', high, low, after @ ..] = input
            && let (Some(high), Some(low)) = (char::from(*high).to_digit(16), char::from(*low).to_digit(16))
        {
            output.push((high * 16 + low) as u8);
            input = after;
        } else {
            output.push(*byte);
            input = rest;
        }
    }
    String::from_utf8_lossy(&output).into_owned()
}

fn decode_vcard_text(value: &str, address: bool) -> String {
    let mut chars = value.chars();
    let mut text = String::with_capacity(value.len());
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some('n' | 'N') => text.push('\n'),
                Some(escaped @ (',' | ';' | '\\')) => text.push(escaped),
                other => {
                    text.push('\\');
                    text.extend(other);
                }
            },
            ';' if address => {
                if !text.is_empty() && !text.ends_with(' ') {
                    text.push(' ');
                }
            }
            _ => text.push(c),
        }
    }
    text.trim().to_owned()
}

fn poll_text(poll: &Value) -> (String, Vec<TextEntity>) {
    let options = poll["options"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|option| (&option["text"], &option["text_entities"]));
    let fields = std::iter::once((&poll["question"], &poll["question_entities"]))
        .chain(options)
        .filter_map(|(text, entities)| Some((text.as_str()?, entities)));
    let mut text = String::new();
    let mut entities = Vec::new();
    let mut offset = 0;
    for (index, (part, part_entities)) in fields.enumerate() {
        if index != 0 {
            text.push('\n');
            offset += 1;
        }
        for mut entity in parse_entities(part_entities) {
            if entity.length != 0 && utf16_slice(part, entity.offset, entity.length).is_some() {
                entity.offset += offset;
                entities.push(entity);
            }
        }
        text.push_str(part);
        offset += part.encode_utf16().count();
    }
    (text, entities)
}

/// Extract a UTF-16 range without slicing at the middle of a surrogate pair.
pub fn utf16_slice(text: &str, offset: usize, length: usize) -> Option<&str> {
    let start = utf16_to_byte(text, offset)?;
    let end = utf16_to_byte(&text[start..], length)?;
    text.get(start..start + end)
}

fn utf16_to_byte(text: &str, offset: usize) -> Option<usize> {
    let mut units = 0;
    for (index, ch) in text.char_indices() {
        if units >= offset {
            return (units == offset).then_some(index);
        }
        units += ch.len_utf16();
    }
    (units == offset).then_some(text.len())
}
