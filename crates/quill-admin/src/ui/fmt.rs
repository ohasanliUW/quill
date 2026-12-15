//! Text for people: money, ids, times.

use chrono::{DateTime, Utc};
use quill_sdk::Currency;

/// An amount in minor units as a decimal with the currency's own number of
/// places and thousands separators: `123456` cents is `1,234.56`.
pub fn amount(currency: Currency, minor: i128) -> String {
    let places = u32::from(currency.exponent());
    let scale = 10u128.pow(places);
    let magnitude = minor.unsigned_abs();
    let (whole, fraction) = (magnitude / scale, magnitude % scale);
    let sign = if minor < 0 { "-" } else { "" };
    if places == 0 {
        format!("{sign}{}", group(whole))
    } else {
        format!(
            "{sign}{}.{fraction:0width$}",
            group(whole),
            width = places as usize
        )
    }
}

pub fn amount_unsigned(currency: Currency, minor: u128) -> String {
    match i128::try_from(minor) {
        Ok(minor) => amount(currency, minor),
        // Beyond i128 there is no sensible money; show the raw count.
        Err(_) => format!("{minor} (minor units)"),
    }
}

fn group(n: u128) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// An id shortened to its head and tail. The head of a time-based id is its
/// timestamp, so the tail is what tells two ids apart.
pub fn short_id(id: &str) -> String {
    if id.len() <= 14 {
        return id.to_owned();
    }
    format!("{}…{}", &id[..8], &id[id.len() - 4..])
}

/// A ledger timestamp, in nanoseconds since the UNIX epoch.
pub fn ledger_time(nanos: u64) -> String {
    let secs = i64::try_from(nanos / 1_000_000_000).unwrap_or(i64::MAX);
    let sub = u32::try_from(nanos % 1_000_000_000).unwrap_or(0);
    DateTime::from_timestamp(secs, sub).map_or_else(|| nanos.to_string(), |t| datetime(&t))
}

pub fn datetime(t: &DateTime<Utc>) -> String {
    t.format("%Y-%m-%d %H:%M:%S UTC").to_string()
}

/// Up to two capital letters for an avatar.
pub fn initials(name: &str) -> String {
    let letters: String = name
        .split(|c: char| !c.is_alphanumeric())
        .filter_map(|w| w.chars().next())
        .take(2)
        .flat_map(char::to_uppercase)
        .collect();
    if letters.is_empty() {
        "?".into()
    } else {
        letters
    }
}

/// An account number with all but its last four characters hidden.
pub fn masked(number: &str) -> String {
    let tail: String = number
        .chars()
        .rev()
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("•••• {tail}")
}

/// `snake_case` as words: `customer_claim` is `Customer claim`.
pub fn words(slug: &str) -> String {
    let mut s = slug.replace('_', " ");
    if let Some(first) = s.get_mut(0..1) {
        first.make_ascii_uppercase();
    }
    s
}

/// A query string from the pairs that have a value, percent-encoded.
pub fn query_string(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .filter(|(_, v)| !v.is_empty())
        .map(|(k, v)| format!("{}={}", encode(k), encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

fn encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amounts_use_the_currencys_places_and_group_thousands() {
        assert_eq!(amount(Currency::Usd, 123_456), "1,234.56");
        assert_eq!(amount(Currency::Usd, 5), "0.05");
        assert_eq!(amount(Currency::Usd, 0), "0.00");
        assert_eq!(amount(Currency::Usd, -100_000_000), "-1,000,000.00");
        assert_eq!(amount(Currency::Jpy, 1_234_567), "1,234,567");
        assert_eq!(amount(Currency::Jpy, -7), "-7");
    }

    #[test]
    fn the_largest_amounts_do_not_overflow() {
        assert!(amount(Currency::Usd, i128::MIN).starts_with('-'));
        assert!(amount_unsigned(Currency::Usd, u128::MAX).contains("minor units"));
    }

    #[test]
    fn ids_keep_their_head_and_tail() {
        let id = "019b3c52-aaaa-bbbb-cccc-0123456789ab";
        assert_eq!(short_id(id), "019b3c52…89ab");
        assert_eq!(short_id("acme"), "acme");
    }

    #[test]
    fn ledger_times_read_as_utc() {
        assert_eq!(ledger_time(0), "1970-01-01 00:00:00 UTC");
        assert_eq!(
            ledger_time(1_700_000_000_000_000_000),
            "2023-11-14 22:13:20 UTC"
        );
    }

    #[test]
    fn initials_come_from_the_first_two_words() {
        assert_eq!(initials("ada lovelace"), "AL");
        assert_eq!(initials("ada.lovelace@example.com"), "AL");
        assert_eq!(initials("Cher"), "C");
        assert_eq!(initials(""), "?");
    }

    #[test]
    fn account_numbers_are_masked_but_for_four() {
        assert_eq!(masked("123456789"), "•••• 6789");
        assert_eq!(masked("12"), "•••• 12");
    }

    #[test]
    fn slugs_become_words() {
        assert_eq!(words("customer_claim"), "Customer claim");
        assert_eq!(words(""), "");
    }

    #[test]
    fn query_strings_skip_empty_values_and_encode_the_rest() {
        assert_eq!(
            query_string(&[("a", "x y"), ("b", ""), ("c", "é&=")]),
            "a=x%20y&c=%C3%A9%26%3D"
        );
    }
}
