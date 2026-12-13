//! Spicy Lyrics, through its Developer Platform (developers.spicylyrics.org)
//! on the user's own key.
//!
//! One request by Spotify's track id answers with the best sync there is: a
//! community one made by hand, else Apple Music's or Spotify's. A Syllable
//! sync times every syllable and carries backing vocals. Without a key the
//! source answers nothing and nothing is sent.
//!
//! The API's terms ask for the provider to be named wherever its lyrics
//! show, and for a community sync's maker and uploader to be credited and
//! linked with it: that is the answer's [`Credit`].
//!
//! An app holds its key where its user can read it, so it takes a
//! publishable key (`sl_pk_`) with the "No origin header" entry allowed; a
//! secret key is for a server. A rate limit is waited out, and a refused key
//! is not tried again for a while.

use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::Value;

use super::{Credit, Line, Lyrics, Word, words_text};

const API: &str = "https://api.spicylyrics.org/v1/lyrics/";
/// Where a key comes from.
pub const DASHBOARD: &str = "https://developers.spicylyrics.org/dashboard";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
/// A rate limit is waited out for at most this long, and for `DEFAULT_WAIT`
/// when the reply does not say; a refused key is tried again after
/// `REFUSED_WAIT`.
const MOST_WAIT: Duration = Duration::from_secs(3600);
const DEFAULT_WAIT: Duration = Duration::from_secs(60);
const REFUSED_WAIT: Duration = Duration::from_secs(600);

#[derive(Default)]
struct State {
    /// A rate limit's end.
    wait_until: Option<Instant>,
    /// The error code of the last 401 or 403, and when to try the key again.
    refused: Option<(String, Instant)>,
}

static STATE: Mutex<State> = Mutex::new(State {
    wait_until: None,
    refused: None,
});

fn state() -> std::sync::MutexGuard<'static, State> {
    STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// What is wrong with a pasted key, `None` when it looks like a publishable
/// one: `sl_pk_`, then printable ASCII, 12 characters at the least.
pub fn key_problem(key: &str) -> Option<&'static str> {
    if key.starts_with("sl_sk_") {
        return Some("That is a secret key, which belongs on a server, not in an app.");
    }
    if !key.starts_with("sl_pk_") || key.len() < 12 || !key.chars().all(|c| c.is_ascii_graphic()) {
        return Some("That is not a publishable key (sl_pk_...).");
    }
    None
}

/// Why the last request's key was refused, short enough for a settings row.
pub fn refusal() -> Option<&'static str> {
    let state = state();
    let (code, _) = state.refused.as_ref()?;
    Some(match code.as_str() {
        "origin_not_allowed" | "origins_not_configured" => {
            "Key rejected: allow \"No origin header\" for it"
        }
        "application_paused" => "Key rejected: the application is paused",
        "key_revoked" => "Key rejected: revoked",
        "key_not_found" | "key_malformed" | "malformed_authorization" => "Key rejected: not found",
        _ => "Key rejected",
    })
}

/// A key was typed in: what the old one was refused for no longer counts.
pub fn key_changed() {
    state().refused = None;
}

/// Spotify's 22 character base62 id, the only thing the API takes.
fn track_id(uri: &str) -> Option<&str> {
    let id = uri.strip_prefix("spotify:track:")?;
    (id.len() == 22 && id.chars().all(|c| c.is_ascii_alphanumeric())).then_some(id)
}

/// The track's lyrics from Spicy Lyrics, `Ok(None)` when it has none, the
/// key is not usable, or the track is not one of Spotify's. Answers are
/// cached like the other sources'.
pub async fn fetch(
    http: &reqwest::Client,
    cache_dir: &Path,
    uri: &str,
    key: &str,
) -> Result<Option<Lyrics>> {
    let Some(id) = track_id(uri) else {
        return Ok(None);
    };
    if key_problem(key).is_some() {
        return Ok(None);
    }
    let path = cache_dir.join(format!("spicy-{id}.json"));
    if let Some(cached) = super::cached(&path) {
        return Ok(cached);
    }
    let now = Instant::now();
    {
        let state = state();
        if state
            .refused
            .as_ref()
            .is_some_and(|(_, until)| now < *until)
        {
            return Ok(super::previously_found(&path));
        }
        if state.wait_until.is_some_and(|until| now < until) {
            return Ok(super::previously_found(&path));
        }
    }
    let response = http
        .get(format!("{API}{id}"))
        .bearer_auth(key)
        .header("Accept", "application/json")
        .timeout(REQUEST_TIMEOUT)
        .send()
        .await
        .map_err(reqwest::Error::without_url)
        .context("cannot reach Spicy Lyrics")?;
    let status = response.status().as_u16();
    if let Some(wait) = wait_after(status, response.headers(), std::time::SystemTime::now()) {
        log::info!("spicy lyrics: rate limited ({status}), leaving it alone for {wait:?}");
        state().wait_until = Some(Instant::now() + wait);
    }
    let body: Option<Value> = response.json().await.ok();
    match status {
        401 | 403 => {
            let code = body.as_ref().and_then(error_code).unwrap_or_default();
            log::warn!("spicy lyrics: the key was refused ({status}, {code})");
            state().refused = Some((code, Instant::now() + REFUSED_WAIT));
            Ok(super::previously_found(&path))
        }
        200 | 400 | 404 => {
            state().refused = None;
            let found = body
                .as_ref()
                .filter(|_| status == 200)
                .and_then(from_response);
            log::debug!(
                "spicy lyrics: {id} {}",
                match &found {
                    Some(lyrics) if lyrics.word_timed() => "is timed by the word",
                    Some(lyrics) if lyrics.synced => "is timed by the line",
                    Some(_) => "is not timed",
                    None => "has nothing",
                }
            );
            super::store(&path, &found);
            Ok(found)
        }
        _ => match super::previously_found(&path) {
            Some(found) => Ok(Some(found)),
            None => anyhow::bail!("Spicy Lyrics answered {status}"),
        },
    }
}

fn error_code(root: &Value) -> Option<String> {
    root.get("Body")
        .and_then(|body| body.get("error"))
        .or_else(|| root.get("error"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// A header's wait: a number of seconds or a Unix time (a `RateLimit-Reset`
/// some servers send). An HTTP date is not read; the default wait stands in.
fn seconds_in(value: Option<&reqwest::header::HeaderValue>, now: std::time::SystemTime) -> f64 {
    let Some(seconds) = value
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<f64>().ok())
    else {
        return 0.0;
    };
    if seconds > 1e9 {
        let unix = now
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |since| since.as_secs_f64());
        seconds - unix
    } else {
        seconds
    }
}

/// How long to leave the API alone after this reply: a 429 or 503 for its
/// `Retry-After`, else its `RateLimit-Reset`, else a minute; any reply with
/// no requests left until its `RateLimit-Reset`. Never more than an hour.
fn wait_after(
    status: u16,
    headers: &reqwest::header::HeaderMap,
    now: std::time::SystemTime,
) -> Option<Duration> {
    let reset = seconds_in(headers.get("RateLimit-Reset"), now);
    let wait = if status == 429 || status == 503 {
        let wait = seconds_in(headers.get(reqwest::header::RETRY_AFTER), now);
        if wait > 0.0 {
            wait
        } else if reset > 0.0 {
            reset
        } else {
            DEFAULT_WAIT.as_secs_f64()
        }
    } else {
        let left = headers
            .get("RateLimit-Remaining")
            .and_then(|value| value.to_str().ok())
            .map(str::trim);
        if left == Some("0") { reset } else { 0.0 }
    };
    (wait > 0.0).then(|| Duration::from_secs_f64(wait.min(MOST_WAIT.as_secs_f64())))
}

// ---- the response -----------------------------------------------------------

fn ms(seconds: Option<&Value>) -> Option<u32> {
    let seconds = seconds?.as_f64()?;
    (seconds.is_finite() && seconds >= 0.0).then(|| (seconds * 1000.0).round() as u32)
}

fn text_in<'a>(object: &'a Value, name: &str) -> Option<&'a str> {
    object
        .get(name)?
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

fn items<'a>(object: &'a Value, name: &str) -> &'a [Value] {
    object
        .get(name)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

/// A Lead's or a Background's syllables. `IsPartOfWord` says a syllable runs
/// on into the next one, so the next is laid flush against it.
fn syllables(part: &Value, words: &mut Vec<Word>) {
    let mut runs_on = false;
    for syllable in items(part, "Syllables") {
        let Some(text) = text_in(syllable, "Text") else {
            continue;
        };
        let at_ms = ms(syllable.get("StartTime")).unwrap_or(0);
        words.push(Word {
            // A line is one row of text to lay out.
            text: text.replace(['\n', '\r'], " "),
            at_ms,
            end_ms: ms(syllable.get("EndTime")).unwrap_or(at_ms).max(at_ms),
            joined: runs_on && !words.is_empty(),
        });
        runs_on = syllable.get("IsPartOfWord").and_then(Value::as_bool) == Some(true);
    }
}

fn syllable_lines(content: &[Value]) -> Vec<Line> {
    let mut lines = Vec::new();
    for item in content {
        let Some(lead) = item.get("Lead") else {
            continue;
        };
        let mut words = Vec::new();
        syllables(lead, &mut words);
        let Some(first) = words.first() else {
            continue;
        };
        // A line can have several background phrases; they share one row.
        let mut backing = Vec::new();
        for group in items(item, "Background") {
            let from = backing.len();
            syllables(group, &mut backing);
            if let Some(word) = backing.get_mut(from) {
                word.joined = false;
            }
        }
        lines.push(Line {
            at_ms: Some(ms(lead.get("StartTime")).unwrap_or(first.at_ms)),
            text: words_text(&words),
            words,
            backing,
        });
    }
    lines.sort_by_key(|line| line.at_ms);
    lines
}

fn is_break(text: Option<&str>) -> bool {
    text.is_none_or(|text| text == "\u{266a}")
}

/// Starts only: the words inside are not timed.
fn line_lines(content: &[Value]) -> Vec<Line> {
    let mut lines: Vec<Line> = content
        .iter()
        .filter_map(|item| {
            let text = text_in(item, "Text").filter(|text| !is_break(Some(text)))?;
            Some(Line {
                at_ms: Some(ms(item.get("StartTime"))?),
                text: text.replace(['\n', '\r'], " "),
                ..Line::default()
            })
        })
        .collect();
    lines.sort_by_key(|line| line.at_ms);
    lines
}

/// The lines as they read; an empty row between two of them is a stanza
/// break and stays an empty line.
fn static_lines(rows: &[Value]) -> Vec<Line> {
    let mut lines: Vec<Line> = Vec::new();
    for row in rows {
        let text = text_in(row, "Text");
        if is_break(text) {
            if lines.last().is_some_and(|line| !line.text.is_empty()) {
                lines.push(Line::default());
            }
            continue;
        }
        lines.push(Line {
            text: text.unwrap_or_default().to_owned(),
            ..Line::default()
        });
    }
    if lines.last().is_some_and(|line| line.text.is_empty()) {
        lines.pop();
    }
    lines
}

/// What the credit reads, and the pages it links to. A community sync names
/// the people who made it, each linked where the API gives an address; a
/// catalog's is named as the provider it is, reached through Spicy Lyrics.
fn credit(body: &Value) -> Credit {
    let plain = |text: &str| Credit {
        text: text.to_owned(),
        links: Vec::new(),
    };
    match text_in(body, "source") {
        Some("apple_music") => return plain("Apple Music via Spicy Lyrics"),
        Some("spotify") => return plain("Spotify via Spicy Lyrics"),
        Some("spicy_lyrics") => {}
        _ => return plain("Spicy Lyrics, source unknown"),
    }
    let people = body.get("UploadAttribution");
    let person = |role: &str| people.and_then(|people| people.get(role));
    let name = |role: &str| person(role).and_then(|person| text_in(person, "username"));
    let mut links: Vec<(String, String)> = Vec::new();
    for role in ["Uploader", "Maker"] {
        let Some((name, url)) = person(role)
            .and_then(|person| Some((text_in(person, "username")?, text_in(person, "url")?)))
        else {
            continue;
        };
        let web = url.starts_with("https://") || url.starts_with("http://");
        // One person can have both made and uploaded it.
        if web && !links.iter().any(|(_, held)| held == url) {
            links.push((format!("{role}: {name}"), url.to_owned()));
        }
    }
    let text = match (name("Maker"), name("Uploader")) {
        (Some(maker), Some(uploader)) if maker != uploader => {
            format!("Spicy Lyrics, synced by {maker}, uploaded by {uploader}")
        }
        (Some(person), _) | (None, Some(person)) => format!("Spicy Lyrics, synced by {person}"),
        (None, None) => "Spicy Lyrics".to_owned(),
    };
    Credit { text, links }
}

/// Parses a Get Lyrics response.
pub fn from_response(root: &Value) -> Option<Lyrics> {
    let body = root.get("Body").filter(|body| body.is_object())?;
    let (lines, synced) = match text_in(body, "Type")? {
        "Syllable" => (syllable_lines(items(body, "Content")), true),
        "Line" => (line_lines(items(body, "Content")), true),
        "Static" => (static_lines(items(body, "Lines")), false),
        _ => return None,
    };
    if lines.is_empty() {
        return None;
    }
    Some(Lyrics {
        lines,
        synced,
        instrumental: false,
        credit: Some(credit(body)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(json: &str) -> Option<Lyrics> {
        from_response(&serde_json::from_str(json).unwrap())
    }

    #[test]
    fn a_syllable_sync_times_every_syllable_and_keeps_the_backing_vocals() {
        let lyrics = parse(
            r#"{"Body":{"Type":"Syllable","source":"spicy_lyrics","StartTime":1.5,"EndTime":9,
            "UploadAttribution":{"Uploader":{"username":"up"},"Maker":{"username":"mk"}},
            "Content":[
            {"Type":"Vocal","OppositeAligned":false,"Lead":{"StartTime":1.5,"EndTime":3,"Syllables":[
            {"Text":"Ev","StartTime":1.5,"EndTime":1.8,"IsPartOfWord":true},
            {"Text":"ery","StartTime":1.8,"EndTime":2.2,"IsPartOfWord":false},
            {"Text":"day","StartTime":2.2,"EndTime":3,"IsPartOfWord":false}]},
            "Background":[{"StartTime":2.5,"EndTime":3.5,"Syllables":[{"Text":"(oh)","StartTime":2.5,"EndTime":3.5,"IsPartOfWord":true}]},
            {"StartTime":3.6,"EndTime":3.9,"Syllables":[{"Text":"(yeah)","StartTime":3.6,"EndTime":3.9}]}]},
            {"Type":"Vocal","OppositeAligned":true,"Lead":{"StartTime":4,"EndTime":9,"Syllables":[
            {"Text":"two","StartTime":4,"EndTime":9}]}}]},"Status":200,"Type":"object"}"#,
        )
        .unwrap();
        assert!(lyrics.synced && lyrics.word_timed());
        assert_eq!(lyrics.lines.len(), 2);
        let first = &lyrics.lines[0];
        assert_eq!(first.text, "Every day");
        assert_eq!(first.at_ms, Some(1500));
        assert_eq!((first.words[0].at_ms, first.words[1].end_ms), (1500, 2200));
        assert!(first.words[1].joined && !first.words[2].joined);
        assert_eq!(super::super::word_spans(&first.words), [0..2, 2..5, 6..9]);
        assert_eq!(words_text(&first.backing), "(oh) (yeah)");
        assert_eq!(lyrics.lines[1].at_ms, Some(4000));
        let credit = lyrics.credit.unwrap();
        assert_eq!(credit.text, "Spicy Lyrics, synced by mk, uploaded by up");
        assert!(credit.links.is_empty(), "no addresses, nothing to open");
    }

    #[test]
    fn the_credit_links_only_to_web_pages() {
        let credit = parse(
            r#"{"Body":{"Type":"Static","source":"spicy_lyrics","Lines":[{"Text":"a"}],
            "UploadAttribution":{"Uploader":{"username":"up","url":"javascript:x"},
            "Maker":{"username":"mk","url":"https://spicylyrics.org/u/mk"}}}}"#,
        )
        .unwrap()
        .credit
        .unwrap();
        assert_eq!(
            credit.links,
            [(
                "Maker: mk".to_owned(),
                "https://spicylyrics.org/u/mk".to_owned()
            )]
        );
        let other = parse(r#"{"Body":{"Type":"Static","source":"other","Lines":[{"Text":"a"}]}}"#);
        assert_eq!(
            other.unwrap().credit.unwrap().text,
            "Spicy Lyrics, source unknown"
        );
        let apple = parse(
            r#"{"Body":{"Type":"Line","source":"apple_music","Content":[{"Text":"a","StartTime":1}]}}"#,
        );
        assert_eq!(
            apple.unwrap().credit.unwrap().text,
            "Apple Music via Spicy Lyrics"
        );
    }

    #[test]
    fn a_line_sync_is_timed_by_the_line_and_a_static_one_not_at_all() {
        let line = parse(
            r#"{"Body":{"Type":"Line","source":"spotify","Content":[
            {"Text":"one","StartTime":1,"EndTime":2},{"Text":"♪","StartTime":2,"EndTime":3},
            {"Text":"two","StartTime":5.25,"EndTime":6}]}}"#,
        )
        .unwrap();
        assert!(line.synced && !line.word_timed());
        let times: Vec<_> = line.lines.iter().map(|line| line.at_ms).collect();
        assert_eq!(times, [Some(1000), Some(5250)]);
        let plain = parse(
            r#"{"Body":{"Type":"Static","source":"spotify","Lines":[
            {"Text":"one"},{"Text":""},{"Text":""},{"Text":"two"},{"Text":""}]}}"#,
        )
        .unwrap();
        assert!(!plain.synced);
        let texts: Vec<_> = plain.lines.iter().map(|line| line.text.as_str()).collect();
        assert_eq!(texts, ["one", "", "two"]);
        assert!(parse(r#"{"Body":{"Type":"Syllable","Content":[]}}"#).is_none());
        assert!(parse(r#"{"error":"nope"}"#).is_none());
    }

    #[test]
    fn only_a_publishable_key_and_a_spotify_track_are_asked_about() {
        assert!(key_problem("sl_pk_abcdef123456").is_none());
        assert!(
            key_problem("sl_sk_abcdef123456")
                .unwrap()
                .contains("secret")
        );
        assert!(key_problem("sl_pk_").is_some());
        assert!(key_problem("sl_pk_abc def123").is_some());
        assert!(key_problem("").is_some());
        assert_eq!(
            track_id("spotify:track:4cOdK2wGLETKBW3PvgPWqT"),
            Some("4cOdK2wGLETKBW3PvgPWqT")
        );
        assert_eq!(track_id("spotify:track:../../etc/passwd0000000"), None);
        assert_eq!(track_id("spotify:local:a:b:c:1"), None);
        assert_eq!(track_id("spotify:episode:4cOdK2wGLETKBW3PvgPWqT"), None);
    }

    #[test]
    fn a_rate_limit_is_waited_out_as_the_reply_asks() {
        use reqwest::header::{HeaderMap, HeaderValue};
        let now = std::time::UNIX_EPOCH + Duration::from_secs(2_000_000_000);
        let headers = |pairs: &[(&'static str, &'static str)]| {
            let mut map = HeaderMap::new();
            for (name, value) in pairs {
                map.insert(*name, HeaderValue::from_static(value));
            }
            map
        };
        let secs = |wait: Option<Duration>| wait.map(|wait| wait.as_secs());
        assert_eq!(secs(wait_after(200, &headers(&[]), now)), None);
        assert_eq!(secs(wait_after(429, &headers(&[]), now)), Some(60));
        assert_eq!(
            secs(wait_after(429, &headers(&[("retry-after", "7")]), now)),
            Some(7)
        );
        assert_eq!(
            secs(wait_after(
                503,
                &headers(&[("ratelimit-reset", "2000000030")]),
                now
            )),
            Some(30)
        );
        assert_eq!(
            secs(wait_after(429, &headers(&[("retry-after", "99999")]), now)),
            Some(3600)
        );
        let spent = headers(&[("ratelimit-remaining", "0"), ("ratelimit-reset", "12")]);
        assert_eq!(secs(wait_after(200, &spent, now)), Some(12));
        let left = headers(&[("ratelimit-remaining", "5"), ("ratelimit-reset", "12")]);
        assert_eq!(secs(wait_after(200, &left, now)), None);
    }
}
