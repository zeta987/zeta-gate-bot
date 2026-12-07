//! Flatten Bot API rich text, keeping UTF-16 spans for hidden links.

use serde_json::Value;

use crate::model::TextEntity;

const MEDIA_FIELDS: &[&str] = &[
    "animation",
    "audio",
    "checklist",
    "contact",
    "dice",
    "document",
    "game",
    "giveaway",
    "giveaway_winners",
    "invoice",
    "live_photo",
    "location",
    "map",
    "paid_media",
    "photo",
    "poll",
    "sticker",
    "story",
    "venue",
    "video",
    "video_note",
    "voice",
    "voice_note",
    "widget",
];

pub(super) fn has_media(value: &Value) -> bool {
    MEDIA_FIELDS.iter().copied().any(|key| match &value[key] {
        Value::Null => false,
        Value::Array(items) => !items.is_empty(),
        _ => true,
    })
}

pub(super) fn button_url(value: &Value) -> Option<&str> {
    value["url"]
        .as_str()
        .or_else(|| value["login_url"]["url"].as_str())
        .or_else(|| value["web_app"]["url"].as_str())
        .filter(|url| !url.is_empty())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Layout {
    Inline,
    Lines,
    Buttons,
}

#[derive(Default)]
pub(super) struct RichContent {
    pub text: String,
    pub entities: Vec<TextEntity>,
    pub button_urls: Vec<String>,
    pub has_media: bool,
    utf16_len: usize,
    next_line: bool,
}

impl RichContent {
    pub fn from_message(raw: &Value) -> Self {
        let mut content = Self::default();
        let _ = content.walk(raw, Layout::Lines);
        content
    }

    pub fn from_quote(raw: &Value) -> Option<String> {
        let mut content = Self::default();
        for text in raw.as_array()? {
            content.next_line = true;
            let _ = content.walk(text, Layout::Inline);
        }
        (!content.text.is_empty()).then_some(content.text)
    }

    /// Return where the first emitted content starts, after any layout separator.
    fn walk(&mut self, value: &Value, layout: Layout) -> Option<usize> {
        match value {
            Value::String(text) => self.append(text),
            Value::Array(items) => {
                let mut first = None;
                for (index, item) in items.iter().enumerate() {
                    let start = self.walk_child(item, layout, index != 0 && layout != Layout::Inline);
                    first = first.or(start);
                }
                first
            }
            Value::Object(fields) => {
                let kind = value["type"].as_str().unwrap_or_default();
                self.has_media |= MEDIA_FIELDS.contains(&kind) || has_media(value);
                let is_button = layout == Layout::Buttons || kind == "button";
                if is_button && let Some(url) = button_url(value) {
                    self.button_urls.push(url.to_owned());
                }

                let mut first = None;
                // RichText arrays are inline spans. Blocks, rows and list items
                // get line boundaries even when the container type is unknown.
                const CONTENT: &[(&str, Layout)] = &[
                    ("label", Layout::Inline),
                    ("summary", Layout::Inline),
                    ("text", Layout::Inline),
                    ("alternative_text", Layout::Inline),
                    ("expression", Layout::Inline),
                    ("caption", Layout::Inline),
                    ("rows", Layout::Lines),
                    ("cells", Layout::Lines),
                    ("blocks", Layout::Lines),
                    ("items", Layout::Lines),
                    ("button", Layout::Buttons),
                    ("buttons", Layout::Buttons),
                    ("content", Layout::Lines),
                    ("body", Layout::Lines),
                    ("children", Layout::Lines),
                    ("credit", Layout::Inline),
                ];
                for &(key, child_layout) in CONTENT {
                    if let Some(child) = fields.get(key) {
                        let start = self.walk_child(child, child_layout, first.is_some());
                        first = first.or(start);
                    }
                }
                for (key, child) in fields {
                    if CONTENT.iter().any(|(known, _)| key == known)
                        || MEDIA_FIELDS.contains(&key.as_str())
                        || is_metadata(key)
                        || is_button
                    {
                        continue;
                    }
                    let start = self.walk_child(child, layout, first.is_some() && layout != Layout::Inline);
                    first = first.or(start);
                }
                let url = value["url"].as_str().filter(|url| !url.is_empty());
                if first.is_none()
                    && !is_button
                    && let Some(url) = url
                {
                    first = self.append(url);
                }
                if let Some(offset) = first
                    && !is_button
                {
                    let user_id = value["user"]["id"].as_i64();
                    let entity_kind = match (url, kind, user_id) {
                        (Some(_), _, _) => Some("text_link"),
                        (_, "text_mention", Some(_)) => Some("text_mention"),
                        (_, "mention", _) => Some("mention"),
                        _ => None,
                    };
                    if let Some(entity_kind) = entity_kind {
                        self.entities.push(TextEntity {
                            kind: entity_kind.to_owned(),
                            offset,
                            length: self.utf16_len - offset,
                            url: url.map(str::to_owned),
                            user_id,
                        });
                    }
                }
                first
            }
            _ => None,
        }
    }

    fn walk_child(&mut self, child: &Value, layout: Layout, starts_line: bool) -> Option<usize> {
        let previous = self.next_line;
        self.next_line |= starts_line;
        let start = self.walk(child, layout);
        if start.is_none() {
            self.next_line = previous;
        }
        start
    }

    fn needs_newline(&self) -> bool {
        self.next_line && !self.text.is_empty() && !self.text.ends_with('\n')
    }

    fn append(&mut self, text: &str) -> Option<usize> {
        if text.is_empty() {
            return None;
        }
        if self.needs_newline() {
            self.text.push('\n');
            self.utf16_len += 1;
        }
        let start = self.utf16_len;
        self.next_line = false;
        self.text.push_str(text);
        self.utf16_len += text.encode_utf16().count();
        Some(start)
    }
}

fn is_metadata(key: &str) -> bool {
    matches!(
        key,
        "type"
            | "id"
            | "name"
            | "language"
            | "style"
            | "align"
            | "valign"
            | "url"
            | "username"
            | "email_address"
            | "phone_number"
            | "bank_card_number"
            | "address"
            | "hashtag"
            | "cashtag"
            | "bot_command"
            | "anchor_name"
            | "reference_name"
            | "date_time_format"
            | "user"
            | "login_url"
            | "web_app"
    ) || key.ends_with("_id")
}
