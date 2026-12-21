use super::{CARD_INTERVAL, Dispatcher, HandlerResult, SendMessageOptions, texts};
use crate::bot::card_identity::group_url;
use crate::tg::types::{ButtonAction, InlineKeyboardButton, InlineKeyboardMarkup};

const CARDS_PER_MESSAGE: usize = 20;

#[derive(Default)]
pub(super) struct SweepReport {
    pub(super) examined: usize,
    pub(super) incomplete: usize,
    pub(super) candidates: usize,
    pub(super) cards: Vec<(i64, i64)>,
}

impl SweepReport {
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
                break;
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
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCE: i64 = -1001234567890;
    const ADMIN: i64 = -1009876543210;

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
