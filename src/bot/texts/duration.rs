//! Locale-aware duration and pluralization helpers for group-facing messages.

use crate::locale::Locale;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Plural {
    One,
    Few,
    Many,
}

pub(super) const fn plural_u64(locale: Locale, n: u64) -> Plural {
    match locale {
        Locale::ZhTw | Locale::ZhCn | Locale::Ja => Plural::Many,
        Locale::En => {
            if n == 1 {
                Plural::One
            } else {
                Plural::Many
            }
        }
        Locale::Ru => {
            let m10 = n % 10;
            let m100 = n % 100;
            if m10 == 1 && m100 != 11 {
                Plural::One
            } else if matches!(m10, 2..=4) && !matches!(m100, 12..=14) {
                Plural::Few
            } else {
                Plural::Many
            }
        }
    }
}

pub(super) const fn plural_i64(locale: Locale, n: i64) -> Plural {
    plural_u64(locale, n.unsigned_abs())
}

const fn ru_pick(n: i64, one: &'static str, few: &'static str, many: &'static str) -> &'static str {
    match plural_i64(Locale::Ru, n) {
        Plural::One => one,
        Plural::Few => few,
        Plural::Many => many,
    }
}

const fn en_pick(n: i64, one: &'static str, many: &'static str) -> &'static str {
    match plural_i64(Locale::En, n) {
        Plural::One => one,
        Plural::Few | Plural::Many => many,
    }
}

/// Format a coarse duration (`seconds`, `minutes`, `hours`, or `days`) in `locale`.
///
/// Thresholds match legacy [`super::minutes`]:
/// `< 60` -> seconds, `60..3600` -> minutes, `3600..86_400` -> hours, `>= 86_400` -> days.
pub fn minutes_in(locale: Locale, seconds: i64) -> String {
    match seconds {
        ..60 => format_seconds(locale, seconds),
        60..3600 => format_minutes(locale, seconds / 60),
        3600..86_400 => format_hours(locale, seconds / 3600),
        _ => format_days(locale, seconds / 86_400),
    }
}

/// Format a cooldown duration in `locale` (clamped to `>= 0`).
///
/// Branches match legacy [`super::duration`]:
/// `(0, 0, s)`, `(0, m, 0)`, `(0, m, s)`, `(h, 0, _)`, `(h, m, _)`.
pub fn duration_in(locale: Locale, seconds: i64) -> String {
    let seconds = seconds.max(0);
    let hours = seconds / 3600;
    let minutes = seconds / 60 % 60;
    let seconds = seconds % 60;
    match (hours, minutes, seconds) {
        (0, 0, seconds) => format_seconds(locale, seconds),
        (0, minutes, 0) => format_minutes(locale, minutes),
        (0, minutes, seconds) => format_minutes_seconds(locale, minutes, seconds),
        (hours, 0, _) => format_hours(locale, hours),
        (hours, minutes, _) => format_hours_minutes(locale, hours, minutes),
    }
}

fn format_seconds(locale: Locale, n: i64) -> String {
    match locale {
        Locale::ZhTw | Locale::ZhCn => format!("{n} 秒"),
        Locale::En => format!("{n} {}", en_pick(n, "second", "seconds")),
        Locale::Ja => format!("{n}秒"),
        Locale::Ru => format!("{n} {}", ru_pick(n, "секунда", "секунды", "секунд")),
    }
}

fn format_minutes(locale: Locale, n: i64) -> String {
    match locale {
        Locale::ZhTw => format!("{n} 分鐘"),
        Locale::ZhCn => format!("{n} 分钟"),
        Locale::En => format!("{n} {}", en_pick(n, "minute", "minutes")),
        Locale::Ja => format!("{n}分"),
        Locale::Ru => format!("{n} {}", ru_pick(n, "минута", "минуты", "минут")),
    }
}

fn format_hours(locale: Locale, n: i64) -> String {
    match locale {
        Locale::ZhTw => format!("{n} 小時"),
        Locale::ZhCn => format!("{n} 小时"),
        Locale::En => format!("{n} {}", en_pick(n, "hour", "hours")),
        Locale::Ja => format!("{n}時間"),
        Locale::Ru => format!("{n} {}", ru_pick(n, "час", "часа", "часов")),
    }
}

fn format_days(locale: Locale, n: i64) -> String {
    match locale {
        Locale::ZhTw | Locale::ZhCn => format!("{n} 天"),
        Locale::En => format!("{n} {}", en_pick(n, "day", "days")),
        Locale::Ja => format!("{n}日"),
        Locale::Ru => format!("{n} {}", ru_pick(n, "день", "дня", "дней")),
    }
}

fn format_minutes_seconds(locale: Locale, minutes: i64, seconds: i64) -> String {
    match locale {
        Locale::ZhTw | Locale::ZhCn => format!("{minutes} 分 {seconds} 秒"),
        Locale::En => format!("{minutes} min {seconds} sec"),
        Locale::Ja => format!("{minutes}分{seconds}秒"),
        Locale::Ru => format!(
            "{minutes} {} {seconds} {}",
            ru_pick(minutes, "минута", "минуты", "минут"),
            ru_pick(seconds, "секунда", "секунды", "секунд")
        ),
    }
}

fn format_hours_minutes(locale: Locale, hours: i64, minutes: i64) -> String {
    match locale {
        Locale::ZhTw => format!("{hours} 小時 {minutes} 分"),
        Locale::ZhCn => format!("{hours} 小时 {minutes} 分"),
        Locale::En => format!("{hours} {} {minutes} min", en_pick(hours, "hour", "hours")),
        Locale::Ja => format!("{hours}時間{minutes}分"),
        Locale::Ru => format!(
            "{hours} {} {minutes} {}",
            ru_pick(hours, "час", "часа", "часов"),
            ru_pick(minutes, "минута", "минуты", "минут")
        ),
    }
}
