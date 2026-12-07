use std::ops::Range;

/// Finds explicitly delimited quotations in the original text. Ranges include delimiters.
pub(super) fn spans(text: &str) -> Vec<Range<usize>> {
    let mut found = Vec::new();
    let mut stack = Vec::new();
    let mut latest = [None; 4];
    for (position, ch) in text.char_indices() {
        let (kind, opens) = match ch {
            '「' => (0, true),
            '」' => (0, false),
            '『' => (1, true),
            '』' => (1, false),
            '“' => (2, true),
            '”' => (2, false),
            '"' => (3, latest[3].is_none()),
            _ => continue,
        };
        if opens {
            let previous = latest[kind].replace(stack.len());
            stack.push((kind, position, previous));
        } else if let Some(matching) = latest[kind] {
            let (_, start, _) = stack[matching];
            // A matching close discards unfinished delimiters inside its quote.
            while let Some((nested, _, previous)) = stack.pop() {
                latest[nested] = previous;
                if stack.len() == matching {
                    break;
                }
            }
            found.push(start..position + ch.len_utf8());
        }
    }

    found.sort_unstable_by_key(|range| range.start);
    let mut result: Vec<Range<usize>> = Vec::new();
    for range in found {
        if let Some(last) = result.last_mut()
            && range.start < last.end
        {
            last.end = last.end.max(range.end);
        } else {
            result.push(range);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quoted(text: &str) -> Vec<&str> {
        spans(text).into_iter().map(|span| &text[span]).collect()
    }

    #[test]
    fn recognizes_all_quote_markers_at_original_byte_boundaries() {
        let text = "🐈前「一」『二』“三”\"四\"後\r\n> 五\r\n六 > 七";
        assert_eq!(spans(text)[0], "🐈前".len().."🐈前「一」".len());
        assert_eq!(quoted(text), ["「一」", "『二』", "“三”", "\"四\""]);
    }

    #[test]
    fn greater_than_prefixes_leave_lines_authored() {
        assert!(spans("> 首行\r\n>次行\n回覆\n> 另一行\n>末行\n").is_empty());
    }

    #[test]
    fn only_delimited_ranges_are_quoted_on_greater_than_prefixed_lines() {
        assert_eq!(
            quoted("作者「第一行\n> 引文」其餘引文\n作者回覆"),
            ["「第一行\n> 引文」"]
        );
        assert_eq!(quoted("> 「第一行\n另有引文」"), ["「第一行\n另有引文」"]);
    }

    #[test]
    fn returns_only_complete_quotes_and_preserves_adjacent_authored_text() {
        assert_eq!(
            quoted("「未關閉。『已關閉』」」外面“也未關閉\n> \"前一行\n後一行\"未關閉"),
            ["「未關閉。『已關閉』」", "\"前一行\n後一行\""]
        );
        assert_eq!(quoted("「未關閉 『已關閉』 外面"), ["『已關閉』"]);
        assert!(spans("前面「引號開了但沒關").is_empty());
    }

    #[test]
    fn collapses_nested_quotes_and_recovers_from_an_unfinished_inner_quote() {
        assert_eq!(
            quoted("前「多行\n「同類」『異類』“未關閉」外面”後"),
            ["「多行\n「同類」『異類』“未關閉」"]
        );
    }
}
