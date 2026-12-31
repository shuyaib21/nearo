//! Finds a sign-in code in a notification, so it can be copied in one click.
//! Only text that talks about a code counts; amounts, dates and phone numbers don't.

use regex::Regex;
use std::sync::LazyLock;

const KEYWORDS: &[&str] = &[
    "code", "otp", "verification", "verify", "passcode", "password", "pin", "one-time", "one time", "2fa", "two-factor",
    "authentication", "security", "login", "log in", "log-in", "sign in", "sign-in", "signin", "confirm",
];
const CURRENCIES: &[&str] = &["rs", "rs.", "inr", "₹", "$", "usd", "eur", "€", "£", "gbp", "tk", "tk.", "bdt", "৳"];

static PREFIXED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\b[A-Z]{1,3}-(\d{4,8})\b").unwrap());
static SPLIT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(\d{3})[ -](\d{3})").unwrap());
static PLAIN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\d+").unwrap());

pub fn find(text: &str) -> Option<String> {
    let lower = text.to_lowercase();
    // Positions compare against the original text; lowercasing rarely moves
    // them, and then only by a few bytes.
    let keywords: Vec<usize> = KEYWORDS.iter().flat_map(|k| lower.match_indices(k).map(|(i, _)| i)).collect();
    if keywords.is_empty() {
        return None;
    }
    let mut candidates: Vec<(String, usize)> = Vec::new();
    for found in PREFIXED.captures_iter(text) {
        candidates.push((found[1].to_string(), found.get(0)?.start()));
    }
    for found in SPLIT.captures_iter(text) {
        let whole = found.get(0)?;
        if stands_alone(text, whole.start(), whole.end(), ".,:/") {
            candidates.push((format!("{}{}", &found[1], &found[2]), whole.start()));
        }
    }
    for found in PLAIN.find_iter(text) {
        let digits = found.as_str();
        let year = digits.len() == 4 && (1950..=2099).contains(&digits.parse::<i32>().unwrap_or(0));
        if (4..=8).contains(&digits.len()) && !year && stands_alone(text, found.start(), found.end(), ".,:/-") && !is_amount(&text[..found.start()]) {
            candidates.push((digits.to_string(), found.start()));
        }
    }
    let distance = |position: usize| keywords.iter().map(|k| k.abs_diff(position)).min().unwrap_or(usize::MAX);
    candidates.into_iter().min_by_key(|(_, position)| (distance(*position), *position)).map(|(code, _)| code)
}

/// Not part of a longer number, amount, date or time.
fn stands_alone(text: &str, start: usize, end: usize, before: &str) -> bool {
    let previous = text[..start].chars().next_back();
    if previous.is_some_and(|c| c.is_ascii_digit() || before.contains(c)) {
        return false;
    }
    let mut next = text[end..].chars();
    match next.next() {
        Some(c) if c.is_ascii_digit() || matches!(c, ':' | '/' | '%') => false,
        Some('.' | ',') => !next.next().is_some_and(|c| c.is_ascii_digit()),
        _ => true,
    }
}

fn is_amount(before: &str) -> bool {
    let start = before.char_indices().rev().nth(4).map_or(0, |(i, _)| i);
    let prefix = before[start..].to_lowercase();
    CURRENCIES.iter().any(|c| prefix.trim_end().ends_with(c))
}

#[cfg(test)]
mod tests {
    use super::find;

    #[test]
    fn finds_codes_and_nothing_else() {
        assert_eq!(find("Use 482615 to sign in to Lantern Print Lab."), Some("482615".into()));
        assert_eq!(find("G-123456 is your Google verification code."), Some("123456".into()));
        assert_eq!(find("Your code: 123 456"), Some("123456".into()));
        assert_eq!(find("Your OTP is 4821. Valid till 10:30"), Some("4821".into()));
        assert_eq!(find("Dinner at 1930?"), None);
        assert_eq!(find("Security alert: Rs 12999 spent on 12/10/2026"), None);
        assert_eq!(find("Verify your account by 2027"), None);
        assert_eq!(find("আপনার কোড 5521 login"), Some("5521".into()));
    }
}
