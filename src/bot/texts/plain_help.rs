/// Fallback for the fixed two-column help templates, never for arbitrary Markdown.
pub(in crate::bot) fn plain_help(markdown: &str) -> String {
    let mut lines = Vec::new();
    for line in markdown.lines() {
        let line = line.trim();
        if line == "</details>" || line == "| --- | --- |" {
            continue;
        }
        if line.is_empty() && lines.last().is_none_or(String::is_empty) {
            continue;
        }
        let line = line
            .strip_prefix("<details><summary>")
            .and_then(|s| s.strip_suffix("</summary>"))
            .unwrap_or(line);
        let line = line.replace("**", "").replace('`', "");
        let row = line
            .strip_prefix('|')
            .and_then(|s| s.strip_suffix('|'))
            .and_then(|s| s.split_once('|'));
        lines.push(match row {
            Some((left, right)) => format!("{}　{}", left.trim(), right.trim()),
            None => line,
        });
    }
    lines.join("\n").trim_end().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bot::texts::{admin_help, group};
    use crate::locale::ALL;

    #[test]
    fn plain_fallback_retains_commands_and_has_no_rich_markup() {
        let check = |rich: &str| {
            let text = plain_help(rich);
            assert!(!text.is_empty() && text.encode_utf16().count() <= 4096);
            assert!(!text.contains(['|', '`', '<', '>']) && !text.contains("**"), "{text}");
            for command in rich.split('`').skip(1).step_by(2) {
                assert!(text.contains(command), "{command}");
            }
        };
        for &locale in &ALL {
            check(group(locale).help_group);
            check(group(locale).help_private);
        }
        check(&admin_help(true, true, true, true));
    }
}
