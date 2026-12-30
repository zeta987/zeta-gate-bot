use std::fmt::Write as _;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use sha2::{Digest, Sha256};

use super::{CARD_INTERVAL, Dispatcher, HandlerResult, SendMessageOptions, card, texts};
use crate::bot::card_identity::{clean_name, group_url};
use crate::db::sweep_state::SweepBatch;
use crate::tg::types::{ButtonAction, InlineKeyboardButton, InlineKeyboardMarkup};

const CARDS_PER_MESSAGE: usize = 20;

#[derive(Default)]
pub(super) struct SweepReport {
    pub(super) examined: usize,
    pub(super) incomplete: usize,
    pub(super) candidates: usize,
    pub(super) cards: Vec<(i64, i64)>,
    rows: String,
}

impl SweepReport {
    pub(super) fn add_card(&mut self, batch: &SweepBatch, message: i64) {
        self.cards.push((batch.id, message));
        self.candidates += batch.entries.len();
        // Never truncate an overview silently. Larger runs keep their full Telegram index.
        if self.rows.len() > crate::tg::MAX_SWEEP_HTML_BYTES {
            return;
        }
        let url = group_url(batch.card_chat_id, None, Some(message)).filter(|u| u.starts_with("https://t.me/c/"));
        for (position, entry) in batch.entries.iter().enumerate() {
            let c = &entry.candidate;
            let name = clean_name(&c.name, c.user_id);
            let name = if name.is_empty() {
                "未知成員".into()
            } else {
                texts::escape(&name)
            };
            let weight = c.avatar_hint.as_ref().map_or(0, |hint| hint.0);
            let _ = write!(
                self.rows,
                "<tr><td><bdi>{name}</bdi><small>{}</small></td><td data-weight=\"{weight}\"><strong>{}</strong></td><td>",
                c.user_id, c.score
            );
            for reason in card::reasons(c.reasons) {
                let _ = write!(self.rows, "<span>{reason}</span>");
            }
            if let Some((_, hint)) = &c.avatar_hint {
                let _ = write!(self.rows, "<small>{}</small>", texts::escape(hint));
            }
            let label = format!("#{} · 第 {} 位", batch.id, position + 1);
            self.rows.push_str("</td><td>");
            if let Some(url) = &url {
                let _ = write!(self.rows, "<a href=\"{url}\" rel=\"noreferrer\">{label} ↗</a>");
            } else {
                self.rows.push_str(&label);
            }
            self.rows.push_str("</td></tr>\n");
        }
    }

    fn html(&self, chat: i64, at: i64) -> String {
        let template = include_str!("overview.html").replace("\r\n", "\n");
        let script = template
            .split_once("<script>")
            .unwrap()
            .1
            .split_once("</script>")
            .unwrap()
            .0;
        template
            .replace("{{digest}}", &STANDARD.encode(Sha256::digest(script)))
            .replace("{{chat}}", &chat.to_string())
            .replace("{{time}}", &at.to_string())
            .replace("{{examined}}", &self.examined.to_string())
            .replace("{{incomplete}}", &self.incomplete.to_string())
            .replace("{{count}}", &self.candidates.to_string())
            .replace("{{cards}}", &self.cards.len().to_string())
            .replace("{{rows}}", &self.rows)
    }

    fn messages(&self, chat: i64, destination: i64) -> impl Iterator<Item = (String, Option<InlineKeyboardMarkup>)> {
        let pages = self.cards.len().div_ceil(CARDS_PER_MESSAGE).max(1);
        (0..pages).map(move |page| {
            let mut body = if page == 0 {
                texts::sweep_report(chat, self.examined, self.candidates, self.cards.len(), self.incomplete)
            } else {
                texts::SWEEP_NAVIGATION.to_owned()
            };
            let mut buttons = Vec::new();
            for &(id, message) in self.cards[page * CARDS_PER_MESSAGE..].iter().take(CARDS_PER_MESSAGE) {
                let text = texts::sweep_card_label(id);
                if let Some(url) =
                    group_url(destination, None, Some(message)).filter(|url| url.starts_with("https://t.me/c/"))
                {
                    buttons.push(InlineKeyboardButton {
                        text,
                        action: ButtonAction::Url(url),
                    });
                } else {
                    body.push('\n');
                    body.push_str(&text);
                }
            }
            let markup = (!buttons.is_empty()).then(|| InlineKeyboardMarkup {
                inline_keyboard: buttons.chunks(2).map(<[_]>::to_vec).collect(),
            });
            (body, markup)
        })
    }
}

impl Dispatcher {
    pub(super) async fn send_sweep_report(
        &self,
        chat: i64,
        actor: i64,
        destination: i64,
        report: &SweepReport,
    ) -> HandlerResult {
        for (page, (body, markup)) in report.messages(chat, destination).enumerate() {
            if page > 0 {
                tokio::time::sleep(CARD_INTERVAL).await;
            }
            if !self.sweep_scan_access(chat, actor, destination).await {
                return Ok(());
            }
            self.bot
                .send_message(
                    destination,
                    &body,
                    SendMessageOptions {
                        reply_markup: markup.as_ref(),
                        ..Default::default()
                    },
                )
                .await?;
        }
        if !report.rows.is_empty() && self.sweep_scan_access(chat, actor, destination).await {
            let html = report.html(chat, self.clock.unix_seconds());
            if let Err(error) = self.bot.send_sweep_html(destination, html).await {
                tracing::warn!(
                    code = error.code,
                    "sweep overview not confirmed, use Telegram card index"
                );
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCE: i64 = -1001234567890;
    const ADMIN: i64 = -1009876543210;

    #[tokio::test]
    async fn feedback_then_style_only_break_ties_and_preserve_the_bound_card_order() {
        use crate::db::Db;
        use crate::db::sweep_state::{NewSweep, SweepCandidate};

        let db = Db::open(":memory:").await.unwrap();
        for (chat, weight, feedback, expected) in [
            (SOURCE, Some(25_i16), [0; 4], [4, 2, 3, 1]),
            (-1001234567891, Some(-25), [0; 4], [4, 1, 3, 2]),
            (-1002345678901, None, [0; 4], [4, 1, 2, 3]),
            (-1003456789012, Some(25), [10, -10, 0, -100], [4, 1, 3, 2]),
            (-1000000123456, Some(25), [10, 10, 0, -100], [4, 2, 1, 3]),
        ] {
            let mut candidates = Vec::new();
            for (user_id, score, direction) in [(3, 30, 0_i16), (2, 30, 1), (1, 30, -1), (4, 31, -1)] {
                db.record_join(chat, user_id, 1, "join", None, "Alice").await.unwrap();
                candidates.push(SweepCandidate {
                    user_id,
                    name: "Alice".into(),
                    username: None,
                    joined_at: Some(1),
                    generation: 0,
                    score,
                    reasons: 1,
                    avatar_hint: weight
                        .filter(|_| direction != 0)
                        .map(|w| (w * direction, "頭貼 <b>&".into())),
                    nomination: None,
                });
            }
            candidates.sort_unstable_by_key(|candidate| {
                super::super::sweep_order(candidate, feedback[(candidate.user_id - 1) as usize])
            });
            let batch = db
                .create_sweep(NewSweep {
                    source_chat_id: chat,
                    actor_id: 9,
                    card_chat_id: ADMIN,
                    now: 1,
                    candidates,
                    nomination_snapshot: None,
                })
                .await
                .unwrap();
            assert!(db.anchor_sweep(batch.id, ADMIN, batch.id, 1).await.unwrap());
            let loaded = db.sweep_status(batch.id, 9, ADMIN).await.unwrap().unwrap();
            assert_eq!(loaded.entries, batch.entries);
            assert!(loaded.entries.iter().all(|e| !e.selected));
            let mut report = SweepReport::default();
            report.add_card(&loaded, batch.id);
            let html = report.html(chat, 1);
            for (index, user) in expected.into_iter().enumerate() {
                assert_eq!(loaded.entries[index].candidate.user_id, user);
                let row = html
                    .lines()
                    .find(|line| line.contains(&format!("<small>{user}</small>")))
                    .unwrap();
                assert!(row.contains(&format!("#{} · 第 {} 位", batch.id, index + 1)));
            }
            if weight.is_some() {
                assert!(html.contains("data-weight=\"-25\"") && html.contains("data-weight=\"25\""));
                assert!(html.contains("頭貼 &lt;b&gt;&amp;") && !html.contains("頭貼 <b>"));
            } else {
                assert!(!html.contains("頭貼"));
            }
        }
    }

    #[test]
    fn empty_sweep_has_one_summary_without_a_keyboard() {
        let report = SweepReport::default();
        let messages: Vec<_> = report.messages(SOURCE, ADMIN).collect();
        assert_eq!(messages.len(), 1);
        assert!(messages[0].0.contains("沒有符合條件的巡查候選"));
        assert!(messages[0].1.is_none());
    }

    #[test]
    fn large_sweep_links_every_admin_post_once_and_summarizes_once() {
        let report = SweepReport {
            cards: (1..=41).map(|id| (id, 100 + id)).collect(),
            examined: 50,
            candidates: 41,
            incomplete: 2,
            ..Default::default()
        };
        let messages: Vec<_> = report.messages(SOURCE, ADMIN).collect();
        assert_eq!(messages.len(), 3);
        assert!(messages[0].0.contains("巡查完成"));
        let mut id = 0;
        for (page, (body, markup)) in messages.into_iter().enumerate() {
            if page > 0 {
                assert_eq!(body, texts::SWEEP_NAVIGATION);
            }
            let buttons = markup
                .unwrap()
                .inline_keyboard
                .into_iter()
                .flatten()
                .collect::<Vec<_>>();
            assert_eq!(buttons.len(), if page < 2 { 20 } else { 1 });
            for button in buttons {
                id += 1;
                assert_eq!(button.text, texts::sweep_card_label(id));
                let ButtonAction::Url(url) = button.action else {
                    panic!("expected an admin post link");
                };
                assert_eq!(url, format!("https://t.me/c/9876543210/{}", 100 + id));
            }
        }
    }

    #[test]
    fn unlinked_cards_show_their_numbers_without_chat_or_action_buttons() {
        for (destination, message) in [(42, 7), (-42, 7), (ADMIN, 0)] {
            let report = SweepReport {
                cards: vec![(12, message)],
                candidates: 1,
                ..Default::default()
            };
            let (body, markup) = report.messages(SOURCE, destination).next().unwrap();
            assert!(body.contains(&texts::sweep_card_label(12)));
            assert!(markup.is_none());
        }
    }
}
