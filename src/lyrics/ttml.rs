//! TTML, the shape Apple Music writes its lyrics in, which BiniLyrics and
//! Unison serve.
//!
//! ```xml
//! <p begin="0:13.148" end="0:15.705" ttm:agent="v1">
//!   <span begin="0:13.148" end="0:13.385">You</span> <span …>called</span>
//!   <span ttm:role="x-bg"><span begin="0:15.083" end="0:15.401">(Aye,</span> …</span>
//! </p>
//! ```
//!
//! A span with the `x-bg` role holds the backing vocals sung under the line.
//! The spans of a Japanese or Chinese line sit flush against each other with
//! no whitespace between them, and that is the only way to tell that a
//! syllable continues a word rather than starting one. A document timed only
//! by the line has `<p>`s with text and no spans.

use super::{Line, Word, words_text};

/// A begin or end: seconds ("1.241"), minutes ("0:01.241"), hours
/// ("1:02:03.456"), or a value with a unit ("1.5s", "500ms").
fn ms_of_clock(clock: &str) -> Option<u32> {
    let text = clock.trim();
    let (text, scale) = if let Some(ms) = text.strip_suffix("ms") {
        (ms, 1.0)
    } else if let Some(seconds) = text.strip_suffix('s') {
        (seconds, 1000.0)
    } else {
        (text, 1000.0)
    };
    let parts: Vec<&str> = text.split(':').collect();
    if text.is_empty() || parts.len() > 3 {
        return None;
    }
    let mut total = 0.0_f64;
    for part in &parts {
        if part.is_empty() || !part.chars().all(|c| c.is_ascii_digit() || c == '.') {
            return None;
        }
        total = total * 60.0 + part.parse::<f64>().ok()?;
    }
    let scale = if parts.len() > 1 { 1000.0 } else { scale };
    let ms = (total * scale).round();
    (0.0..=f64::from(u32::MAX))
        .contains(&ms)
        .then_some(ms as u32)
}

/// An attribute by its name without the prefix, so `ttm:role` and `role`
/// both answer to "role".
fn attribute<'a>(node: roxmltree::Node<'a, '_>, name: &str) -> Option<&'a str> {
    node.attributes()
        .find(|attribute| attribute.name() == name)
        .map(|attribute| attribute.value())
}

/// The words of one container, a `<p>` or the backing span inside it.
#[derive(Default)]
struct Container {
    words: Vec<Word>,
    /// Whitespace has gone by, so the next word is not joined.
    spaced: bool,
}

impl Container {
    fn push(&mut self, text: &str, at_ms: u32, end_ms: u32) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            self.spaced = true;
            return;
        }
        let leading = text.starts_with(char::is_whitespace);
        self.words.push(Word {
            text: trimmed.to_owned(),
            at_ms,
            end_ms: end_ms.max(at_ms),
            joined: !self.words.is_empty() && !self.spaced && !leading,
        });
        self.spaced = text.ends_with(char::is_whitespace);
    }
}

/// Every character under `node`, ruby and all.
fn all_text(node: roxmltree::Node<'_, '_>) -> String {
    node.descendants()
        .filter(roxmltree::Node::is_text)
        .filter_map(|text| text.text())
        .collect()
}

/// Reads the children of `node` into `line`, and the backing span's into
/// `backing`.
fn read(
    node: roxmltree::Node<'_, '_>,
    line: &mut Container,
    backing: &mut Option<Container>,
    plain: &mut String,
) {
    for child in node.children() {
        if child.is_text() {
            let text = child.text().unwrap_or_default();
            plain.push_str(text);
            if text.trim().is_empty() && !text.is_empty() {
                line.spaced = true;
            }
            continue;
        }
        if !child.is_element() || child.tag_name().name() != "span" {
            continue;
        }
        if attribute(child, "role") == Some("x-bg") {
            if backing.is_none() {
                let mut words = Container {
                    spaced: true,
                    ..Container::default()
                };
                let mut ignored = None;
                read(child, &mut words, &mut ignored, &mut String::new());
                *backing = Some(words);
            }
            continue;
        }
        let begin = attribute(child, "begin").and_then(ms_of_clock);
        match begin {
            // A timed span is one word; a span inside it is ruby or a
            // translation, and belongs to it.
            Some(at_ms) => {
                let text = all_text(child);
                plain.push_str(&text);
                let end_ms = attribute(child, "end")
                    .and_then(ms_of_clock)
                    .unwrap_or(at_ms);
                line.push(&text, at_ms, end_ms);
            }
            None => read(child, line, backing, plain),
        }
    }
}

/// The lines of a TTML document, `None` when it holds none to show. Lines
/// are timed by the word where the document times its spans.
pub fn lines(xml: &str) -> Option<Vec<Line>> {
    let document = roxmltree::Document::parse(xml).ok()?;
    let mut lines = Vec::new();
    for p in document
        .descendants()
        .filter(|node| node.is_element() && node.tag_name().name() == "p")
    {
        let mut main = Container {
            spaced: true,
            ..Container::default()
        };
        let mut backing = None;
        let mut plain = String::new();
        read(p, &mut main, &mut backing, &mut plain);
        let begin = attribute(p, "begin").and_then(ms_of_clock);
        let backing = backing.map(|container| container.words).unwrap_or_default();
        if main.words.is_empty() {
            let text = plain.split_whitespace().collect::<Vec<_>>().join(" ");
            if text.is_empty() {
                continue;
            }
            lines.push(Line {
                at_ms: begin,
                text,
                ..Line::default()
            });
            continue;
        }
        lines.push(Line {
            at_ms: begin.or(main.words.first().map(|word| word.at_ms)),
            text: words_text(&main.words),
            words: main.words,
            backing,
        });
    }
    (!lines.is_empty()).then_some(lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clocks_read_in_every_form() {
        assert_eq!(ms_of_clock("1.241"), Some(1241));
        assert_eq!(ms_of_clock("0:01.241"), Some(1241));
        assert_eq!(ms_of_clock("1:02:03.456"), Some(3_723_456));
        assert_eq!(ms_of_clock("1.5s"), Some(1500));
        assert_eq!(ms_of_clock("500ms"), Some(500));
        assert_eq!(ms_of_clock("soon"), None);
        assert_eq!(ms_of_clock(""), None);
    }

    #[test]
    fn spans_are_words_and_the_backing_span_is_backing() {
        let xml = r#"<tt xmlns="http://www.w3.org/ns/ttml" xmlns:ttm="http://www.w3.org/ns/ttml#metadata"><body><div>
<p begin="13.148" end="16.000" ttm:agent="v1"><span begin="13.148" end="13.385">You</span> <span begin="13.385" end="14.0">call</span><span begin="14.0" end="14.2">ed</span> <span ttm:role="x-bg"><span begin="15.083" end="15.401">(Aye,</span> <span begin="15.401" end="15.9">aye)</span></span></p>
<p begin="20.5" end="22">Just a line</p>
</div></body></tt>"#;
        let lines = lines(xml).unwrap();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].at_ms, Some(13_148));
        assert_eq!(lines[0].text, "You called");
        assert!(lines[0].words[2].joined, "ed runs on from call");
        assert!(!lines[0].words[1].joined);
        assert_eq!(super::super::words_text(&lines[0].backing), "(Aye, aye)");
        assert_eq!(lines[0].backing[0].at_ms, 15_083);
        assert_eq!(lines[1].at_ms, Some(20_500));
        assert_eq!(lines[1].text, "Just a line");
        assert!(lines[1].words.is_empty());
    }

    #[test]
    fn a_document_without_lines_is_none() {
        assert!(lines("<tt><body></body></tt>").is_none());
        assert!(lines("not xml").is_none());
    }
}
