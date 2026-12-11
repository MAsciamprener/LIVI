// SPDX-FileCopyrightText: 2026 MAsciamprener
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms: see NOTICE

//! Stream URLs from media servers can carry an access token in the query
//! (Jellyfin's `ApiKey`, for one). GStreamer and our own log lines print
//! whole URLs, so every line that may hold one goes through [`redact`].

/// Query keys whose value is a secret, compared without case.
const SECRET_KEYS: [&str; 5] = ["api_key", "apikey", "access_token", "token", "x-emby-token"];

fn ends_value(c: char) -> bool {
    c == '&' || c == '"' || c == '\'' || c == '>' || c == ')' || c == ';' || c.is_whitespace()
}

/// `text` with the value of every secret query key replaced by `***`.
pub fn redact(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while at < text.len() {
        let hit = SECRET_KEYS
            .iter()
            .filter_map(|key| {
                let needle = format!("{key}=");
                let mut from = at;
                while let Some(i) = lower[from..].find(&needle) {
                    let start = from + i;
                    let before = lower[..start].chars().next_back();
                    if before.is_none_or(|c| matches!(c, '?' | '&' | ' ' | '"' | '\'' | ';')) {
                        return Some((start, start + needle.len()));
                    }
                    from = start + needle.len();
                }
                None
            })
            .min();
        let Some((_, value)) = hit else {
            out.push_str(&text[at..]);
            break;
        };
        let end = text[value..]
            .find(ends_value)
            .map_or(text.len(), |i| value + i);
        out.push_str(&text[at..value]);
        if end > value {
            out.push_str("***");
        }
        at = end;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_in_a_stream_url_is_hidden() {
        let url =
            "https://jf.example/videos/abc/master.m3u8?DeviceId=d&ApiKey=0123abcd&PlaySessionId=p";
        assert_eq!(
            redact(url),
            "https://jf.example/videos/abc/master.m3u8?DeviceId=d&ApiKey=***&PlaySessionId=p"
        );
    }

    #[test]
    fn every_secret_key_and_every_end_is_found() {
        assert_eq!(
            redact("from uri=https://h/x?api_key=s3cret: error | x?token=t1 \"a?access_token=t2\""),
            "from uri=https://h/x?api_key=*** error | x?token=*** \"a?access_token=***\""
        );
        assert_eq!(redact("a?apikey=end"), "a?apikey=***");
    }

    #[test]
    fn lookalike_keys_and_plain_text_stay() {
        let text = "playbin3 plays file:///m/a.mp4?mytoken=x&tokens=2 and PlaySessionId=p";
        assert_eq!(redact(text), text);
        assert_eq!(redact(""), "");
        assert_eq!(redact("x?ApiKey=&b=1"), "x?ApiKey=&b=1");
    }

    #[test]
    fn text_outside_ascii_survives() {
        assert_eq!(redact("Ärzte?api_key=k Ü"), "Ärzte?api_key=*** Ü");
    }
}
