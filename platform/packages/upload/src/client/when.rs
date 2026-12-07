//! Instants as the builder reads them: in this machine's own time zone, with
//! its UTC offset, `Wed 2 Dec 05:37 +02:00`. The api writes a notice's
//! instants in RFC 3339 UTC, which this rewrites; an older api's
//! `at 1796182624900 (unix ms)` is read too.

use jiff::Timestamp;
use jiff::tz::TimeZone;

/// An instant in unix ms, in this machine's time zone.
pub fn local(ms: u64) -> String {
    local_in(ms, &TimeZone::system())
}

/// A notice with its instants in this machine's time zone.
pub fn notice(text: &str) -> String {
    notice_in(text, &TimeZone::system())
}

fn worded(at: Timestamp, tz: &TimeZone) -> String {
    at.to_zoned(tz.clone())
        .strftime("%a %-d %b %H:%M %:z")
        .to_string()
}

fn local_in(ms: u64, tz: &TimeZone) -> String {
    match i64::try_from(ms)
        .ok()
        .and_then(|ms| Timestamp::from_millisecond(ms).ok())
    {
        Some(at) => worded(at, tz),
        None => ms.to_string(),
    }
}

fn notice_in(text: &str, tz: &TimeZone) -> String {
    let words: Vec<&str> = text.split(' ').collect();
    let mut out: Vec<String> = Vec::with_capacity(words.len());
    let mut i = 0;
    while i < words.len() {
        let word = words[i];
        // An older api: `at <ms> (unix ms)`, the last word with any stop.
        if let (Ok(ms), Some(&"(unix"), Some(last)) =
            (word.parse::<u64>(), words.get(i + 1), words.get(i + 2))
            && let Some(rest) = last.strip_prefix("ms)")
        {
            out.push(format!("{}{rest}", local_in(ms, tz)));
            i += 3;
            continue;
        }
        let core = word.trim_end_matches(['.', ',', ';', ':', ')']);
        let rest = &word[core.len()..];
        match core
            .contains('T')
            .then(|| core.parse::<Timestamp>().ok())
            .flatten()
        {
            Some(at) => out.push(format!("{}{rest}", worded(at, tz))),
            None => out.push(word.to_string()),
        }
        i += 1;
    }
    out.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn israel() -> TimeZone {
        TimeZone::get("Asia/Jerusalem").unwrap()
    }

    #[test]
    fn an_instant_is_worded_in_the_zone_with_its_offset() {
        assert_eq!(local_in(1796182624900, &israel()), "Wed 2 Dec 05:37 +02:00");
        assert_eq!(
            local_in(1796182624900, &TimeZone::UTC),
            "Wed 2 Dec 03:37 +00:00"
        );
    }

    #[test]
    fn a_notice_s_rfc_3339_instant_is_shown_in_local_time() {
        assert_eq!(
            notice_in(
                "A rebind of wallet 0xab is waiting and takes effect 2026-12-02T03:37:04Z. If you didn't start it, stop it now.",
                &israel()
            ),
            "A rebind of wallet 0xab is waiting and takes effect Wed 2 Dec 05:37 +02:00. If you didn't start it, stop it now."
        );
    }

    #[test]
    fn an_older_api_s_unix_ms_is_shown_in_local_time() {
        assert_eq!(
            notice_in(
                "A rebind of wallet 0xab is waiting and takes effect at 1796182624900 (unix ms). If you didn't start it, stop it now.",
                &israel()
            ),
            "A rebind of wallet 0xab is waiting and takes effect at Wed 2 Dec 05:37 +02:00. If you didn't start it, stop it now."
        );
    }

    #[test]
    fn other_words_are_left_alone() {
        let text = "A move of this account's email to a@b.co is waiting for that address's link. 12 (unix).";
        assert_eq!(notice_in(text, &israel()), text);
    }
}
