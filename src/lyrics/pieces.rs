//! NetEase's yrc and KuGou's KRC, word timed lyrics written the same way:
//!
//! ```text
//! [43060,3600](43060,120,0)To (43180,330,0)seize (43510,420,0)everything
//! [43060,3600]<0,120,0>To <120,330,0>seize <450,420,0>everything
//! ```
//!
//! A line's start and length in ms, then each piece's start and length
//! before its text. yrc times pieces from the start of the track, KRC from
//! the start of their line. A piece with no space after it runs on into the
//! next one, as the syllables of a word, or every character of a Chinese line.

use super::{Line, Word, words_text};

/// Two numbers in `open`…`close` at the start of `text`, with what follows.
fn pair(text: &str, open: char, close: char) -> Option<(u32, u32, &str)> {
    let rest = text.strip_prefix(open)?;
    let end = rest.find(close)?;
    let mut numbers = rest[..end].split(',');
    let first = numbers.next()?.trim().parse().ok()?;
    let second = numbers.next()?.trim().parse().ok()?;
    Some((first, second, &rest[end + close.len_utf8()..]))
}

/// A line naming who wrote or made the song ("作词：周杰伦"), which the two
/// catalogs time as if it were sung.
fn is_credit(text: &str) -> bool {
    const ROLES: &[&str] = &[
        "作词",
        "作曲",
        "编曲",
        "词",
        "曲",
        "制作",
        "制作人",
        "监制",
        "混音",
        "录音",
        "和声",
        "吉他",
        "贝斯",
        "鼓",
        "演唱",
        "原唱",
        "出品",
        "发行",
        "母带",
        "Lyrics",
        "Composer",
        "Producer",
        "Arranger",
    ];
    let Some((role, _)) = text.split_once([':', '：']) else {
        return false;
    };
    ROLES.contains(&role.trim())
}

/// The lines of a yrc (`krc` false) or KRC body, `None` when no line is timed.
pub fn lines(body: &str, krc: bool) -> Option<Vec<Line>> {
    let (open, close) = if krc { ('<', '>') } else { ('(', ')') };
    let mut lines = Vec::new();
    for row in body.lines() {
        let Some((line_start, _, mut rest)) = pair(row.trim_start(), '[', ']') else {
            continue;
        };
        let mut words: Vec<Word> = Vec::new();
        // A space went by since the last word, so the next is not joined.
        let mut spaced = true;
        while let Some((at, length, after)) = pair(rest, open, close) {
            // Brackets in the words themselves, "(oh)", start no piece.
            let end = after
                .match_indices(open)
                .map(|(at, _)| at)
                .find(|at| pair(&after[*at..], open, close).is_some());
            let raw = &after[..end.unwrap_or(after.len())];
            rest = &after[raw.len()..];
            let text = raw.trim();
            if text.is_empty() {
                spaced |= !raw.is_empty();
                continue;
            }
            let at_ms = if krc {
                line_start.saturating_add(at)
            } else {
                at
            };
            words.push(Word {
                text: text.to_owned(),
                at_ms,
                // A piece of no length is still shown, for a moment.
                end_ms: at_ms.saturating_add(length.max(1)),
                joined: !words.is_empty() && !spaced && !raw.starts_with(char::is_whitespace),
            });
            spaced = raw.ends_with(char::is_whitespace);
        }
        if words.is_empty() || is_credit(&words_text(&words)) {
            continue;
        }
        lines.push(Line {
            at_ms: Some(line_start.min(words[0].at_ms)),
            text: words_text(&words),
            words,
            backing: Vec::new(),
        });
    }
    lines.sort_by_key(|line| line.at_ms);
    (!lines.is_empty()).then_some(lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn yrc_pieces_are_timed_from_the_track() {
        let body = "{\"t\":0,\"c\":[{\"tx\":\"作词: \"}]}\n[43060,3600](43060,120,0)To (43180,330,0)seize (43510,200,0)every(43710,220,0)thing\n";
        let lines = lines(body, false).unwrap();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].at_ms, Some(43_060));
        assert_eq!(lines[0].text, "To seize everything");
        assert!(lines[0].words[3].joined);
        assert_eq!(lines[0].words[1].at_ms, 43_180);
        assert_eq!(lines[0].words[1].end_ms, 43_510);
    }

    #[test]
    fn krc_pieces_are_timed_from_their_line() {
        let body = "[ti:Song]\n[0,900]<0,300,0>作词<300,300,0>：<600,300,0>周杰伦\n[1000,2000]<0,300,0>你<300,300,0>好 <600,400,0>world <1000,400,0>(oh)\n";
        let lines = lines(body, true).unwrap();
        assert_eq!(lines.len(), 1, "the credit is not sung");
        assert_eq!(lines[0].text, "你好 world (oh)");
        assert_eq!(lines[0].words[1].at_ms, 1300);
        assert!(lines[0].words[1].joined);
        assert!(!lines[0].words[2].joined);
    }
}
