//! The lyrics sources that need no key or account, ported from vitrine's:
//! each is asked with only the track (its ISRC, or its title, artist and
//! length), never anything about the listener.
//!
//! - BiniLyrics (lrc.red) files Apple Music's TTML under the recording's
//!   ISRC, word timed for over a million recordings; failing that, it is
//!   searched by name.
//! - Unison holds syncs people time by hand for Better Lyrics: few tracks,
//!   but Apple's TTML at its best.
//! - NetEase Cloud Music times the words of many tracks the others only time
//!   by the line. It censors swear words with asterisks.
//! - KuGou times the words of Mandarin, Cantonese and other Asian songs.
//! - Musixmatch is the catalog Spotify licenses, and for part of it times
//!   every word (richsync), which Spotify never sends. It matches by
//!   Spotify's track id, with an anonymous token asked for as Musixmatch's
//!   iOS app asks, so it learns the track and nothing of the account.
//!
//! A recording is only taken when its length is within a few seconds of the
//! track's, so the words fall on the same beat. Every answer, "none"
//! included, is cached by the track like the other sources'.

use std::io::Read as _;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::Value;

use super::{Credit, Lyrics, Query};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(6);
/// The longest a source may take over all its requests.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(12);
/// What the two Chinese catalogs are asked as: a browser.
const BROWSER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Safari/605.1.15";

/// The keyless sources, in the order their word timing is preferred.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Musixmatch,
    BiniLyrics,
    Unison,
    NetEase,
    KuGou,
}

impl Source {
    fn key(self) -> &'static str {
        match self {
            Self::Musixmatch => "musixmatch",
            Self::BiniLyrics => "bini",
            Self::Unison => "unison",
            Self::NetEase => "netease",
            Self::KuGou => "kugou",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Musixmatch => "Musixmatch",
            Self::BiniLyrics => "BiniLyrics",
            Self::Unison => "Unison",
            Self::NetEase => "NetEase Cloud Music",
            Self::KuGou => "KuGou",
        }
    }
}

/// The track's lyrics from `source`, `Ok(None)` when it has none. `id` keys
/// the cache: the track's Spotify id, or a digest of the query.
pub async fn fetch(
    source: Source,
    http: &reqwest::Client,
    cache_dir: &Path,
    id: &str,
    spotify_id: Option<&str>,
    query: &Query,
    isrc: Option<&str>,
) -> Result<Option<Lyrics>> {
    let path = cache_dir.join(format!("{}-{id}.json", source.key()));
    if let Some(cached) = super::cached(&path) {
        return Ok(cached);
    }
    let ask = async {
        match source {
            Source::Musixmatch => musixmatch(http, cache_dir, spotify_id, query).await,
            Source::BiniLyrics => bini(http, query, isrc).await,
            Source::Unison => unison(http, query).await,
            Source::NetEase => netease(http, query).await,
            Source::KuGou => kugou(http, query).await,
        }
    };
    let answer = tokio::time::timeout(LOOKUP_TIMEOUT, ask)
        .await
        .with_context(|| format!("{} did not answer in time", source.name()))
        .and_then(|answer| answer);
    match answer {
        Ok(found) => {
            let found = found.map(|mut lyrics| {
                if lyrics.credit.is_none() {
                    lyrics.credit = Some(Credit {
                        text: source.name().to_owned(),
                        links: Vec::new(),
                    });
                }
                lyrics
            });
            log::debug!(
                "{}: {id} {}",
                source.name(),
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
        Err(error) => match super::previously_found(&path) {
            Some(found) => Ok(Some(found)),
            None => Err(error),
        },
    }
}

/// Lyrics from lines a source sent, `None` when there are none.
fn lyrics_of(lines: Vec<super::Line>) -> Option<Lyrics> {
    if lines.is_empty() {
        return None;
    }
    let synced = lines.iter().all(|line| line.at_ms.is_some());
    let mut lines = lines;
    if synced {
        lines.sort_by_key(|line| line.at_ms);
    } else {
        for line in &mut lines {
            line.at_ms = None;
            line.words.clear();
            line.backing.clear();
        }
    }
    Some(Lyrics {
        lines,
        synced,
        instrumental: false,
        credit: None,
    })
}

async fn get_json(request: reqwest::RequestBuilder) -> Result<Value> {
    let response = request
        .timeout(REQUEST_TIMEOUT)
        .send()
        .await
        .map_err(reqwest::Error::without_url)?
        .error_for_status()
        .map_err(reqwest::Error::without_url)?;
    Ok(response.json().await?)
}

async fn get_text(request: reqwest::RequestBuilder) -> Result<Option<String>> {
    let response = request
        .timeout(REQUEST_TIMEOUT)
        .send()
        .await
        .map_err(reqwest::Error::without_url)?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    let response = response
        .error_for_status()
        .map_err(reqwest::Error::without_url)?;
    Ok(Some(response.text().await?))
}

fn seconds(query: &Query) -> i64 {
    i64::from(query.duration_ms / 1000)
}

fn number(value: Option<&Value>) -> Option<i64> {
    let value = value?;
    value
        .as_i64()
        .or_else(|| value.as_f64().map(|n| n as i64))
        .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
}

fn string(value: Option<&Value>) -> Option<String> {
    let value = value?;
    value
        .as_str()
        .map(str::to_owned)
        .or_else(|| value.as_i64().map(|n| n.to_string()))
        .filter(|text| !text.is_empty())
}

// ---- matching ----

/// Text as names are matched by: letters and digits only, lowercased.
fn folded(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// The artist without whoever is featured: "A feat. B" is A.
fn lead_artist(artist: &str) -> &str {
    let lower = artist.to_lowercase();
    [
        " feat",
        " ft.",
        " featuring",
        " (feat",
        " with ",
        " x ",
        ", ",
        " & ",
    ]
    .iter()
    .filter_map(|cut| lower.find(cut))
    .min()
    .and_then(|at| artist.get(..at))
    .unwrap_or(artist)
    .trim()
}

/// Whether one name is written in a to z and the other is not ("JJ Lin",
/// 林俊杰), so the two cannot be compared.
fn other_script(credited: &str, artist: &str) -> bool {
    let latin = |text: &str| {
        text.chars()
            .filter(|c| c.is_alphabetic())
            .all(|c| c.is_ascii_alphabetic())
    };
    latin(credited) != latin(artist)
}

/// Whether a credited name names the track's artist: the folded key of
/// either holds the other's. Names in two scripts count as the same; the
/// caller lets the title decide.
fn same_artist(credited: &str, artist: &str) -> bool {
    let credited = folded(credited);
    let lead = folded(lead_artist(artist));
    if credited.is_empty() || lead.is_empty() {
        return false;
    }
    credited.contains(&lead) || lead.contains(&credited)
}

fn same_title(found: &str, title: &str) -> bool {
    let found = folded(found);
    !found.is_empty() && found == folded(title)
}

/// The title without what versions add to it: "Song (Remastered)",
/// "Song - Live" and "Song [feat. B]" are all "Song".
fn core_title(title: &str) -> String {
    let lower = title.to_lowercase();
    let cut = [" (", " [", " - ", " feat", " ft."]
        .iter()
        .filter_map(|cut| lower.find(cut))
        .filter(|&at| at > 0)
        .min()
        .and_then(|at| title.get(..at))
        .unwrap_or(title);
    folded(cut)
}

/// Whether a found title names the track: the same, or the same once what
/// versions add is taken off both. A search by artist and length alone
/// finds another song of theirs ("Ride (Unlike Pluto remix)" for Unlike
/// Pluto's "Misery"), so every search result has to pass this.
fn title_fits(found: &str, title: &str) -> bool {
    if same_title(found, title) {
        return true;
    }
    let found = core_title(found);
    !found.is_empty() && found == core_title(title)
}

// ---- BiniLyrics ----

const BINI_SEARCH: &str = "https://lyrics-api.binimum.org/";
const BINI_LENGTH_SLACK: i64 = 4;

async fn bini(http: &reqwest::Client, query: &Query, isrc: Option<&str>) -> Result<Option<Lyrics>> {
    let isrc =
        isrc.filter(|isrc| isrc.len() == 12 && isrc.chars().all(|c| c.is_ascii_alphanumeric()));
    if let Some(isrc) = isrc {
        let url = format!("https://lrc.red/s/{}.ttml", isrc.to_ascii_uppercase());
        if let Some(found) = get_text(http.get(url))
            .await?
            .and_then(|ttml| super::ttml::lines(&ttml))
            .and_then(lyrics_of)
        {
            return Ok(Some(found));
        }
    }
    if query.title.trim().is_empty() || query.artist.trim().is_empty() {
        return Ok(None);
    }
    let mut search = vec![
        ("track", query.title.clone()),
        ("artist", query.artist.clone()),
    ];
    if query.duration_ms > 0 {
        search.push(("duration", seconds(query).to_string()));
    }
    if !query.album.trim().is_empty() {
        search.push(("album", query.album.clone()));
    }
    let root = get_json(http.get(BINI_SEARCH).query(&search)).await?;
    let Some(found) = bini_best(root.get("results"), query) else {
        return Ok(None);
    };
    Ok(get_text(http.get(found))
        .await?
        .and_then(|ttml| super::ttml::lines(&ttml))
        .and_then(lyrics_of))
}

/// The address of the best of what the search found: by the track's artist,
/// within the slack of its length, word timing over line timing, then the
/// closest length.
fn bini_best(results: Option<&Value>, query: &Query) -> Option<String> {
    let seconds = seconds(query);
    results?
        .as_array()?
        .iter()
        .filter(|found| found.get("timing_type").and_then(Value::as_str) != Some("none"))
        .filter(|found| {
            found
                .get("artist_name")
                .and_then(Value::as_str)
                .is_some_and(|artist| same_artist(artist, &query.artist))
        })
        .filter(|found| {
            found
                .get("track_name")
                .and_then(Value::as_str)
                .is_none_or(|title| title_fits(title, &query.title))
        })
        .filter_map(|found| {
            let url = found.get("lyricsUrl")?.as_str()?;
            let length = number(found.get("duration")).unwrap_or(0);
            let off = if seconds > 0 && length > 0 {
                (length - seconds).abs()
            } else {
                0
            };
            if off > BINI_LENGTH_SLACK {
                return None;
            }
            let word = found.get("timing_type").and_then(Value::as_str) == Some("word");
            Some((!word, off, url.to_owned()))
        })
        .min_by_key(|(line, off, _)| (*line, *off))
        .map(|(_, _, url)| url)
}

// ---- Unison ----

const UNISON: &str = "https://unison.boidu.dev/lyrics";
const UNISON_LENGTH_SLACK: i64 = 4;

async fn unison(http: &reqwest::Client, query: &Query) -> Result<Option<Lyrics>> {
    if query.title.trim().is_empty() || query.artist.trim().is_empty() {
        return Ok(None);
    }
    let mut search = vec![
        ("song", query.title.clone()),
        ("artist", query.artist.clone()),
    ];
    if query.duration_ms > 0 {
        search.push(("duration", seconds(query).to_string()));
    }
    if !query.album.trim().is_empty() {
        search.push(("album", query.album.clone()));
    }
    let response = http
        .get(UNISON)
        .query(&search)
        .timeout(REQUEST_TIMEOUT)
        .send()
        .await
        .map_err(reqwest::Error::without_url)?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    let root: Value = response
        .error_for_status()
        .map_err(reqwest::Error::without_url)?
        .json()
        .await?;
    Ok(unison_lyrics(&root, query))
}

fn unison_lyrics(root: &Value, query: &Query) -> Option<Lyrics> {
    let data = root.get("data")?;
    // Unison also keeps LRC and plain text, which the other sources have.
    if data.get("format").and_then(Value::as_str) != Some("ttml") {
        return None;
    }
    if data.get("hidden").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    if let Some(artist) = data.get("artist").and_then(Value::as_str)
        && !same_artist(artist, &query.artist)
    {
        return None;
    }
    let length = number(data.get("duration")).unwrap_or(0);
    if query.duration_ms > 0 && length > 0 && (length - seconds(query)).abs() > UNISON_LENGTH_SLACK
    {
        return None;
    }
    let mut lyrics = lyrics_of(super::ttml::lines(data.get("lyrics")?.as_str()?)?)?;
    let maker = data
        .get("submitter")
        .and_then(|submitter| submitter.get("displayName"))
        .and_then(Value::as_str)
        .filter(|name| !name.trim().is_empty());
    lyrics.credit = Some(Credit {
        text: match maker {
            Some(name) => format!("Unison, synced by {}", name.trim()),
            None => "Unison".to_owned(),
        },
        links: Vec::new(),
    });
    Some(lyrics)
}

// ---- NetEase ----

const NETEASE: &str = "https://music.163.com/api/";
const NETEASE_LENGTH_SLACK: i64 = 3;
const TRIED_SONGS: usize = 3;

fn netease_get(http: &reqwest::Client, path: &str) -> reqwest::RequestBuilder {
    http.get(format!("{NETEASE}{path}"))
        .header(reqwest::header::REFERER, "https://music.163.com")
        .header(reqwest::header::USER_AGENT, BROWSER_AGENT)
}

async fn netease(http: &reqwest::Client, query: &Query) -> Result<Option<Lyrics>> {
    let lead = lead_artist(&query.artist);
    if query.title.trim().is_empty() || lead.is_empty() || query.duration_ms == 0 {
        return Ok(None);
    }
    let keywords = format!("{} {}", query.title, lead);
    let root = get_json(netease_get(http, "search/get").query(&[
        ("s", keywords.as_str()),
        ("type", "1"),
        ("limit", "10"),
    ]))
    .await?;
    for id in netease_songs(&root, query) {
        let root = get_json(netease_get(http, "song/lyric/v1").query(&[
            ("id", id.as_str()),
            ("lv", "1"),
            ("yv", "1"),
            ("tv", "-1"),
        ]))
        .await?;
        if let Some(found) = root
            .pointer("/yrc/lyric")
            .and_then(Value::as_str)
            .and_then(|yrc| super::pieces::lines(yrc, false))
            .and_then(lyrics_of)
        {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

/// The ids of the songs NetEase found that are the track: its artist and
/// length, nearest in length first.
fn netease_songs(root: &Value, query: &Query) -> Vec<String> {
    let seconds = seconds(query);
    let lead = lead_artist(&query.artist);
    let mut fitting: Vec<(i64, String)> = root
        .pointer("/result/songs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|song| {
            let id = string(song.get("id"))?;
            let length = number(song.get("duration")).unwrap_or(0) / 1000;
            if length <= 0 || (length - seconds).abs() > NETEASE_LENGTH_SLACK {
                return None;
            }
            let title = song.get("name").and_then(Value::as_str).unwrap_or_default();
            if !title_fits(title, &query.title) {
                return None;
            }
            let credited = song.get("artists")?.as_array()?.iter().any(|artist| {
                let name = artist
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                same_artist(name, lead) || other_script(name, lead)
            });
            credited.then_some(((length - seconds).abs(), id))
        })
        .collect();
    fitting.sort_by_key(|(off, _)| *off);
    fitting
        .into_iter()
        .take(TRIED_SONGS)
        .map(|(_, id)| id)
        .collect()
}

// ---- KuGou ----

const KUGOU_SEARCH: &str = "https://krcs.kugou.com/search";
const KUGOU_DOWNLOAD: &str = "https://lyrics.kugou.com/download";
const KUGOU_LENGTH_SLACK_MS: i64 = 8000;
/// Lyrics take a few kilobytes; anything that unpacks past this is refused.
const KUGOU_MOST_BYTES: u64 = 1 << 20;
/// The key every KuGou client XORs its packed KRC with.
const KUGOU_KEY: [u8; 16] = [
    64, 71, 97, 119, 94, 50, 116, 71, 81, 54, 49, 45, 206, 210, 110, 105,
];

async fn kugou(http: &reqwest::Client, query: &Query) -> Result<Option<Lyrics>> {
    let lead = lead_artist(&query.artist);
    if folded(&query.title).is_empty() || folded(lead).is_empty() {
        return Ok(None);
    }
    let keyword = format!("{lead} - {}", query.title);
    let duration = (u64::from(query.duration_ms)).to_string();
    let mut search = vec![
        ("ver", "1"),
        ("man", "yes"),
        ("client", "mobi"),
        ("hash", ""),
        ("album_audio_id", ""),
        ("keyword", keyword.as_str()),
    ];
    if query.duration_ms > 0 {
        search.push(("duration", duration.as_str()));
    }
    let root = get_json(
        http.get(KUGOU_SEARCH)
            .header(reqwest::header::USER_AGENT, BROWSER_AGENT)
            .query(&search),
    )
    .await?;
    for (id, access_key) in kugou_candidates(&root, query) {
        let root = get_json(
            http.get(KUGOU_DOWNLOAD)
                .header(reqwest::header::USER_AGENT, BROWSER_AGENT)
                .query(&[
                    ("ver", "1"),
                    ("client", "pc"),
                    ("id", id.as_str()),
                    ("accesskey", access_key.as_str()),
                    ("fmt", "krc"),
                    ("charset", "utf8"),
                ]),
        )
        .await?;
        if number(root.get("status")) != Some(200) {
            continue;
        }
        if let Some(found) = root
            .get("content")
            .and_then(Value::as_str)
            .and_then(kugou_krc)
            .and_then(|krc| super::pieces::lines(&krc, true))
            .and_then(lyrics_of)
        {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

/// The id and access key of each of KuGou's lyrics for the track: its title,
/// singer and length, user uploads left out, nearest in length first.
fn kugou_candidates(root: &Value, query: &Query) -> Vec<(String, String)> {
    let ms = i64::from(query.duration_ms);
    let lead = lead_artist(&query.artist);
    let mut fitting: Vec<(i64, String, String)> = root
        .get("candidates")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|candidate| {
            let id = string(candidate.get("id"))?;
            let access_key = string(candidate.get("accesskey"))?;
            if candidate.get("product_from").and_then(Value::as_str) == Some("ugc") {
                return None;
            }
            let song = candidate.get("song").and_then(Value::as_str)?;
            let singer = candidate.get("singer").and_then(Value::as_str)?;
            if !title_fits(song, &query.title) {
                return None;
            }
            if !same_artist(singer, lead) && !other_script(singer, lead) {
                return None;
            }
            let length = number(candidate.get("duration")).unwrap_or(0);
            let off = if ms > 0 && length > 0 {
                (length - ms).abs()
            } else {
                0
            };
            (off <= KUGOU_LENGTH_SLACK_MS).then_some((off, id, access_key))
        })
        .collect();
    fitting.sort_by_key(|(off, ..)| *off);
    fitting
        .into_iter()
        .take(TRIED_SONGS)
        .map(|(_, id, key)| (id, key))
        .collect()
}

/// KRC text from a download's content: base64 of "krc1", then the zlib of
/// the text XORed with KuGou's key.
fn kugou_krc(content: &str) -> Option<String> {
    use base64::Engine as _;
    let packed = base64::engine::general_purpose::STANDARD
        .decode(content.trim())
        .ok()?;
    let zipped = packed.strip_prefix(b"krc1")?;
    if zipped.is_empty() || zipped.len() as u64 > KUGOU_MOST_BYTES {
        return None;
    }
    let unmasked: Vec<u8> = zipped
        .iter()
        .enumerate()
        .map(|(index, byte)| byte ^ KUGOU_KEY[index % KUGOU_KEY.len()])
        .collect();
    let mut text = String::new();
    flate2::read::ZlibDecoder::new(unmasked.as_slice())
        .take(KUGOU_MOST_BYTES)
        .read_to_string(&mut text)
        .ok()?;
    Some(text)
}

// ---- Musixmatch ----

const MUSIXMATCH: &str = "https://apic-appmobile.musixmatch.com/ws/1.1/";
const MUSIXMATCH_APP: &str = "mac-ios-v2.0";
/// After Musixmatch refused a token, typically with a captcha, it is not
/// asked for another for this long.
const MUSIXMATCH_TOKEN_PAUSE: Duration = Duration::from_secs(600);

#[derive(Default)]
struct Token {
    token: Option<String>,
    refused_at: Option<std::time::Instant>,
}

static MUSIXMATCH_TOKEN: tokio::sync::Mutex<Token> = tokio::sync::Mutex::const_new(Token {
    token: None,
    refused_at: None,
});

/// token.get answers a request without the app's headers with a captcha.
fn musixmatch_get(http: &reqwest::Client, method: &str) -> reqwest::RequestBuilder {
    http.get(format!("{MUSIXMATCH}{method}"))
        .query(&[("format", "json"), ("app_id", MUSIXMATCH_APP)])
        .header(reqwest::header::ACCEPT, "application/json")
        .header("x-mxm-app-version", "10.1.1")
        .header(
            "X-User-Agent",
            "Musixmatch/2025120901 CFNetwork/3860.300.31 Darwin/25.2.0",
        )
}

/// The token kept from before, in memory or beside the cache; else a new
/// one, unless the last ask was refused a moment ago.
async fn musixmatch_token(
    http: &reqwest::Client,
    cache_dir: &Path,
    renew: bool,
) -> Result<Option<String>> {
    let path = cache_dir.join("musixmatch-token");
    let mut kept = MUSIXMATCH_TOKEN.lock().await;
    if renew {
        kept.token = None;
        let _ = std::fs::remove_file(&path);
    }
    if kept.token.is_none() {
        kept.token = std::fs::read_to_string(&path)
            .ok()
            .map(|token| token.trim().to_owned())
            .filter(|token| !token.is_empty());
    }
    if let Some(token) = &kept.token {
        return Ok(Some(token.clone()));
    }
    if kept
        .refused_at
        .is_some_and(|at| at.elapsed() < MUSIXMATCH_TOKEN_PAUSE)
    {
        return Ok(None);
    }
    let root = get_json(musixmatch_get(http, "token.get")).await?;
    let token = root
        .pointer("/message/body/user_token")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty() && *token != "UpgradeRequired")
        .map(str::to_owned);
    match &token {
        Some(token) => {
            let _ = std::fs::create_dir_all(cache_dir);
            let _ = std::fs::write(&path, token);
            kept.refused_at = None;
        }
        None => {
            log::info!(
                "musixmatch: no token ({:?})",
                root.pointer("/message/header/hint")
            );
            kept.refused_at = Some(std::time::Instant::now());
        }
    }
    kept.token.clone_from(&token);
    Ok(token)
}

async fn musixmatch(
    http: &reqwest::Client,
    cache_dir: &Path,
    spotify_id: Option<&str>,
    query: &Query,
) -> Result<Option<Lyrics>> {
    // The matcher goes by Spotify's id; a local file, which has none, by
    // its names and length.
    let mut matcher = match spotify_id {
        Some(id) => vec![("track_spotify_id", id.to_owned())],
        None if !query.title.trim().is_empty() => {
            let mut by_name = vec![
                ("q_track", query.title.clone()),
                ("q_artist", query.artist.clone()),
                ("q_album", query.album.clone()),
            ];
            if query.duration_ms > 0 {
                by_name.push(("q_duration", seconds(query).to_string()));
            }
            by_name
        }
        None => return Ok(None),
    };
    matcher.extend([
        ("namespace", "lyrics_richsynched".to_owned()),
        ("subtitle_format", "mxm".to_owned()),
        ("optional_calls", "track.richsync".to_owned()),
        ("richsync_compact_type", "words".to_owned()),
    ]);
    for renew in [false, true] {
        let Some(token) = musixmatch_token(http, cache_dir, renew).await? else {
            return Ok(None);
        };
        let root = get_json(
            musixmatch_get(http, "macro.subtitles.get")
                .query(&matcher)
                .query(&[("usertoken", token.as_str())]),
        )
        .await?;
        let status = number(root.pointer("/message/header/status_code"));
        if status == Some(401) && !renew {
            log::info!("musixmatch: the token is no longer accepted, asking for a new one");
            continue;
        }
        if status != Some(200) {
            anyhow::bail!("Musixmatch answered {}", status.unwrap_or(0));
        }
        return Ok(root
            .pointer("/message/body/macro_calls")
            .and_then(musixmatch_lyrics));
    }
    Ok(None)
}

/// A value Musixmatch sends as a number, a bool or a string of either.
fn truthy(value: Option<&Value>) -> bool {
    value.is_some_and(|value| {
        value.as_bool().unwrap_or(false) || number(Some(value)).is_some_and(|n| n != 0)
    })
}

fn seconds_ms(value: Option<&Value>) -> Option<u32> {
    let seconds = value?.as_f64().or_else(|| value?.as_str()?.parse().ok())?;
    let ms = (seconds * 1000.0).round();
    (0.0..=f64::from(u32::MAX))
        .contains(&ms)
        .then_some(ms as u32)
}

/// The best shape macro.subtitles.get found: the time of every word, else
/// of every line, else the plain text.
fn musixmatch_lyrics(calls: &Value) -> Option<Lyrics> {
    let call = |name: &str, path: &str| calls.get(name)?.pointer(&format!("/message/body{path}"));
    if truthy(call("matcher.track.get", "/track/instrumental")) {
        return None;
    }
    let mut lyrics = None;
    if let Some(richsync) = call("track.richsync.get", "/richsync")
        && !truthy(richsync.get("restricted"))
    {
        lyrics = richsync
            .get("richsync_body")
            .and_then(Value::as_str)
            .and_then(|body| serde_json::from_str::<Value>(body).ok())
            .and_then(|body| richsync_lyrics(&body));
    }
    if lyrics.is_none()
        && let Some(subtitle) = call("track.subtitles.get", "/subtitle_list/0/subtitle")
        && !truthy(subtitle.get("restricted"))
    {
        lyrics = subtitle
            .get("subtitle_body")
            .and_then(Value::as_str)
            .and_then(|body| serde_json::from_str::<Value>(body).ok())
            .and_then(|body| subtitle_lyrics(&body));
    }
    if lyrics.is_none()
        && let Some(plain) = call("track.lyrics.get", "/lyrics")
        && !truthy(plain.get("restricted"))
    {
        lyrics = plain
            .get("lyrics_body")
            .and_then(Value::as_str)
            .map(|body| {
                body.lines()
                    .map(|line| super::Line {
                        text: line.trim_end().to_owned(),
                        ..super::Line::default()
                    })
                    .collect::<Vec<_>>()
            })
            .filter(|lines| lines.iter().any(|line| !line.text.is_empty()))
            .and_then(lyrics_of);
    }
    lyrics
}

/// `[{"ts": 27.16, "te": 28.25, "x": "I've been", "l": [{"c": "I've", "o": 0}, {"c": " ", "o": 0.41}, …]}]`:
/// `o` from the line's start, a space entry between two words. A word is
/// sung until the next one starts, the last until the line ends.
fn richsync_lyrics(body: &Value) -> Option<Lyrics> {
    let mut lines = Vec::new();
    for entry in body.as_array()? {
        let Some(start) = seconds_ms(entry.get("ts")) else {
            continue;
        };
        let end = seconds_ms(entry.get("te")).unwrap_or(start).max(start);
        let mut words: Vec<super::Word> = Vec::new();
        let mut spaced = true;
        for part in entry
            .get("l")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let Some(raw) = part.get("c").and_then(Value::as_str) else {
                continue;
            };
            let at_ms = start.saturating_add(seconds_ms(part.get("o")).unwrap_or(0));
            let text = raw.trim();
            if text.is_empty() {
                spaced = true;
                continue;
            }
            if let Some(last) = words.last_mut() {
                last.end_ms = at_ms.max(last.at_ms);
            }
            words.push(super::Word {
                text: text.to_owned(),
                at_ms,
                end_ms: end.max(at_ms),
                joined: !words.is_empty() && !spaced && !raw.starts_with(char::is_whitespace),
            });
            spaced = raw.ends_with(char::is_whitespace);
        }
        if words.is_empty() {
            continue;
        }
        lines.push(super::Line {
            at_ms: Some(start),
            text: super::words_text(&words),
            words,
            backing: Vec::new(),
        });
    }
    lyrics_of(lines)
}

/// `[{"text": "Yeah", "time": {"total": 3.32}}, …]`, an empty text a break.
fn subtitle_lyrics(body: &Value) -> Option<Lyrics> {
    let lines: Vec<super::Line> = body
        .as_array()?
        .iter()
        .filter_map(|entry| {
            Some(super::Line {
                at_ms: Some(seconds_ms(entry.pointer("/time/total"))?),
                text: entry
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .trim()
                    .to_owned(),
                ..super::Line::default()
            })
        })
        .collect();
    if lines.iter().all(|line| line.text.is_empty()) {
        return None;
    }
    lyrics_of(lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(title: &str, artist: &str, seconds: u32) -> Query {
        Query {
            artist: artist.into(),
            title: title.into(),
            album: String::new(),
            duration_ms: seconds * 1000,
        }
    }

    #[test]
    fn artists_match_without_whoever_is_featured() {
        assert_eq!(lead_artist("The Weeknd feat. Daft Punk"), "The Weeknd");
        assert_eq!(lead_artist("Martin Roth"), "Martin Roth");
        assert!(same_artist("The Weeknd, ROSALÍA", "The Weeknd"));
        assert!(same_artist("THE WEEKND", "The Weeknd ft. Someone"));
        assert!(!same_artist("All Hail The Queen", "The Weeknd"));
        assert!(other_script("林俊杰", "JJ Lin"));
        assert!(!other_script("JJ Lin", "JJ Lin"));
    }

    #[test]
    fn bini_takes_the_artists_word_timed_recording_of_the_same_length() {
        let results = serde_json::json!([
            {"artist_name": "The Weeknd", "duration": 198, "lyricsUrl": "line", "timing_type": "line"},
            {"artist_name": "All Hail The Queen", "duration": 200, "lyricsUrl": "cover", "timing_type": "word"},
            {"artist_name": "The Weeknd", "duration": 230, "lyricsUrl": "long", "timing_type": "word"},
            {"artist_name": "The Weeknd", "duration": 201, "lyricsUrl": "word", "timing_type": "word"},
            {"artist_name": "The Weeknd", "duration": 200, "lyricsUrl": "none", "timing_type": "none"}
        ]);
        let query = query("Blinding Lights", "The Weeknd", 200);
        assert_eq!(bini_best(Some(&results), &query).as_deref(), Some("word"));
    }

    #[test]
    fn netease_tries_the_artists_songs_nearest_in_length() {
        let root = serde_json::json!({"result": {"songs": [
            {"id": 1, "name": "Song", "duration": 250_000, "artists": [{"name": "Artist"}]},
            {"id": 2, "name": "Song", "duration": 201_000, "artists": [{"name": "Artist"}]},
            {"id": 3, "name": "Song", "duration": 200_400, "artists": [{"name": "Artist"}]},
            {"id": 4, "name": "Song", "duration": 200_000, "artists": [{"name": "Someone else"}]}
        ]}});
        assert_eq!(
            netease_songs(&root, &query("Song", "Artist", 200)),
            ["3", "2"]
        );
    }

    /// Another song by the artist, as long as the track, is not its lyrics
    /// (Unlike Pluto's "Misery" got twenty one pilots' "Ride").
    #[test]
    fn searches_keep_only_the_same_title() {
        let root = serde_json::json!({"result": {"songs": [
            {"id": 1, "name": "Ride (Unlike Pluto remix)", "duration": 196_000,
             "artists": [{"name": "Unlike Pluto"}, {"name": "twenty one pilots"}]},
            {"id": 2, "name": "Misery - Remastered", "duration": 194_000,
             "artists": [{"name": "Unlike Pluto"}]}
        ]}});
        assert_eq!(
            netease_songs(&root, &query("Misery", "Unlike Pluto", 194)),
            ["2"]
        );
        let results = serde_json::json!([
            {"artist_name": "Unlike Pluto", "track_name": "Hollow", "duration": 194,
             "lyricsUrl": "hollow", "timing_type": "word"},
            {"artist_name": "Unlike Pluto", "track_name": "Misery", "duration": 194,
             "lyricsUrl": "misery", "timing_type": "line"}
        ]);
        assert_eq!(
            bini_best(Some(&results), &query("Misery", "Unlike Pluto", 194)).as_deref(),
            Some("misery")
        );
        assert!(title_fits("Song (feat. B)", "Song"));
        assert!(title_fits("Song", "Song - Live at Wembley"));
        assert!(!title_fits("Songbird", "Song"));
        assert!(!title_fits("(Intro)", "Outro"));
    }

    #[test]
    fn kugou_unpacks_its_krc() {
        use std::io::Write as _;
        let krc = "[1000,500]<0,250,0>Hel<250,250,0>lo\n";
        let mut zipper =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        zipper.write_all(krc.as_bytes()).unwrap();
        let mut packed = b"krc1".to_vec();
        packed.extend(
            zipper
                .finish()
                .unwrap()
                .iter()
                .enumerate()
                .map(|(index, byte)| byte ^ KUGOU_KEY[index % KUGOU_KEY.len()]),
        );
        use base64::Engine as _;
        let content = base64::engine::general_purpose::STANDARD.encode(packed);
        assert_eq!(kugou_krc(&content).as_deref(), Some(krc));
        assert!(kugou_krc("bm90IGtyYw==").is_none());
        let root = serde_json::json!({"candidates": [
            {"id": "1", "accesskey": "a", "song": "Hello", "singer": "Artist", "duration": 200_500, "product_from": "ugc"},
            {"id": "2", "accesskey": "b", "song": "Hello", "singer": "Artist", "duration": 200_500},
            {"id": "3", "accesskey": "c", "song": "Goodbye", "singer": "Artist", "duration": 200_000}
        ]});
        assert_eq!(
            kugou_candidates(&root, &query("Hello", "Artist", 200)),
            [("2".to_owned(), "b".to_owned())]
        );
    }

    #[test]
    fn musixmatch_takes_richsync_over_subtitles() {
        let richsync = r#"[{"ts":27.369,"te":28.18,"l":[{"c":"I've","o":0},{"c":" ","o":0.278},{"c":"been","o":0.333},{"c":" ","o":0.477},{"c":"try","o":0.521},{"c":"na","o":0.6}],"x":"I've been tryna"}]"#;
        let subtitles = r#"[{"text":"Line","time":{"total":1.5}},{"text":"","time":{"total":9}}]"#;
        let calls = serde_json::json!({
            "matcher.track.get": {"message": {"body": {"track": {"instrumental": 0}}}},
            "track.richsync.get": {"message": {"body": {"richsync": {"restricted": 0, "richsync_body": richsync}}}},
            "track.subtitles.get": {"message": {"body": {"subtitle_list": [{"subtitle": {"restricted": 0, "subtitle_body": subtitles}}]}}}
        });
        let found = musixmatch_lyrics(&calls).unwrap();
        assert!(found.word_timed());
        let line = &found.lines[0];
        assert_eq!(line.text, "I've been tryna");
        assert_eq!(line.words[0].end_ms, 27_702, "sung until the next word");
        assert!(line.words[3].joined);
        assert_eq!(line.words[3].end_ms, 28_180, "the last until the line ends");

        let mut no_richsync = calls.clone();
        no_richsync["track.richsync.get"] = serde_json::json!({"message": {"body": ""}});
        let found = musixmatch_lyrics(&no_richsync).unwrap();
        assert!(found.synced && !found.word_timed());
        assert_eq!(found.lines[0].at_ms, Some(1500));
        assert_eq!(found.lines[1].text, "", "a break");

        let mut instrumental = calls;
        instrumental["matcher.track.get"] =
            serde_json::json!({"message": {"body": {"track": {"instrumental": 1}}}});
        assert!(musixmatch_lyrics(&instrumental).is_none());
    }

    #[test]
    fn unison_keeps_ttml_by_the_artist_and_credits_its_maker() {
        let ttml = r#"<tt><body><div><p begin="1" end="2"><span begin="1" end="1.5">Hi</span> <span begin="1.5" end="2">there</span></p></div></body></tt>"#;
        let root = serde_json::json!({"data": {"format": "ttml", "artist": "Artist", "lyrics": ttml, "submitter": {"displayName": "omnyx"}}});
        let found = unison_lyrics(&root, &query("Song", "Artist", 200)).unwrap();
        assert!(found.word_timed());
        assert_eq!(found.credit.unwrap().text, "Unison, synced by omnyx");
        let elsewhere =
            serde_json::json!({"data": {"format": "ttml", "artist": "Other", "lyrics": ttml}});
        assert!(unison_lyrics(&elsewhere, &query("Song", "Artist", 200)).is_none());
        let lrc = serde_json::json!({"data": {"format": "lrc", "artist": "Artist", "lyrics": "[00:01.00]Hi"}});
        assert!(unison_lyrics(&lrc, &query("Song", "Artist", 200)).is_none());
    }
}
