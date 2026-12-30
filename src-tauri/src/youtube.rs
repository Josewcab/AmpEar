use crate::discover_ranker::{DiscoverOptions, DiscoverRanker, RelatedRawHit, TagSample};
use crate::perflog::PerfLogger;
use crate::proxy::ProxyState;
use crate::search_ranker::{CleanAudioReason, RawSearchHit, SearchRanker};
use crate::ytdlp::{PlaylistExtraction, TrackItem};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use url::Url;

const INNERTUBE_BROWSE_URL: &str = "https://www.youtube.com/youtubei/v1/browse?prettyPrint=false";
const INNERTUBE_SEARCH_URL: &str = "https://www.youtube.com/youtubei/v1/search?prettyPrint=false";
const INNERTUBE_NEXT_URL: &str = "https://www.youtube.com/youtubei/v1/next?prettyPrint=false";
const YTM_INNERTUBE_NEXT_URL: &str = "https://music.youtube.com/youtubei/v1/next?prettyPrint=false";
const INNERTUBE_PLAYER_URL: &str = "https://www.youtube.com/youtubei/v1/player?prettyPrint=false";
const TAG_HTTP_TIMEOUT: Duration = Duration::from_secs(5);
const DISCOVER_HTTP_TIMEOUT: Duration = Duration::from_secs(5);
const YTM_HTTP_TIMEOUT: Duration = Duration::from_millis(3500);
pub(crate) const INNERTUBE_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const SEARCH_CACHE_CAPACITY: usize = 15;
const SEARCH_CACHE_TTL: Duration = Duration::from_secs(10 * 60);
const SEARCH_HTTP_TIMEOUT: Duration = Duration::from_secs(12);
const PLAYLIST_HTTP_TIMEOUT: Duration = Duration::from_secs(8);
pub(crate) const MAX_INNERTUBE_JSON_BYTES: usize = 4 * 1024 * 1024;
const MAX_PLAYLIST_JSON_BYTES: usize = 6 * 1024 * 1024;
const MAX_YT_TEXT_CHARS: usize = 240;

fn is_json_content_type(ct: Option<&str>) -> bool {
    let Some(raw) = ct else {
        return false;
    };
    let mime = raw.split(';').next().unwrap_or("").trim();
    mime.eq_ignore_ascii_case("application/json") || mime.to_ascii_lowercase().ends_with("+json")
}

/// Reads and parses an upstream JSON API response with strict `Content-Type` validation,
/// total deadline enforcement, and a hard byte ceiling via chunked streaming (prevents
/// HTML error-page buffering and oversized/OOM payloads from compromised endpoints).
pub(crate) async fn read_bounded_json_response(
    mut resp: reqwest::Response,
    timeout: Duration,
    max_bytes: usize,
) -> Option<Value> {
    if !resp.status().is_success() {
        return None;
    }
    let ct = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok());
    if !is_json_content_type(ct) {
        return None;
    }
    if resp
        .content_length()
        .is_some_and(|len| len as usize > max_bytes)
    {
        return None;
    }

    let deadline = Instant::now() + timeout;
    let mut buf = Vec::with_capacity(16 * 1024);
    loop {
        let remaining = deadline.checked_duration_since(Instant::now())?;
        let next_chunk = tokio::time::timeout(remaining, resp.chunk())
            .await
            .ok()?
            .ok()?;
        let Some(chunk) = next_chunk else {
            break;
        };
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return None;
        }
        buf.extend_from_slice(&chunk);
    }
    if buf.is_empty() {
        return None;
    }
    serde_json::from_slice(&buf).ok()
}

fn is_unsafe_bidi_or_invisible(c: char) -> bool {
    matches!(
        c,
        '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{061C}'
            | '\u{FEFF}'
    )
}

fn sanitize_yt_display_text(raw: &str) -> Option<String> {
    let mut cleaned = String::with_capacity(raw.len().min(MAX_YT_TEXT_CHARS));
    let mut char_count = 0usize;
    for ch in raw.chars() {
        if is_unsafe_bidi_or_invisible(ch) {
            continue;
        }
        let mapped = if ch.is_control() {
            if matches!(ch, '\n' | '\r' | '\t') {
                ' '
            } else {
                continue;
            }
        } else {
            ch
        };
        cleaned.push(mapped);
        char_count += 1;
        if char_count >= MAX_YT_TEXT_CHARS {
            break;
        }
    }
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Debug, Clone, Serialize)]
pub struct SearchResultItem {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub duration: Option<f64>,
    pub source: String,
    pub target: String,
    pub is_official_audio: bool,
    pub is_live: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub from_anchor: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub matches_primary_tag: bool,
    /// True when Strict Discover had a sparse/cold-start artist graph (e.g. brand-new debut act)
    /// and fell back to generic Mix/tag search, so the UI can gently suggest adding custom tags.
    #[serde(skip_serializing_if = "is_false")]
    pub sparse_seed: bool,
    /// True when this fast-start track was emitted while the background 50-artist pool is still
    /// warming up (`stage=init`), signalling the frontend to top up `#3..#6` once the pool closes.
    #[serde(skip_serializing_if = "is_false")]
    pub pool_warming: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct CleanAudioResolution {
    pub item: SearchResultItem,
    pub upgraded: bool,
    pub keep_original_mix_seed: bool,
    pub rejected_karaoke: bool,
    pub reason: String,
}

#[derive(Debug, Clone)]
struct SearchCacheEntry {
    items: Vec<SearchResultItem>,
    created_at: Instant,
    last_used: Instant,
}

pub struct SearchCache {
    entries: Mutex<HashMap<String, SearchCacheEntry>>,
}

impl SearchCache {
    pub fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }

    pub fn get(&self, normalized_key: &str) -> Option<Vec<SearchResultItem>> {
        let mut map = self.entries.lock().ok()?;
        let now = Instant::now();
        if let Some(entry) = map.get_mut(normalized_key) {
            if now.duration_since(entry.created_at) <= SEARCH_CACHE_TTL {
                entry.last_used = now;
                return Some(entry.items.clone());
            }
            map.remove(normalized_key);
        }
        None
    }

    pub fn insert(&self, normalized_key: String, items: Vec<SearchResultItem>) {
        let Ok(mut map) = self.entries.lock() else {
            return;
        };
        let now = Instant::now();
        map.insert(
            normalized_key,
            SearchCacheEntry {
                items,
                created_at: now,
                last_used: now,
            },
        );
        while map.len() > SEARCH_CACHE_CAPACITY {
            if let Some(oldest_key) = map
                .iter()
                .min_by_key(|(_, v)| v.last_used)
                .map(|(k, _)| k.clone())
            {
                map.remove(&oldest_key);
            } else {
                break;
            }
        }
    }
}

pub struct SearchCancellation {
    generation: AtomicU64,
    notify: Notify,
}

impl SearchCancellation {
    pub fn new() -> Self {
        Self {
            generation: AtomicU64::new(0),
            notify: Notify::new(),
        }
    }

    pub fn next_ticket(&self) -> u64 {
        let gen = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        self.notify.notify_waiters();
        gen
    }

    pub fn cancel_all(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    pub fn is_stale(&self, ticket: u64) -> bool {
        self.generation.load(Ordering::SeqCst) != ticket
    }

    pub async fn wait_cancelled(&self, ticket: u64) {
        loop {
            let notified = self.notify.notified();
            if self.is_stale(ticket) {
                return;
            }
            notified.await;
            if self.is_stale(ticket) {
                return;
            }
        }
    }
}

fn web_browse_context() -> Value {
    json!({
        "clientName": "WEB",
        "clientVersion": "2.20260101.00.00",
        "hl": "es",
        "gl": "ES"
    })
}

pub(crate) fn ytm_remix_context() -> Value {
    json!({
        "clientName": "WEB_REMIX",
        "clientVersion": "1.20260101.01.00",
        "hl": "es",
        "gl": "ES"
    })
}

pub fn parse_youtube_playlist_id(raw_url: &str) -> Option<String> {
    let url = Url::parse(raw_url.trim()).ok()?;
    if url.scheme() != "https" {
        return None;
    }
    let host = url.host_str()?.to_ascii_lowercase();
    let is_yt = matches!(
        host.as_str(),
        "youtube.com" | "www.youtube.com" | "m.youtube.com" | "music.youtube.com"
    );
    if !is_yt {
        return None;
    }

    let (_, list_id) = url.query_pairs().find(|(k, _)| k == "list")?;
    let lid = list_id.trim();
    if is_valid_id(lid, 64)
        && (lid.starts_with("PL")
            || lid.starts_with("OLAK")
            || lid.starts_with("UU")
            || lid.starts_with("FL"))
    {
        Some(lid.to_string())
    } else {
        None
    }
}

pub(crate) fn is_valid_id(s: &str, max_len: usize) -> bool {
    !s.is_empty()
        && s.len() <= max_len
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Fast public YouTube playlist listing (~200-350 ms) without launching yt-dlp.
/// Falls back to yt-dlp for Mixes/Radios or non-YouTube URLs.
pub async fn fast_browse_playlist(
    raw_url: &str,
    proxy: &ProxyState,
    perf: &PerfLogger,
) -> Option<PlaylistExtraction> {
    let list_id = parse_youtube_playlist_id(raw_url)?;
    let t0 = Instant::now();
    let endpoint = Url::parse(INNERTUBE_BROWSE_URL).ok()?;
    if proxy.verify_host_public(&endpoint).await.is_err() {
        return None;
    }

    let body = json!({
        "browseId": format!("VL{}", list_id),
        "context": {
            "client": web_browse_context()
        }
    });
    let body_bytes = serde_json::to_vec(&body).ok()?;

    let resp = tokio::time::timeout(
        PLAYLIST_HTTP_TIMEOUT,
        proxy
            .http_client()
            .post(INNERTUBE_BROWSE_URL)
            .header("User-Agent", INNERTUBE_UA)
            .header("Content-Type", "application/json")
            .header("Origin", "https://www.youtube.com")
            .body(body_bytes)
            .send(),
    )
    .await
    .ok()?
    .ok()?;

    let json = read_bounded_json_response(resp, PLAYLIST_HTTP_TIMEOUT, MAX_PLAYLIST_JSON_BYTES).await?;
    let playlist_title = json
        .pointer("/metadata/playlistMetadataRenderer/title")
        .or_else(|| json.pointer("/header/playlistHeaderRenderer/title/simpleText"))
        .and_then(|v| v.as_str())
        .and_then(sanitize_yt_display_text)
        .unwrap_or_else(|| "Playlist de YouTube".to_string());

    let mut tracks = Vec::new();
    let mut seen_ids = HashSet::new();
    collect_playlist_renderers(&json, &mut tracks, &mut seen_ids);

    perf.log(
        "yt.native.playlist",
        &format!(
            "list={} tracks={} ms={}",
            list_id,
            tracks.len(),
            t0.elapsed().as_millis()
        ),
    );

    if tracks.is_empty() {
        return None;
    }

    Some(PlaylistExtraction {
        playlist_title,
        tracks,
        pre_resolved_candidates: vec![],
    })
}

fn collect_playlist_renderers(val: &Value, out: &mut Vec<TrackItem>, seen: &mut HashSet<String>) {
    match val {
        Value::Object(map) => {
            if let Some(renderer) = map.get("playlistVideoRenderer").and_then(|v| v.as_object()) {
                if let Some(vid) = renderer.get("videoId").and_then(|v| v.as_str()) {
                    if is_valid_id(vid, 16) && seen.insert(vid.to_string()) {
                        let title = extract_yt_text(renderer.get("title"))
                            .unwrap_or_else(|| format!("Video {}", vid));
                        if title != "[Deleted video]" && title != "[Private video]" {
                            let artist = extract_yt_text(renderer.get("shortBylineText"))
                                .unwrap_or_else(|| "YouTube".to_string());
                            let duration = renderer
                                .get("lengthSeconds")
                                .and_then(|v| v.as_str())
                                .and_then(|s| s.parse::<f64>().ok());

                            out.push(TrackItem {
                                id: vid.to_string(),
                                title,
                                artist,
                                duration,
                                bitrate: None,
                                unavailable: false,
                                source: "remote".to_string(),
                                target: format!("https://www.youtube.com/watch?v={}", vid),
                            });
                        }
                    }
                }
            }
            for v in map.values() {
                collect_playlist_renderers(v, out, seen);
            }
        }
        Value::Array(arr) => {
            for item in arr {
                collect_playlist_renderers(item, out, seen);
            }
        }
        _ => {}
    }
}

pub(crate) fn extract_yt_text(v: Option<&Value>) -> Option<String> {
    let val = v?;
    if let Some(s) = val.get("simpleText").and_then(|x| x.as_str()) {
        if let Some(clean) = sanitize_yt_display_text(s) {
            return Some(clean);
        }
    }
    if let Some(runs) = val.get("runs").and_then(|x| x.as_array()) {
        let joined: String = runs
            .iter()
            .filter_map(|r| r.get("text").and_then(|t| t.as_str()))
            .collect();
        if let Some(clean) = sanitize_yt_display_text(&joined) {
            return Some(clean);
        }
    }
    None
}

pub fn sanitize_search_query(raw: &str) -> Result<String, String> {
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let truncated: String = collapsed.chars().take(120).collect();
    let trimmed = truncated.trim();
    if trimmed.chars().count() < 2 {
        return Err("Escribe al menos 2 caracteres para buscar.".to_string());
    }
    Ok(trimmed.to_string())
}

pub fn normalize_cache_key(query: &str) -> String {
    query
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

pub fn has_explicit_search_modifier(query: &str) -> bool {
    const MODIFIERS: &[&str] = &[
        "lyrics",
        "lyric",
        "letra",
        "letras",
        "podcast",
        "live",
        "directo",
        "concierto",
        "concert",
        "remix",
        "cover",
        "acoustic",
        "acustico",
        "acústico",
        "instrumental",
        "karaoke",
        "audio",
        "sped",
        "slowed",
        "nightcore",
        "entrevista",
        "interview",
        "audiobook",
        "audiolibro",
    ];
    query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .any(|w| {
            let lower = w.to_lowercase();
            MODIFIERS.contains(&lower.as_str())
        })
}

pub(crate) fn parse_duration_text(raw: &str) -> Option<f64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parts: Vec<&str> = trimmed.split(':').collect();
    if parts.len() < 2 || parts.len() > 3 {
        return None;
    }
    let mut total: u64 = 0;
    for part in parts {
        let n = part.trim().parse::<u64>().ok()?;
        total = total.checked_mul(60)?.checked_add(n)?;
    }
    if total == 0 {
        return None;
    }
    Some(total as f64)
}

/// Parses localized YouTube view count strings ("45 M de visualizaciones", "1.2M views",
/// "340 K vistas", "12,345 views", "850 views") into an approximate integer count.
pub fn parse_view_count_text(raw: &str) -> Option<u64> {
    let lower = raw.trim().to_lowercase();
    if lower.is_empty() {
        return None;
    }
    let mut num_buf = String::new();
    let mut after_num = "";
    let mut started = false;
    for (idx, ch) in lower.char_indices() {
        if ch.is_ascii_digit() {
            started = true;
            num_buf.push(ch);
        } else if started && matches!(ch, '.' | ',' | '\u{00a0}') {
            num_buf.push(ch);
        } else if started {
            after_num = &lower[idx..];
            break;
        }
    }
    if num_buf.is_empty() {
        return None;
    }

    let mut suffix_words = after_num
        .trim_start()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty());
    let suffix_word = suffix_words.next().unwrap_or("");
    let second_word = suffix_words.next().unwrap_or("");

    let multiplier: f64 = match (suffix_word, second_word) {
        ("mil", "m" | "mill" | "millon" | "millón" | "millones") => 1_000_000_000.0,
        ("b" | "bn" | "mm" | "mrd" | "bi" | "billon" | "billón" | "billones", _) => {
            1_000_000_000.0
        }
        ("m" | "mln" | "mio" | "mi" | "mill" | "millon" | "millón" | "millones", _) => {
            1_000_000.0
        }
        ("k" | "mil" | "tsd", _) => 1_000.0,
        _ => 1.0,
    };

    let cleaned = num_buf.replace('\u{00a0}', "");
    let value: f64 = if multiplier > 1.0 {
        cleaned.replace(',', ".").parse::<f64>().ok()?
    } else {
        let digits_only: String = cleaned.chars().filter(|c| c.is_ascii_digit()).collect();
        digits_only.parse::<f64>().ok()?
    };

    let result = (value * multiplier).round();
    if result.is_finite() && result >= 0.0 {
        Some(result as u64)
    } else {
        None
    }
}

fn is_noise_bracket_tag(inner: &str) -> bool {
    let norm: String = inner
        .to_lowercase()
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c.is_whitespace() {
                c
            } else {
                ' '
            }
        })
        .collect();
    let words: Vec<&str> = norm.split_whitespace().collect();
    if words.is_empty() {
        return true;
    }
    // Never strip meaningful musical descriptors
    const KEEP_WORDS: &[&str] = &[
        "feat",
        "ft",
        "featuring",
        "remix",
        "live",
        "directo",
        "acoustic",
        "acustico",
        "acústico",
        "cover",
        "instrumental",
        "remaster",
        "remastered",
        "version",
        "versión",
        "edit",
        "extended",
        "unplugged",
        "session",
        "sessions",
        "mtv",
        "tiny",
        "desk",
        "slowed",
        "sped",
        "reverb",
        "mix",
        "demo",
        "orchestral",
        "piano",
        "guitar",
        "karaoke",
    ];
    if words.iter().any(|w| KEEP_WORDS.contains(w)) {
        return false;
    }

    const NOISE_WORDS: &[&str] = &[
        "lyrics",
        "lyric",
        "color",
        "coded",
        "han",
        "rom",
        "eng",
        "kan",
        "letra",
        "letras",
        "official",
        "oficial",
        "audio",
        "video",
        "hd",
        "hq",
        "4k",
        "sub",
        "subs",
        "espanol",
        "español",
        "spanish",
        "english",
        "ingles",
        "inglés",
        "traducida",
        "traduccion",
        "traducción",
        "al",
        "en",
        "con",
        "y",
        "with",
        "on",
        "screen",
        "visualizer",
        "visualiser",
        "music",
        "mv",
        "cc",
        "full",
        "song",
        "cancion",
        "canción",
    ];
    let has_core_noise = words.iter().any(|w| {
        matches!(
            *w,
            "lyrics" | "lyric" | "letra" | "letras" | "audio" | "visualizer" | "visualiser"
        )
    });
    has_core_noise && words.iter().all(|w| NOISE_WORDS.contains(w))
}

/// Removes noisy "(Lyrics)", "[Official Lyric Video]", "(Letra)", "| Lyrics", etc.
/// from music titles while keeping "(Live)", "(Acoustic)", "(feat. ...)", etc.
pub fn clean_music_title(raw: &str) -> String {
    let original = raw.trim();
    if original.is_empty() {
        return String::new();
    }

    let chars: Vec<char> = original.chars().collect();
    let mut out = String::with_capacity(original.len());
    let mut i = 0usize;

    while i < chars.len() {
        let ch = chars[i];
        let close = match ch {
            '(' => Some(')'),
            '[' => Some(']'),
            '【' => Some('】'),
            '「' => Some('」'),
            _ => None,
        };
        if let Some(close_ch) = close {
            if let Some(rel_end) = chars[i + 1..].iter().position(|&c| c == close_ch) {
                let end = i + 1 + rel_end;
                let inner: String = chars[i + 1..end].iter().collect();
                if is_noise_bracket_tag(&inner) {
                    i = end + 1;
                    continue;
                }
            }
        }
        out.push(ch);
        i += 1;
    }

    // Strip trailing separator + lyric/audio noise (e.g. " | Lyrics", " - Official Lyric Video", " // Letra")
    let mut current = out.split_whitespace().collect::<Vec<_>>().join(" ");
    for _ in 0..3 {
        let mut stripped = false;
        for sep in [" | ", " // ", " / ", " - ", " — ", " – ", " • ", " · "] {
            if let Some(pos) = current.rfind(sep) {
                let tail = current[pos + sep.len()..].trim();
                if is_noise_bracket_tag(tail) {
                    current = current[..pos].trim().to_string();
                    stripped = true;
                    break;
                }
            }
        }
        if !stripped {
            break;
        }
    }

    // Strip bare trailing "lyrics" / "letra" when directly appended at the end
    for suffix in [
        " official lyric video",
        " lyric video",
        " official audio",
        " audio oficial",
        " lyrics",
        " letra",
    ] {
        let lower = current.to_lowercase();
        if lower.ends_with(suffix) && current.len() > suffix.len() + 2 {
            let cut = current.len() - suffix.len();
            if current.is_char_boundary(cut) {
                current = current[..cut].trim().to_string();
            }
        }
    }

    let final_clean = current
        .trim_end_matches(|c: char| matches!(c, '-' | '—' | '–' | '|' | '/' | ':' | '•' | '·'))
        .trim()
        .to_string();

    if final_clean.is_empty() {
        original.to_string()
    } else {
        final_clean
    }
}

pub fn is_topic_channel_name(channel: &str) -> bool {
    let lower = channel.trim().to_lowercase();
    lower.ends_with(" - topic") || lower.ends_with(" - tema")
}

pub fn strip_topic_suffix(channel: &str) -> &str {
    let trimmed = channel.trim();
    for suffix in [" - Topic", " - topic", " - Tema", " - tema"] {
        if let Some(prefix) = trimmed.strip_suffix(suffix) {
            return prefix.trim();
        }
    }
    trimmed
}

pub fn is_official_audio_title(title: &str) -> bool {
    let lower = title.to_lowercase();
    let has_video_clip = lower.contains("official video")
        || lower.contains("music video")
        || lower.contains("video oficial")
        || lower.contains("videoclip")
        || lower.contains("official mv")
        || lower.contains("live at")
        || lower.contains("en vivo");
    if has_video_clip {
        return false;
    }
    lower.contains("official audio")
        || lower.contains("audio oficial")
        || lower.contains("(audio)")
        || lower.contains("[audio]")
        || lower.contains("official visualizer")
}

fn collect_search_renderers(
    val: &Value,
    out: &mut Vec<RawSearchHit>,
    seen: &mut HashSet<String>,
    cap: usize,
) {
    if out.len() >= cap {
        return;
    }
    match val {
        Value::Object(map) => {
            if let Some(renderer) = map.get("videoRenderer").and_then(|v| v.as_object()) {
                if let Some(vid) = renderer.get("videoId").and_then(|v| v.as_str()) {
                    if is_valid_id(vid, 16) && seen.insert(vid.to_string()) {
                        let title = extract_yt_text(renderer.get("title")).unwrap_or_default();
                        if !title.is_empty()
                            && title != "[Deleted video]"
                            && title != "[Private video]"
                        {
                            let channel = extract_yt_text(renderer.get("ownerText"))
                                .or_else(|| extract_yt_text(renderer.get("longBylineText")))
                                .or_else(|| extract_yt_text(renderer.get("shortBylineText")))
                                .unwrap_or_else(|| "YouTube".to_string());

                            let duration = extract_yt_text(renderer.get("lengthText"))
                                .and_then(|txt| parse_duration_text(&txt));

                            let view_count = extract_yt_text(renderer.get("viewCountText"))
                                .or_else(|| extract_yt_text(renderer.get("shortViewCountText")))
                                .and_then(|txt| parse_view_count_text(&txt));

                            let has_live_badge = renderer
                                .get("badges")
                                .and_then(|v| v.as_array())
                                .map(|arr| {
                                    arr.iter().any(|b| {
                                        let style = b
                                            .pointer("/metadataBadgeRenderer/style")
                                            .and_then(|s| s.as_str())
                                            .unwrap_or("");
                                        let label = b
                                            .pointer("/metadataBadgeRenderer/label")
                                            .and_then(|s| s.as_str())
                                            .unwrap_or("")
                                            .to_uppercase();
                                        style.contains("LIVE")
                                            || label == "LIVE"
                                            || label == "EN DIRECTO"
                                            || label == "EN VIVO"
                                    })
                                })
                                .unwrap_or(false);
                            let is_live = duration.is_none() && has_live_badge;

                            let is_verified_artist = renderer
                                .get("ownerBadges")
                                .and_then(|v| v.as_array())
                                .map(|arr| {
                                    arr.iter().any(|b| {
                                        let style = b
                                            .pointer("/metadataBadgeRenderer/style")
                                            .and_then(|s| s.as_str())
                                            .unwrap_or("");
                                        let icon = b
                                            .pointer("/metadataBadgeRenderer/icon/iconType")
                                            .and_then(|s| s.as_str())
                                            .unwrap_or("");
                                        style == "BADGE_STYLE_TYPE_VERIFIED_ARTIST"
                                            || icon == "OFFICIAL_ARTIST_BADGE"
                                    })
                                })
                                .unwrap_or(false);

                            let is_topic_channel = is_topic_channel_name(&channel);

                            out.push(RawSearchHit {
                                id: vid.to_string(),
                                title,
                                channel,
                                duration,
                                view_count,
                                is_live,
                                is_topic_channel,
                                is_verified_artist,
                            });
                            if out.len() >= cap {
                                return;
                            }
                        }
                    }
                }
            }
            for v in map.values() {
                collect_search_renderers(v, out, seen, cap);
                if out.len() >= cap {
                    return;
                }
            }
        }
        Value::Array(arr) => {
            for item in arr {
                collect_search_renderers(item, out, seen, cap);
                if out.len() >= cap {
                    return;
                }
            }
        }
        _ => {}
    }
}

async fn innertube_search_once(
    query: &str,
    cap: usize,
    proxy: &ProxyState,
) -> Option<Vec<RawSearchHit>> {
    // "EgIQAQ==" is YouTube's video-only search filter token (skips channels/shelves/playlists)
    let body = json!({
        "query": query,
        "params": "EgIQAQ==",
        "context": {
            "client": web_browse_context()
        }
    });
    let body_bytes = serde_json::to_vec(&body).ok()?;

    let resp = tokio::time::timeout(
        SEARCH_HTTP_TIMEOUT,
        proxy
            .http_client()
            .post(INNERTUBE_SEARCH_URL)
            .header("User-Agent", INNERTUBE_UA)
            .header("Content-Type", "application/json")
            .header("Origin", "https://www.youtube.com")
            .body(body_bytes)
            .send(),
    )
    .await
    .ok()?
    .ok()?;

    let json =
        read_bounded_json_response(resp, SEARCH_HTTP_TIMEOUT, MAX_INNERTUBE_JSON_BYTES).await?;

    let mut hits = Vec::with_capacity(cap);
    let mut seen = HashSet::new();
    collect_search_renderers(&json, &mut hits, &mut seen, cap);
    Some(hits)
}

/// Fast native YouTube search (~300-450 ms) running curated music queries in parallel via InnerTube,
/// delegating ranking and composition to `SearchRanker`.
pub async fn fast_search_youtube(
    clean_query: &str,
    proxy: &ProxyState,
    perf: &PerfLogger,
) -> Option<Vec<SearchResultItem>> {
    let t0 = Instant::now();
    let endpoint = Url::parse(INNERTUBE_SEARCH_URL).ok()?;
    if proxy.verify_host_public(&endpoint).await.is_err() {
        return None;
    }

    let explicit_mod = has_explicit_search_modifier(clean_query);

    let items = if explicit_mod {
        let raw_hits = innertube_search_once(clean_query, 10, proxy).await?;
        SearchRanker::compose_direct(&raw_hits, 6)
    } else {
        let q_audio = format!("{} official audio", clean_query);
        let q_lyrics = format!("{} lyrics", clean_query);
        let q_letra = format!("{} letra", clean_query);

        let (audio_res, lyrics_res, letra_res, raw_res) = tokio::join!(
            innertube_search_once(&q_audio, 6, proxy),
            innertube_search_once(&q_lyrics, 6, proxy),
            innertube_search_once(&q_letra, 6, proxy),
            innertube_search_once(clean_query, 6, proxy),
        );

        let audio_hits = audio_res.unwrap_or_default();
        let lyrics_hits = lyrics_res.unwrap_or_default();
        let letra_hits = letra_res.unwrap_or_default();
        let raw_hits = raw_res.unwrap_or_default();

        if audio_hits.is_empty()
            && lyrics_hits.is_empty()
            && letra_hits.is_empty()
            && raw_hits.is_empty()
        {
            return None;
        }

        SearchRanker::compose_curated(&audio_hits, &lyrics_hits, &letra_hits, &raw_hits)
    };

    perf.log(
        "yt.native.search",
        &format!(
            "mode={} results={} official={} ms={}",
            if explicit_mod { "direct" } else { "curated" },
            items.len(),
            items.iter().any(|i| i.is_official_audio),
            t0.elapsed().as_millis()
        ),
    );

    if items.is_empty() {
        None
    } else {
        Some(items)
    }
}

fn collect_next_renderers(
    val: &Value,
    mix_hits: &mut Vec<RelatedRawHit>,
    sidebar_hits: &mut Vec<RelatedRawHit>,
) {
    match val {
        Value::Object(map) => {
            if let Some(renderer) = map
                .get("playlistPanelVideoRenderer")
                .and_then(|v| v.as_object())
            {
                if let Some(vid) = renderer.get("videoId").and_then(|v| v.as_str()) {
                    if is_valid_id(vid, 16) {
                        let title = extract_yt_text(renderer.get("title")).unwrap_or_default();
                        if !title.is_empty()
                            && title != "[Deleted video]"
                            && title != "[Private video]"
                        {
                            let channel = extract_yt_text(renderer.get("shortBylineText"))
                                .or_else(|| extract_yt_text(renderer.get("longBylineText")))
                                .unwrap_or_else(|| "YouTube".to_string());
                            let duration = extract_yt_text(renderer.get("lengthText"))
                                .and_then(|t| parse_duration_text(&t));
                            let is_live = duration.is_none()
                                && renderer
                                    .get("badges")
                                    .and_then(|v| v.as_array())
                                    .map(|arr| {
                                        arr.iter().any(|b| {
                                            b.pointer("/metadataBadgeRenderer/style")
                                                .and_then(|s| s.as_str())
                                                .unwrap_or("")
                                                .contains("LIVE")
                                        })
                                    })
                                    .unwrap_or(false);
                            let is_topic_channel = is_topic_channel_name(&channel);
                            let rank = mix_hits.len();
                            mix_hits.push(RelatedRawHit {
                                id: vid.to_string(),
                                title,
                                channel,
                                duration,
                                is_live,
                                is_topic_channel,
                                is_verified_artist: false,
                                has_structured_artist: is_topic_channel,
                                view_count: None,
                                from_mix: true,
                                from_sidebar: false,
                                from_anchor_mix: false,
                                from_peer_mix: false,
                                mix_source_count: 1,
                                from_tag_search: false,
                                mix_rank: rank,
                                detected_tags: Vec::new(),
                                category: None,
                            });
                        }
                    }
                }
            }

            if let Some(renderer) = map.get("compactVideoRenderer").and_then(|v| v.as_object()) {
                if let Some(vid) = renderer.get("videoId").and_then(|v| v.as_str()) {
                    if is_valid_id(vid, 16) {
                        let title = extract_yt_text(renderer.get("title")).unwrap_or_default();
                        if !title.is_empty()
                            && title != "[Deleted video]"
                            && title != "[Private video]"
                        {
                            let channel = extract_yt_text(renderer.get("longBylineText"))
                                .or_else(|| extract_yt_text(renderer.get("shortBylineText")))
                                .unwrap_or_else(|| "YouTube".to_string());
                            let duration = extract_yt_text(renderer.get("lengthText"))
                                .and_then(|t| parse_duration_text(&t));
                            let view_count = extract_yt_text(renderer.get("viewCountText"))
                                .or_else(|| extract_yt_text(renderer.get("shortViewCountText")))
                                .and_then(|t| parse_view_count_text(&t));
                            let is_verified_artist = renderer
                                .get("ownerBadges")
                                .and_then(|v| v.as_array())
                                .map(|arr| {
                                    arr.iter().any(|b| {
                                        let style = b
                                            .pointer("/metadataBadgeRenderer/style")
                                            .and_then(|s| s.as_str())
                                            .unwrap_or("");
                                        let icon = b
                                            .pointer("/metadataBadgeRenderer/icon/iconType")
                                            .and_then(|s| s.as_str())
                                            .unwrap_or("");
                                        style == "BADGE_STYLE_TYPE_VERIFIED_ARTIST"
                                            || icon == "OFFICIAL_ARTIST_BADGE"
                                    })
                                })
                                .unwrap_or(false);
                            let is_live = duration.is_none()
                                && renderer
                                    .get("badges")
                                    .and_then(|v| v.as_array())
                                    .map(|arr| {
                                        arr.iter().any(|b| {
                                            b.pointer("/metadataBadgeRenderer/style")
                                                .and_then(|s| s.as_str())
                                                .unwrap_or("")
                                                .contains("LIVE")
                                        })
                                    })
                                    .unwrap_or(false);
                            let is_topic_channel = is_topic_channel_name(&channel);
                            sidebar_hits.push(RelatedRawHit {
                                id: vid.to_string(),
                                title,
                                channel,
                                duration,
                                is_live,
                                is_topic_channel,
                                is_verified_artist,
                                has_structured_artist: is_topic_channel || is_verified_artist,
                                view_count,
                                from_mix: false,
                                from_sidebar: true,
                                from_anchor_mix: false,
                                from_peer_mix: false,
                                mix_source_count: 0,
                                from_tag_search: false,
                                mix_rank: 999,
                                detected_tags: Vec::new(),
                                category: None,
                            });
                        }
                    }
                }
            }

            for v in map.values() {
                collect_next_renderers(v, mix_hits, sidebar_hits);
            }
        }
        Value::Array(arr) => {
            for item in arr {
                collect_next_renderers(item, mix_hits, sidebar_hits);
            }
        }
        _ => {}
    }
}

fn ytm_music_video_type(renderer: &serde_json::Map<String, Value>) -> Option<&str> {
    renderer
        .get("navigationEndpoint")
        .and_then(|v| {
            v.pointer(
                "/watchEndpoint/watchEndpointMusicSupportedConfigs/watchEndpointMusicConfig/musicVideoType",
            )
        })
        .and_then(|v| v.as_str())
}

fn parse_ytm_panel_renderer(
    renderer: &serde_json::Map<String, Value>,
    rank: usize,
) -> Option<RelatedRawHit> {
    let vid = renderer.get("videoId").and_then(|v| v.as_str())?;
    if !is_valid_id(vid, 16) {
        return None;
    }
    let title = extract_yt_text(renderer.get("title")).unwrap_or_default();
    if title.is_empty() || title == "[Deleted video]" || title == "[Private video]" {
        return None;
    }

    // Structured artist extraction from YouTube Music `shortBylineText` / `longBylineText.runs`:
    // never guesses from free-form video titles!
    let mut artist = String::new();
    let mut detected_tags: Vec<String> = Vec::new();
    if let Some(runs) = renderer
        .get("longBylineText")
        .and_then(|v| v.get("runs"))
        .and_then(|v| v.as_array())
    {
        let mut artist_runs: Vec<&str> = Vec::new();
        for run in runs {
            let txt = run.get("text").and_then(|v| v.as_str()).unwrap_or("").trim();
            if txt.is_empty() {
                continue;
            }
            let page_type = run
                .pointer(
                    "/navigationEndpoint/browseEndpoint/browseEndpointContextSupportedConfigs/browseEndpointContextMusicConfig/pageType",
                )
                .and_then(|v| v.as_str());
            if page_type == Some("MUSIC_PAGE_TYPE_ARTIST") {
                artist_runs.push(txt);
            } else if txt.len() == 4 && txt.chars().all(|c| c.is_ascii_digit()) {
                if let Some(dec) = DiscoverRanker::canonicalize_musical_tag(txt) {
                    if !detected_tags.iter().any(|t| t == dec) {
                        detected_tags.push(dec.to_string());
                    }
                }
            }
        }
        if !artist_runs.is_empty() {
            artist = artist_runs.join(", ");
        }
    }
    if artist.is_empty() {
        let short = extract_yt_text(renderer.get("shortBylineText")).unwrap_or_default();
        let fallback = if !short.is_empty() {
            short
        } else {
            extract_yt_text(renderer.get("longBylineText")).unwrap_or_default()
        };
        artist = fallback
            .split(" • ")
            .next()
            .unwrap_or(&fallback)
            .split(" · ")
            .next()
            .unwrap_or(&fallback)
            .trim()
            .to_string();
    }
    if artist.is_empty() {
        artist = "YouTube".to_string();
    }

    let duration =
        extract_yt_text(renderer.get("lengthText")).and_then(|t| parse_duration_text(&t));
    let mv_type = ytm_music_video_type(renderer);
    let is_audio_track = mv_type == Some("MUSIC_VIDEO_TYPE_ATV");
    let has_artist = !artist.eq_ignore_ascii_case("youtube");

    Some(RelatedRawHit {
        id: vid.to_string(),
        title,
        channel: artist,
        duration,
        is_live: false,
        is_topic_channel: is_audio_track,
        is_verified_artist: has_artist,
        has_structured_artist: has_artist,
        view_count: None,
        from_mix: true,
        from_sidebar: false,
        from_anchor_mix: false,
        from_peer_mix: false,
        mix_source_count: 1,
        from_tag_search: false,
        mix_rank: rank,
        detected_tags,
        category: Some("Music".to_string()),
    })
}

fn collect_ytm_next_renderers(val: &Value, mix_hits: &mut Vec<RelatedRawHit>) {
    match val {
        Value::Object(map) => {
            // Wrapper holds both Audio Track (ATV) and Official Music Video (OMV) for the same song:
            // pick ATV (clean studio master) if present, else primaryRenderer, without duplicating.
            if let Some(wrapper) = map
                .get("playlistPanelVideoWrapperRenderer")
                .and_then(|v| v.as_object())
            {
                let primary = wrapper
                    .get("primaryRenderer")
                    .and_then(|v| v.get("playlistPanelVideoRenderer"))
                    .and_then(|v| v.as_object());
                let counterpart_atv = wrapper
                    .get("counterpart")
                    .and_then(|v| v.as_array())
                    .and_then(|arr| {
                        arr.iter().find_map(|item| {
                            let r = item
                                .pointer("/counterpartRenderer/playlistPanelVideoRenderer")
                                .and_then(|v| v.as_object())?;
                            (ytm_music_video_type(r) == Some("MUSIC_VIDEO_TYPE_ATV")).then_some(r)
                        })
                    });
                let chosen = if primary.and_then(ytm_music_video_type) == Some("MUSIC_VIDEO_TYPE_ATV")
                {
                    primary
                } else {
                    counterpart_atv.or(primary)
                };
                if let Some(renderer) = chosen {
                    if let Some(hit) = parse_ytm_panel_renderer(renderer, mix_hits.len()) {
                        mix_hits.push(hit);
                    }
                }
                return;
            }

            if let Some(renderer) = map
                .get("playlistPanelVideoRenderer")
                .and_then(|v| v.as_object())
            {
                if let Some(hit) = parse_ytm_panel_renderer(renderer, mix_hits.len()) {
                    mix_hits.push(hit);
                }
                return;
            }

            for v in map.values() {
                collect_ytm_next_renderers(v, mix_hits);
            }
        }
        Value::Array(arr) => {
            for item in arr {
                collect_ytm_next_renderers(item, mix_hits);
            }
        }
        _ => {}
    }
}

async fn fetch_ytm_next_once(
    video_id: &str,
    mark_as_anchor: bool,
    mark_as_peer: bool,
    proxy: &ProxyState,
) -> Option<Vec<RelatedRawHit>> {
    let endpoint = Url::parse(YTM_INNERTUBE_NEXT_URL).ok()?;
    if proxy.verify_host_public(&endpoint).await.is_err() {
        return None;
    }

    let body = json!({
        "videoId": video_id,
        "playlistId": format!("RDAMVM{}", video_id),
        "isAudioOnly": true,
        "context": {
            "client": ytm_remix_context()
        }
    });
    let body_bytes = serde_json::to_vec(&body).ok()?;

    let resp = tokio::time::timeout(
        YTM_HTTP_TIMEOUT,
        proxy
            .http_client()
            .post(YTM_INNERTUBE_NEXT_URL)
            .header("User-Agent", INNERTUBE_UA)
            .header("Content-Type", "application/json")
            .header("Origin", "https://music.youtube.com")
            .header("Referer", "https://music.youtube.com/")
            .body(body_bytes)
            .send(),
    )
    .await
    .ok()?
    .ok()?;

    let json =
        read_bounded_json_response(resp, YTM_HTTP_TIMEOUT, MAX_INNERTUBE_JSON_BYTES).await?;

    let mut mix_hits = Vec::new();
    collect_ytm_next_renderers(&json, &mut mix_hits);
    let non_seed = mix_hits.iter().filter(|h| h.id != video_id).count();
    if non_seed < 4 {
        return None;
    }
    if mark_as_anchor {
        for h in &mut mix_hits {
            h.from_anchor_mix = true;
        }
    }
    if mark_as_peer {
        for h in &mut mix_hits {
            h.from_peer_mix = true;
        }
    }
    Some(mix_hits)
}

async fn fetch_web_next_once(
    video_id: &str,
    mark_as_anchor: bool,
    mark_as_peer: bool,
    proxy: &ProxyState,
) -> Option<(Vec<RelatedRawHit>, Vec<RelatedRawHit>)> {
    let body = json!({
        "videoId": video_id,
        "playlistId": format!("RD{}", video_id),
        "context": {
            "client": web_browse_context()
        }
    });
    let body_bytes = serde_json::to_vec(&body).ok()?;

    let resp = tokio::time::timeout(
        DISCOVER_HTTP_TIMEOUT,
        proxy
            .http_client()
            .post(INNERTUBE_NEXT_URL)
            .header("User-Agent", INNERTUBE_UA)
            .header("Content-Type", "application/json")
            .header("Origin", "https://www.youtube.com")
            .body(body_bytes)
            .send(),
    )
    .await
    .ok()?
    .ok()?;

    let json =
        read_bounded_json_response(resp, DISCOVER_HTTP_TIMEOUT, MAX_INNERTUBE_JSON_BYTES).await?;

    let mut mix_hits = Vec::new();
    let mut sidebar_hits = Vec::new();
    collect_next_renderers(&json, &mut mix_hits, &mut sidebar_hits);
    if mark_as_anchor {
        for h in &mut mix_hits {
            h.from_anchor_mix = true;
        }
    }
    if mark_as_peer {
        for h in &mut mix_hits {
            h.from_peer_mix = true;
        }
    }
    Some((mix_hits, sidebar_hits))
}

/// Fetches Radio Mix recommendations: tries YouTube Music (`WEB_REMIX` `RDAMVM<id>`, pure music
/// graph + structured artist/title/year fields) first and automatically falls back to regular
/// YouTube (`WEB` `RD<id>`) for uncataloged uploads.
async fn fetch_next_once(
    video_id: &str,
    mark_as_anchor: bool,
    mark_as_peer: bool,
    proxy: &ProxyState,
) -> Option<(Vec<RelatedRawHit>, Vec<RelatedRawHit>, bool)> {
    if let Some(ytm_hits) = fetch_ytm_next_once(video_id, mark_as_anchor, mark_as_peer, proxy).await
    {
        return Some((ytm_hits, Vec::new(), true));
    }
    fetch_web_next_once(video_id, mark_as_anchor, mark_as_peer, proxy)
        .await
        .map(|(m, s)| (m, s, false))
}

/// Resolves the canonical artist name for a Discover candidate without fragile title guessing:
/// 1) Structured artist field directly (YouTube Music `WEB_REMIX`, `- Topic`, verified artist)
/// 2) Structured channel name (regular YouTube fallback, e.g. `Linkin Park`, `Sean Paul`)
/// 3) Only if channel is a known fan/lyrics/label uploader (`7clouds`, etc.), fall back to title.
fn candidate_artist_for_verification(hit: &RelatedRawHit) -> Option<String> {
    if hit.has_structured_artist {
        return crate::musicbrainz::primary_artist_from_structured(&hit.channel);
    }
    if let Some(ch_art) = crate::musicbrainz::clean_channel_artist(&hit.channel) {
        return Some(ch_art);
    }
    crate::musicbrainz::extract_quick_artist_candidate(&hit.title, &hit.channel)
}

#[derive(Debug, Clone)]
struct PlayerEnrichment {
    sample: TagSample,
    duration: Option<f64>,
    view_count: Option<u64>,
    category: Option<String>,
    is_live: bool,
}

fn player_enrichment_cache() -> &'static Mutex<HashMap<String, (Instant, PlayerEnrichment)>> {
    static CACHE: OnceLock<Mutex<HashMap<String, (Instant, PlayerEnrichment)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn player_cache_get(video_id: &str) -> Option<PlayerEnrichment> {
    let mut guard = player_enrichment_cache().lock().ok()?;
    let now = Instant::now();
    if let Some((ts, val)) = guard.get(video_id) {
        if now.duration_since(*ts) <= Duration::from_secs(30 * 60) {
            return Some(val.clone());
        }
        guard.remove(video_id);
    }
    None
}

fn player_cache_put(video_id: String, val: PlayerEnrichment) {
    if let Ok(mut guard) = player_enrichment_cache().lock() {
        if guard.len() >= 256 && !guard.contains_key(&video_id) {
            if let Some(oldest) = guard
                .iter()
                .min_by_key(|(_, (ts, _))| *ts)
                .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest);
            }
        }
        guard.insert(video_id, (Instant::now(), val));
    }
}

async fn fetch_player_enrichment(video_id: &str, proxy: &ProxyState) -> Option<PlayerEnrichment> {
    if let Some(cached) = player_cache_get(video_id) {
        return Some(cached);
    }
    let body = json!({
        "videoId": video_id,
        "context": {
            "client": web_browse_context()
        }
    });
    let body_bytes = serde_json::to_vec(&body).ok()?;

    let resp = tokio::time::timeout(
        TAG_HTTP_TIMEOUT,
        proxy
            .http_client()
            .post(INNERTUBE_PLAYER_URL)
            .header("User-Agent", INNERTUBE_UA)
            .header("Content-Type", "application/json")
            .header("Origin", "https://www.youtube.com")
            .body(body_bytes)
            .send(),
    )
    .await
    .ok()?
    .ok()?;

    let json =
        read_bounded_json_response(resp, TAG_HTTP_TIMEOUT, MAX_INNERTUBE_JSON_BYTES).await?;
    let details = json.get("videoDetails")?.as_object()?;
    let channel = details
        .get("author")
        .and_then(|v| v.as_str())
        .and_then(sanitize_yt_display_text)
        .unwrap_or_default();
    let duration = details
        .get("lengthSeconds")
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|d| *d > 0.0);
    let view_count = details
        .get("viewCount")
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse::<u64>().ok());
    let is_live = details
        .get("isLive")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let category = json
        .pointer("/microformat/playerMicroformatRenderer/category")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let mut keywords: Vec<String> = details
        .get("keywords")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item.as_str().map(|s| s.to_string()))
                .take(40)
                .collect()
        })
        .unwrap_or_default();

    // Also harvest `#hashtags` from `shortDescription` (many modern uploads use hashtags instead of keywords)
    if let Some(desc) = details.get("shortDescription").and_then(|v| v.as_str()) {
        for word in desc.split_whitespace() {
            if let Some(tag) = word.strip_prefix('#') {
                let clean = tag.trim_matches(|c: char| !c.is_alphanumeric() && c != '-' && c != '_');
                if clean.chars().count() >= 2 && clean.chars().count() <= 24 {
                    keywords.push(clean.to_string());
                }
            }
        }
    }

    let enr = PlayerEnrichment {
        sample: TagSample { channel, keywords },
        duration,
        view_count,
        category,
        is_live,
    };
    player_cache_put(video_id.to_string(), enr.clone());
    Some(enr)
}

/// Fetches canonical musical tags from a single YouTube video's `/player` keywords & hashtags
/// (uses the shared 30-min enrichment cache so tracks already enriched cost 0ms / 0 HTTP calls).
pub async fn fetch_video_canonical_tags(video_id: &str, proxy: &ProxyState) -> Vec<String> {
    let vid = video_id.trim();
    if !is_valid_id(vid, 16) {
        return Vec::new();
    }
    let Ok(player_url) = Url::parse(INNERTUBE_PLAYER_URL) else {
        return Vec::new();
    };
    if proxy.verify_host_public(&player_url).await.is_err() {
        return Vec::new();
    }
    match fetch_player_enrichment(vid, proxy).await {
        Some(enr) => DiscoverRanker::extract_canonical_tags_from_keywords(&enr.sample.keywords),
        None => Vec::new(),
    }
}

async fn fetch_player_tag_sample(video_id: &str, proxy: &ProxyState) -> Option<TagSample> {
    fetch_player_enrichment(video_id, proxy)
        .await
        .map(|e| e.sample)
}

/// Extracts statistical consensus ("mode") genre/era/region tags for a selected seed track
/// by inspecting the seed + up to 4 same-song sibling uploads via InnerTube (never `/next`,
/// so recommendations cannot feed back into station tags).
pub async fn extract_seed_consensus_tags(
    seed_video_id: &str,
    seed_title: &str,
    seed_artist: &str,
    proxy: &ProxyState,
    perf: &PerfLogger,
) -> Vec<String> {
    let seed_id = seed_video_id.trim();
    if !is_valid_id(seed_id, 16) {
        return Vec::new();
    }

    let t0 = Instant::now();
    let Ok(player_url) = Url::parse(INNERTUBE_PLAYER_URL) else {
        return Vec::new();
    };
    let Ok(search_url) = Url::parse(INNERTUBE_SEARCH_URL) else {
        return Vec::new();
    };
    if proxy.verify_host_public(&player_url).await.is_err()
        || proxy.verify_host_public(&search_url).await.is_err()
    {
        return Vec::new();
    }

    let query = build_clean_track_query(seed_title, seed_artist);
    let mut candidate_ids: Vec<String> = vec![seed_id.to_string()];
    let mut seen: HashSet<String> = HashSet::new();
    seen.insert(seed_id.to_string());

    if query.chars().count() >= 3 {
        if let Some(mut hits) = innertube_search_once(&query, 6, proxy).await {
            // Prefer non-Topic uploads first because user uploads carry much richer genre/era tags
            hits.sort_by_key(|h| h.is_topic_channel);
            for h in hits {
                if candidate_ids.len() >= 5 {
                    break;
                }
                if !h.is_live && seen.insert(h.id.clone()) {
                    candidate_ids.push(h.id);
                }
            }
        }
    }

    let mut join_set = tokio::task::JoinSet::new();
    for vid in candidate_ids {
        let p = proxy.clone();
        join_set.spawn(async move { fetch_player_tag_sample(&vid, &p).await });
    }

    let mut samples: Vec<TagSample> = Vec::new();
    while let Some(res) = join_set.join_next().await {
        if let Ok(Some(sample)) = res {
            samples.push(sample);
        }
    }

    let tags = DiscoverRanker::extract_consensus_tags(seed_title, seed_artist, &samples, 5);
    perf.log(
        "yt.native.discover_tags",
        &format!(
            "seed={} samples={} tags={} ms={}",
            seed_id,
            samples.len(),
            tags.join(","),
            t0.elapsed().as_millis()
        ),
    );
    tags
}

fn build_clean_track_query(raw_title: &str, raw_artist: &str) -> String {
    let without_pipe = raw_title
        .split_once("||")
        .or_else(|| raw_title.split_once(" | "))
        .map(|(left, _)| left)
        .unwrap_or(raw_title);
    let is_topic = is_topic_channel_name(raw_artist);
    let clean_artist = strip_topic_suffix(raw_artist).trim();
    let title_has_quoted_song = ['"', '“', '«'].iter().any(|&q| {
        without_pipe
            .split_once(q)
            .is_some_and(|(left, rest)| !left.trim().is_empty() && rest.trim().chars().count() >= 2)
    });
    let clean_title = clean_music_title(without_pipe)
        .replace(['"', '“', '”', '«', '»'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let title_lower = clean_title.to_lowercase();
    let title_has_artist_clue = title_has_quoted_song
        || title_lower.contains(" - ")
        || title_lower.contains(" — ")
        || title_lower.contains(" – ")
        || title_lower.contains(" by ")
        || title_lower.contains(" y ")
        || title_lower.contains(" & ")
        || title_lower.contains(" feat")
        || title_lower.contains(" ft.")
        || title_lower.contains('「')
        || title_lower.contains('【');
    let word_count = clean_title.split_whitespace().count();

    // Never prepend a fan/lyrics channel name (e.g. "Djoulou Ram", "7clouds") when the title
    // already carries artist + track info.
    let base = if !clean_artist.is_empty()
        && clean_artist.to_lowercase() != "youtube"
        && !title_lower.contains(&clean_artist.to_lowercase())
        && (is_topic || (!title_has_artist_clue && word_count <= 4))
    {
        format!("{} {}", clean_artist, clean_title)
    } else {
        clean_title
    };

    base.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(100)
        .collect()
}

/// Fast single-request lookup (~300ms) that resolves the official `- Topic` / verified artist
/// `videoId` for a fan/lyrics-uploaded seed track so Discover's `/next` Mix (`RD<id>`) anchors
/// to the real artist's musical graph instead of a generic compilation channel (e.g. `7clouds`).
/// Returns `None` immediately (0ms) if the seed is already `- Topic` or `Official Audio`.
pub async fn resolve_official_mix_seed(
    video_id: &str,
    title: &str,
    artist: &str,
    duration: Option<f64>,
    proxy: &ProxyState,
    perf: &PerfLogger,
) -> Option<String> {
    let orig_id = video_id.trim();
    if !is_valid_id(orig_id, 16)
        || is_topic_channel_name(artist)
        || is_official_audio_title(title)
    {
        return None;
    }

    let query = build_clean_track_query(title, artist);
    if query.chars().count() < 3 {
        return None;
    }

    let search_url = Url::parse(INNERTUBE_SEARCH_URL).ok()?;
    if proxy.verify_host_public(&search_url).await.is_err() {
        return None;
    }

    let t0 = Instant::now();
    let audio_query = format!("{} audio", query);
    let audio_hits = innertube_search_once(&audio_query, 6, proxy)
        .await
        .unwrap_or_default();

    let original = RawSearchHit {
        id: orig_id.to_string(),
        title: title.to_string(),
        channel: artist.to_string(),
        duration,
        view_count: None,
        is_live: false,
        is_topic_channel: false,
        is_verified_artist: false,
    };

    let picked = SearchRanker::pick_official_mix_seed(&original, &audio_hits);
    perf.log(
        "yt.native.discover_seed",
        &format!(
            "orig={} official_mix_seed={} ms={}",
            orig_id,
            picked.as_deref().unwrap_or("-"),
            t0.elapsed().as_millis()
        ),
    );
    picked
}

fn looks_spanish_music_query(query: &str) -> bool {
    let lower = query.to_lowercase();
    if lower
        .chars()
        .any(|c| matches!(c, 'á' | 'é' | 'í' | 'ó' | 'ú' | 'ñ' | '¿' | '¡'))
    {
        return true;
    }
    const ES_WORDS: &[&str] = &[
        "amor", "corazon", "vida", "noche", "siempre", "contigo", "quiero", "eres", "como",
        "para", "cuando", "todo", "nada", "besos", "cancion", "solo", "sin", "por", "del",
        "los", "las", "una", "conmigo", "alma", "cielo", "tiempo", "ojos", "sueno",
    ];
    lower
        .split(|c: char| !c.is_alphanumeric())
        .any(|w| ES_WORDS.contains(&w))
}

fn sample_has_karaoke_metadata(sample: &TagSample) -> bool {
    const KARAOKE_MARKERS: &[&str] = &[
        "karaoke",
        "backing track",
        "no vocals",
        "no vocal",
        "minus one",
        "off vocal",
        "sing along",
        "instrumental version",
        "karafun",
        "sing king",
    ];
    let ch_low = sample.channel.to_lowercase();
    if KARAOKE_MARKERS.iter().any(|m| ch_low.contains(m)) {
        return true;
    }
    sample.keywords.iter().any(|kw| {
        let low = kw.to_lowercase();
        KARAOKE_MARKERS.iter().any(|m| low.contains(m))
    })
}

/// Paced background lookup that upgrades a Discover-recommended video (commonly an Official Music
/// Video with long intros/outros) into a clean audio version:
///   1) Official `- Topic` / `Official Audio` (stops after 1 call if found!)
///   2) Duration-modal & views-ranked clean `lyrics`/`letra` upload (after a gentle 150ms pause)
///   3) Safe fallback to the original track if no verified clean upgrade exists.
pub async fn resolve_clean_audio_version(
    video_id: &str,
    title: &str,
    artist: &str,
    duration: Option<f64>,
    is_official_audio: bool,
    proxy: &ProxyState,
    perf: &PerfLogger,
) -> Option<CleanAudioResolution> {
    let orig_id = video_id.trim();
    if !is_valid_id(orig_id, 16) {
        return None;
    }
    if is_official_audio || is_topic_channel_name(artist) || is_official_audio_title(title) {
        return None;
    }

    let query = build_clean_track_query(title, artist);
    if query.chars().count() < 3 {
        return None;
    }

    let Ok(search_url) = Url::parse(INNERTUBE_SEARCH_URL) else {
        return None;
    };
    if proxy.verify_host_public(&search_url).await.is_err() {
        return None;
    }

    let t0 = Instant::now();
    let original = RawSearchHit {
        id: orig_id.to_string(),
        title: title.to_string(),
        channel: artist.to_string(),
        duration,
        view_count: None,
        is_live: false,
        is_topic_channel: false,
        is_verified_artist: false,
    };

    // Step 1: Search `"<query> audio"` first — if a verified `- Topic` / Official Audio exists,
    // we upgrade immediately in a single HTTP request!
    let audio_query = format!("{} audio", query);
    let audio_hits = innertube_search_once(&audio_query, 6, proxy)
        .await
        .unwrap_or_default();

    if let Some(choice) = SearchRanker::pick_official_audio_fast(&original, &audio_hits) {
        perf.log(
            "yt.native.discover_clean",
            &format!(
                "orig={} new={} reason=official_audio_fast ms={}",
                orig_id,
                choice.item.id,
                t0.elapsed().as_millis()
            ),
        );
        return Some(CleanAudioResolution {
            item: choice.item,
            upgraded: true,
            keep_original_mix_seed: false,
            rejected_karaoke: false,
            reason: "official_audio".to_string(),
        });
    }

    // Gentle pacing pause before the second InnerTube query so background upgrades never burst
    tokio::time::sleep(Duration::from_millis(150)).await;

    let lyric_suffix = if looks_spanish_music_query(&query) {
        "letra"
    } else {
        "lyrics"
    };
    let lyrics_query = format!("{} {}", query, lyric_suffix);
    let lyrics_hits = innertube_search_once(&lyrics_query, 6, proxy)
        .await
        .unwrap_or_default();

    if let Some(mut choice) =
        SearchRanker::pick_clean_audio_replacement(&original, &audio_hits, &lyrics_hits)
    {
        let keep_mix_seed = choice.reason == CleanAudioReason::LyricsClean;
        if keep_mix_seed {
            // Preserve the clean artist name from the original official recommendation rather than
            // replacing it with a random lyrics uploader channel name.
            let orig_artist_clean = strip_topic_suffix(artist).trim();
            if !orig_artist_clean.is_empty() && orig_artist_clean.to_lowercase() != "youtube" {
                choice.item.artist = orig_artist_clean.to_string();
            }
        }
        let reason_str = match choice.reason {
            CleanAudioReason::OfficialAudio => "official_audio",
            CleanAudioReason::LyricsClean => "lyrics_clean",
        };
        perf.log(
            "yt.native.discover_clean",
            &format!(
                "orig={} new={} reason={} ms={}",
                orig_id,
                choice.item.id,
                reason_str,
                t0.elapsed().as_millis()
            ),
        );
        return Some(CleanAudioResolution {
            item: choice.item,
            upgraded: true,
            keep_original_mix_seed: keep_mix_seed,
            rejected_karaoke: false,
            reason: reason_str.to_string(),
        });
    }

    // Metadata safety net: if we are keeping a non-Topic upload as-is, inspect its YouTube
    // videoDetails keywords to catch disguised karaoke tracks whose title only says "(Lyrics)"/"(Lirik)".
    if let Ok(player_url) = Url::parse(INNERTUBE_PLAYER_URL) {
        if proxy.verify_host_public(&player_url).await.is_ok() {
            if let Some(sample) = fetch_player_tag_sample(orig_id, proxy).await {
                if sample_has_karaoke_metadata(&sample) {
                    perf.log(
                        "yt.native.discover_clean",
                        &format!(
                            "orig={} rejected=metadata_karaoke ms={}",
                            orig_id,
                            t0.elapsed().as_millis()
                        ),
                    );
                    return Some(CleanAudioResolution {
                        item: SearchResultItem {
                            id: orig_id.to_string(),
                            title: title.to_string(),
                            artist: artist.to_string(),
                            duration,
                            source: "remote".to_string(),
                            target: format!("https://www.youtube.com/watch?v={}", orig_id),
                            is_official_audio: false,
                            is_live: false,
                            from_anchor: false,
                            matches_primary_tag: false,
                            sparse_seed: false,
                            pool_warming: false,
                        },
                        upgraded: false,
                        keep_original_mix_seed: false,
                        rejected_karaoke: true,
                        reason: "metadata_karaoke".to_string(),
                    });
                }
            }
        }
    }

    perf.log(
        "yt.native.discover_clean",
        &format!(
            "orig={} kept=original ms={}",
            orig_id,
            t0.elapsed().as_millis()
        ),
    );
    None
}

fn build_rotating_tag_query(
    tags: &[String],
    manual_tags: &[String],
    rotation_step: usize,
) -> Option<String> {
    // Always prioritize user-added manual tags ahead of auto-extracted tags so editing tags
    // immediately steers the radio instead of being truncated past `.take(3)`.
    let mut prioritized: Vec<String> = Vec::new();
    for raw in manual_tags.iter().chain(tags.iter()) {
        let trimmed = raw.trim();
        if trimmed.chars().count() < 2 {
            continue;
        }
        let low = trimmed.to_lowercase();
        if !prioritized.iter().any(|p| p.to_lowercase() == low) {
            prioritized.push(trimmed.to_string());
        }
    }
    if prioritized.is_empty() {
        return None;
    }

    let t1 = &prioritized[0];
    let t2 = prioritized.get(1);
    let t3 = prioritized.get(2);

    let query = match rotation_step % 4 {
        0 => match t2 {
            Some(b) => format!("{} {} hits", t1, b),
            None => format!("{} hits", t1),
        },
        1 => match t2 {
            Some(b) => format!("best {} {} songs", t1, b),
            None => format!("best {} songs", t1),
        },
        2 => match t2 {
            Some(b) => format!("{} {} official audio", t1, b),
            None => format!("{} classics", t1),
        },
        _ => match (t2, t3) {
            (Some(b), Some(c)) => format!("{} {} hits", b, c),
            (Some(b), None) => format!("{} {} classics", t1, b),
            _ => format!("{} greatest hits", t1),
        },
    };
    Some(query)
}

/// Builds a focused auto-tag discovery query strictly from **Tag #1 (primary specific genre)**
/// plus optional decade (e.g. `"nu metal 2000s hits"`, `"flamenco 80s hits"`, `"balada 2000s hits"`).
/// Skips broad umbrella genres (`pop`, `rock`, `latin`, etc.) so it never injects generic mainstream noise.
fn build_primary_auto_tag_query(tags: &[String], rotation_step: usize) -> Option<String> {
    let mut primary_genre: Option<String> = None;
    let mut decade: Option<String> = None;
    for raw in tags {
        let trimmed = raw.trim();
        if trimmed.chars().count() < 2 {
            continue;
        }
        let low = trimmed.to_lowercase();
        let is_decade = matches!(
            low.as_str(),
            "50s" | "60s" | "70s" | "80s" | "90s" | "2000s" | "2010s" | "2020s"
        );
        if is_decade {
            if decade.is_none() {
                decade = Some(trimmed.to_string());
            }
        } else if primary_genre.is_none() {
            if DiscoverRanker::is_umbrella_genre(&low) {
                return None;
            }
            primary_genre = Some(trimmed.to_string());
        }
    }
    let genre = primary_genre?;
    let query = match rotation_step % 4 {
        0 => match decade {
            Some(ref d) => format!("{} {} hits", genre, d),
            None => format!("{} hits", genre),
        },
        1 => format!("best {} songs", genre),
        2 => format!("{} official audio", genre),
        _ => match decade {
            Some(ref d) => format!("{} {} classics", genre, d),
            None => format!("{} classics", genre),
        },
    };
    Some(query)
}

/// Fast native YouTube Radio Mix + Related discovery via InnerTube /next + parallel /player
/// style/hit verification, supporting Strict mode (seed-anchored Mix + canonical genre/hit check
/// + rotating hit-oriented tag search) and Free mode (organic track-to-track radio drift).
#[allow(clippy::too_many_arguments)]
pub async fn fetch_related_music(
    seed_video_id: &str,
    anchor_video_id: Option<&str>,
    secondary_peer_id: Option<&str>,
    seed_duration: Option<f64>,
    seed_title: Option<&str>,
    seed_artist: Option<&str>,
    strict_mode: bool,
    tags: &[String],
    manual_tags: &[String],
    rotation_step: usize,
    avoid_artists: &[String],
    recent_artists: &[String],
    exclude_ids: &[String],
    exclude_titles: &[String],
    limit: usize,
    proxy: &ProxyState,
    perf: &PerfLogger,
) -> Option<Vec<SearchResultItem>> {
    let seed_id = seed_video_id.trim();
    if !is_valid_id(seed_id, 16) {
        return None;
    }

    let t0 = Instant::now();
    let endpoint = Url::parse(INNERTUBE_NEXT_URL).ok()?;
    if proxy.verify_host_public(&endpoint).await.is_err() {
        return None;
    }

    let anchor_id = anchor_video_id
        .map(str::trim)
        .filter(|id| is_valid_id(id, 16) && *id != seed_id);
    let peer2_id = secondary_peer_id
        .map(str::trim)
        .filter(|id| is_valid_id(id, 16) && *id != seed_id && Some(*id) != anchor_id);

    let seed_is_anchor = strict_mode && anchor_id.is_none();
    let seed_is_peer = strict_mode && anchor_id.is_some();
    let has_manual_tags = manual_tags.iter().any(|t| t.trim().chars().count() >= 2);
    let safe_limit = limit.clamp(2, 20);
    let excl_ids: HashSet<String> = exclude_ids.iter().cloned().collect();
    let opts = DiscoverOptions {
        strict_mode,
        tags,
        manual_tags,
        avoid_artists,
        seed_title,
        seed_artist,
    };

    // Primary engine in Strict mode (when user hasn't forced custom manual tags):
    // Artist-First Radio via YouTube Music (`Fans might also like` -> Wikidata genre filter
    // -> each band's official `Top Songs`). Falls back automatically to `/next` Mix for
    // uncataloged tracks, anime OSTs, manual tag steering, or Free mode!
    if strict_mode && !has_manual_tags {
        let radio_seed_id = anchor_id.unwrap_or(seed_id);
        if let Some(batch) = crate::artist_radio::fetch_artist_radio_hits(
            radio_seed_id,
            seed_title,
            seed_artist,
            tags,
            manual_tags,
            rotation_step,
            avoid_artists,
            recent_artists,
            exclude_ids,
            exclude_titles,
            proxy,
            perf,
        )
        .await
        {
            let target_limit = if batch.pool_warming { 1 } else { safe_limit };
            let (mut curated, trace) = DiscoverRanker::curate_with_trace(
                seed_id,
                seed_duration,
                recent_artists,
                &excl_ids,
                exclude_titles,
                batch.hits,
                Vec::new(),
                target_limit,
                &opts,
            );
            let min_artist_hits = if batch.pool_warming {
                1
            } else if safe_limit <= 4 {
                2
            } else {
                4
            };
            if curated.len() >= min_artist_hits {
                if batch.pool_warming {
                    curated.truncate(1);
                    for it in &mut curated {
                        it.pool_warming = true;
                    }
                }
                // YTM artist overview `Top Songs` omits duration; fill exact `lengthSeconds`
                // in parallel via cached `/player` metadata (~200ms wall time, 0ms when cached).
                let need_dur: Vec<String> = curated
                    .iter()
                    .filter(|it| it.duration.is_none())
                    .map(|it| it.id.clone())
                    .collect();
                if !need_dur.is_empty() {
                    if let Ok(pu) = Url::parse(INNERTUBE_PLAYER_URL) {
                        if proxy.verify_host_public(&pu).await.is_ok() {
                            let mut join_set = tokio::task::JoinSet::new();
                            for vid in need_dur {
                                let p = proxy.clone();
                                join_set.spawn(async move {
                                    let dur = fetch_player_enrichment(&vid, &p)
                                        .await
                                        .and_then(|e| e.duration);
                                    (vid, dur)
                                });
                            }
                            let mut dur_map: HashMap<String, f64> = HashMap::new();
                            while let Some(res) = join_set.join_next().await {
                                if let Ok((vid, Some(d))) = res {
                                    dur_map.insert(vid, d);
                                }
                            }
                            for it in &mut curated {
                                if it.duration.is_none() {
                                    if let Some(&d) = dur_map.get(&it.id) {
                                        it.duration = Some(d);
                                    }
                                }
                            }
                        }
                    }
                }

                perf.log(
                    "yt.native.discover",
                    &format!(
                        "mode=artist_radio seed={} strict=true active_tags=[{}] clash_drop={} results={} ms={}",
                        seed_id,
                        tags.join(","),
                        trace.clash_dropped.len(),
                        curated.len(),
                        t0.elapsed().as_millis()
                    ),
                );
                perf.log(
                    "yt.native.discover.trace",
                    &format!(
                        "clash_dropped=[{}] top=[{}]",
                        trace.clash_dropped.join(", "),
                        trace.top_picked.join(" | ")
                    ),
                );
                return Some(curated);
            }
        }
    }

    // Run tag-guided discovery in parallel:
    // - If user supplied manual tags: honor them directly.
    // - Otherwise (Strict mode with a specific Tag #1 like `nu metal`, `flamenco`, `balada`):
    //   inject focused Tag #1 (+ decade) hits in parallel; `DiscoverRanker` enforces that every
    //   auto-tag search candidate must pass independent Wikidata / `/player` genre verification!
    let active_tag_query = if strict_mode && has_manual_tags {
        build_rotating_tag_query(tags, manual_tags, rotation_step)
    } else if strict_mode {
        build_primary_auto_tag_query(tags, rotation_step)
    } else {
        None
    };

    let (primary_res, anchor_res, peer2_res, manual_search_res) = tokio::join!(
        fetch_next_once(seed_id, seed_is_anchor, seed_is_peer, proxy),
        async {
            if strict_mode {
                if let Some(aid) = anchor_id {
                    return fetch_next_once(aid, true, false, proxy).await;
                }
            }
            None
        },
        async {
            if strict_mode {
                if let Some(p2) = peer2_id {
                    return fetch_next_once(p2, false, true, proxy).await;
                }
            }
            None
        },
        async {
            if let Some(ref q) = active_tag_query {
                let Ok(su) = Url::parse(INNERTUBE_SEARCH_URL) else {
                    return None;
                };
                if proxy.verify_host_public(&su).await.is_err() {
                    return None;
                }
                let max_hits = if has_manual_tags { 14 } else { 10 };
                return tokio::time::timeout(
                    DISCOVER_HTTP_TIMEOUT,
                    innertube_search_once(q, max_hits, proxy),
                )
                .await
                .ok()
                .flatten();
            }
            None
        }
    );

    let mut mix_hits = Vec::new();
    let mut sidebar_hits = Vec::new();
    let mut ytm_sources = 0usize;

    if let Some((m, s, used_ytm)) = anchor_res {
        if used_ytm {
            ytm_sources += 1;
        }
        mix_hits.extend(m);
        sidebar_hits.extend(s);
    }
    if let Some((m, s, used_ytm)) = primary_res {
        if used_ytm {
            ytm_sources += 1;
        }
        mix_hits.extend(m);
        sidebar_hits.extend(s);
    }
    if let Some((m, s, used_ytm)) = peer2_res {
        if used_ytm {
            ytm_sources += 1;
        }
        mix_hits.extend(m);
        sidebar_hits.extend(s);
    }

    let fresh_mix_unique: HashSet<&str> = mix_hits
        .iter()
        .filter(|h| h.id != seed_id && !excl_ids.contains(&h.id) && !h.is_live)
        .map(|h| h.id.as_str())
        .collect();

    let mut used_tag_query = active_tag_query.clone();
    let mut tag_search_hits = manual_search_res;
    // Last-resort backfill only if collaborative-filtering Mixes ran dry (< 4 fresh candidates)
    if tag_search_hits.is_none() && strict_mode && fresh_mix_unique.len() < 4 && !tags.is_empty() {
        if let Some(fallback_q) = build_rotating_tag_query(tags, manual_tags, rotation_step) {
            if let Ok(su) = Url::parse(INNERTUBE_SEARCH_URL) {
                if proxy.verify_host_public(&su).await.is_ok() {
                    used_tag_query = Some(fallback_q.clone());
                    tag_search_hits = tokio::time::timeout(
                        DISCOVER_HTTP_TIMEOUT,
                        innertube_search_once(&fallback_q, 12, proxy),
                    )
                    .await
                    .ok()
                    .flatten();
                }
            }
        }
    }

    if let Some(raw_tag_hits) = tag_search_hits {
        for (idx, h) in raw_tag_hits.into_iter().enumerate() {
            mix_hits.push(RelatedRawHit {
                id: h.id,
                title: h.title,
                channel: h.channel,
                duration: h.duration,
                is_live: h.is_live,
                is_topic_channel: h.is_topic_channel,
                is_verified_artist: h.is_verified_artist,
                has_structured_artist: h.is_topic_channel || h.is_verified_artist,
                view_count: h.view_count,
                from_mix: false,
                from_sidebar: false,
                from_anchor_mix: false,
                from_peer_mix: false,
                mix_source_count: 0,
                from_tag_search: true,
                mix_rank: 15 + idx,
                detected_tags: Vec::new(),
                category: None,
            });
        }
    }

    if mix_hits.is_empty() && sidebar_hits.is_empty() {
        return None;
    }

    let allow_long_form = seed_duration.map(|d| d > 600.0).unwrap_or(false);
    let max_dur = if allow_long_form {
        (seed_duration.unwrap_or(900.0) * 2.5).max(3600.0)
    } else {
        600.0
    };

    // Parallel candidate verification (~500ms wall time, 0ms for cached videos/artists):
    // 1. `/player` enrichment for top 8 candidates (real `viewCount`, `category`, karaoke, YT tags)
    // 2. Wikidata artist genre verification in Strict mode for top 8 uncached candidate artists
    //    (so off-genre artists like 50 Cent / Eminem / Coolio are caught even when their YouTube
    //    video has zero keywords!).
    let mut enrich_ids: Vec<String> = Vec::with_capacity(8);
    let mut enrich_seen: HashSet<String> = HashSet::new();
    let mut wd_artist_queries: Vec<String> = Vec::with_capacity(14);
    let mut wd_artist_seen: HashSet<String> = HashSet::new();
    let should_verify_wd = strict_mode && (!tags.is_empty() || !manual_tags.is_empty());

    let player_ok = Url::parse(INNERTUBE_PLAYER_URL)
        .ok()
        .is_some();
    let player_host_ok = if player_ok {
        if let Ok(pu) = Url::parse(INNERTUBE_PLAYER_URL) {
            proxy.verify_host_public(&pu).await.is_ok()
        } else {
            false
        }
    } else {
        false
    };

    // Pass 0: 2-hop peer candidates first (highest drift risk in Strict mode!)
    // Pass 1: 1 `/player` enrichment per distinct artist across anchor/tag candidates + up to 9
    //         Wikidata artist lookups for Mix candidates (reserving up to 5 slots for tag_search!)
    // Pass 2: backfill remaining `/player` slots up to 8 and verify up to 5 `from_tag_search` artists
    let mut enrich_artist_seen: HashSet<String> = HashSet::new();
    for pass in 0..3 {
        for h in &mix_hits {
            if h.id == seed_id
                || excl_ids.contains(&h.id)
                || h.is_live
                || DiscoverRanker::is_non_music_junk_title(&h.title, allow_long_form)
                || DiscoverRanker::is_non_music_junk_channel(&h.channel)
            {
                continue;
            }
            if let Some(d) = h.duration {
                if d < 90.0 || d > max_dur {
                    continue;
                }
            }
            let is_peer_only = h.from_peer_mix && !h.from_anchor_mix;
            if pass == 0 && !is_peer_only {
                continue;
            }
            let art_cand = candidate_artist_for_verification(h);
            if player_host_ok
                && enrich_ids.len() < 8
                && (pass == 0 || h.view_count.is_none() || strict_mode)
            {
                let allow_artist = if pass < 2 {
                    art_cand
                        .as_ref()
                        .map(|a| enrich_artist_seen.insert(a.to_lowercase()))
                        .unwrap_or(true)
                } else {
                    true
                };
                if allow_artist && enrich_seen.insert(h.id.clone()) {
                    enrich_ids.push(h.id.clone());
                }
            }
            if should_verify_wd {
                let want_wd = if pass < 2 {
                    !h.from_tag_search && wd_artist_queries.len() < 9
                } else {
                    h.from_tag_search && wd_artist_queries.len() < 14
                };
                if want_wd {
                    if let Some(art) = art_cand {
                        let key = art.to_lowercase();
                        if crate::tag_providers::get_cached_artist_genres(&art).is_none()
                            && wd_artist_seen.insert(key)
                        {
                            wd_artist_queries.push(art);
                        }
                    }
                }
            }
        }
    }

    let mut enriched_count = 0usize;
    let mut wd_verified_count = 0usize;
    let mut karaoke_ids: HashSet<String> = HashSet::new();
    let mut enrich_map: HashMap<String, PlayerEnrichment> = HashMap::new();
    let mut wd_artist_map: HashMap<String, Vec<String>> = HashMap::new();

    let (player_results, wd_results) = tokio::join!(
        async {
            let mut out = Vec::new();
            if !enrich_ids.is_empty() {
                let mut join_set = tokio::task::JoinSet::new();
                for vid in enrich_ids {
                    let p = proxy.clone();
                    join_set.spawn(async move {
                        let res = fetch_player_enrichment(&vid, &p).await;
                        (vid, res)
                    });
                }
                while let Some(joined) = join_set.join_next().await {
                    if let Ok((vid, Some(enr))) = joined {
                        out.push((vid, enr));
                    }
                }
            }
            out
        },
        async {
            let mut out = Vec::new();
            if !wd_artist_queries.is_empty() {
                let mut join_set = tokio::task::JoinSet::new();
                for art in wd_artist_queries {
                    let p = proxy.clone();
                    let pf = perf.clone();
                    join_set.spawn(async move {
                        let genres =
                            crate::tag_providers::fetch_wikidata_artist_genres(&art, &p, &pf).await;
                        (art, genres)
                    });
                }
                while let Some(joined) = join_set.join_next().await {
                    if let Ok((art, genres)) = joined {
                        if !genres.is_empty() {
                            out.push((art, genres));
                        }
                    }
                }
            }
            out
        }
    );

    for (vid, enr) in player_results {
        enriched_count += 1;
        if sample_has_karaoke_metadata(&enr.sample) {
            karaoke_ids.insert(vid);
        } else {
            enrich_map.insert(vid, enr);
        }
    }
    for (art, genres) in wd_results {
        wd_verified_count += 1;
        wd_artist_map.insert(art.to_lowercase(), genres);
    }

    if !karaoke_ids.is_empty() {
        mix_hits.retain(|h| !karaoke_ids.contains(&h.id));
        sidebar_hits.retain(|h| !karaoke_ids.contains(&h.id));
    }
    for hit in mix_hits.iter_mut().chain(sidebar_hits.iter_mut()) {
        if let Some(enr) = enrich_map.get(&hit.id) {
            if hit.view_count.is_none() {
                hit.view_count = enr.view_count;
            }
            if enr.is_live {
                hit.is_live = true;
            }
            if hit.category.is_none() {
                hit.category = enr.category.clone();
            }
            let canon_tags =
                DiscoverRanker::extract_canonical_tags_from_keywords(&enr.sample.keywords);
            for tg in canon_tags {
                if !hit.detected_tags.contains(&tg) {
                    hit.detected_tags.push(tg);
                }
            }
        }
        // Attach verified Wikidata artist genres (either freshly fetched above or 0ms cached)
        if let Some(art) = candidate_artist_for_verification(hit) {
            let wd_genres = wd_artist_map
                .get(&art.to_lowercase())
                .cloned()
                .or_else(|| crate::tag_providers::get_cached_artist_genres(&art));
            if let Some(genres) = wd_genres {
                for tg in genres {
                    if !hit.detected_tags.contains(&tg) {
                        hit.detected_tags.push(tg);
                    }
                }
            }
        }
    }

    let (mut curated, trace) = DiscoverRanker::curate_with_trace(
        seed_id,
        seed_duration,
        recent_artists,
        &excl_ids,
        exclude_titles,
        mix_hits,
        sidebar_hits,
        safe_limit,
        &opts,
    );
    if strict_mode && !has_manual_tags {
        for it in &mut curated {
            it.sparse_seed = true;
        }
    }

    perf.log(
        "yt.native.discover",
        &format!(
            "anchor={} seed={} peer2={} ytm={} strict={} active_tags=[{}] manual=[{}] enriched={} wd_ver={} karaoke_drop={} clash_drop={} cat_drop={} tag_q={} results={} ms={}",
            anchor_id.unwrap_or("-"),
            seed_id,
            peer2_id.unwrap_or("-"),
            ytm_sources,
            strict_mode,
            tags.join(","),
            manual_tags.join(","),
            enriched_count,
            wd_verified_count,
            karaoke_ids.len(),
            trace.clash_dropped.len(),
            trace.category_dropped,
            used_tag_query.as_deref().unwrap_or("-"),
            curated.len(),
            t0.elapsed().as_millis()
        ),
    );
    perf.log(
        "yt.native.discover.trace",
        &format!(
            "clash_dropped=[{}] top=[{}]",
            trace.clash_dropped.join(", "),
            trace.top_picked.join(" | ")
        ),
    );

    if curated.is_empty() {
        None
    } else {
        Some(curated)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_youtube_duration_strings() {
        assert_eq!(parse_duration_text("3:42"), Some(222.0));
        assert_eq!(parse_duration_text("1:02:15"), Some(3735.0));
        assert_eq!(parse_duration_text("0:09"), Some(9.0));
        assert_eq!(parse_duration_text("LIVE"), None);
        assert_eq!(parse_duration_text(""), None);
    }

    #[test]
    fn cleans_lyric_tags_without_destroying_musical_info() {
        assert_eq!(
            clean_music_title("Coldplay - Yellow (Lyrics)"),
            "Coldplay - Yellow"
        );
        assert_eq!(
            clean_music_title("Soda Stereo - De Música Ligera [Official Lyric Video]"),
            "Soda Stereo - De Música Ligera"
        );
        assert_eq!(
            clean_music_title("Daft Punk - Instant Crush | Letra / Lyrics"),
            "Daft Punk - Instant Crush"
        );
        assert_eq!(
            clean_music_title("Nirvana - About A Girl (Acoustic) (Lyrics)"),
            "Nirvana - About A Girl (Acoustic)"
        );
        assert_eq!(
            clean_music_title("Queen - Bohemian Rhapsody (Live) [Letra]"),
            "Queen - Bohemian Rhapsody (Live)"
        );
        assert_eq!(clean_music_title("(Lyrics)"), "(Lyrics)");
    }

    #[test]
    fn detects_explicit_search_modifiers() {
        assert!(has_explicit_search_modifier("joe rogan podcast"));
        assert!(has_explicit_search_modifier("queen live aid"));
        assert!(has_explicit_search_modifier("cancion letra"));
        assert!(!has_explicit_search_modifier("pink floyd time"));
        assert!(!has_explicit_search_modifier("howard shore foundations of stone"));
    }

    #[test]
    fn parses_localized_view_counts() {
        assert_eq!(
            parse_view_count_text("45 M de visualizaciones"),
            Some(45_000_000)
        );
        assert_eq!(
            parse_view_count_text("5,4 mill. de suscriptores"),
            Some(5_400_000)
        );
        assert_eq!(
            parse_view_count_text("12,3 millones de oyentes mensuales"),
            Some(12_300_000)
        );
        assert_eq!(
            parse_view_count_text("1,2 mil M de reproducciones"),
            Some(1_200_000_000)
        );
        assert_eq!(
            parse_view_count_text("297 mil suscriptores"),
            Some(297_000)
        );
        assert_eq!(parse_view_count_text("1.2M views"), Some(1_200_000));
        assert_eq!(parse_view_count_text("340 K vistas"), Some(340_000));
        assert_eq!(parse_view_count_text("12,345 views"), Some(12_345));
        assert_eq!(parse_view_count_text("850 visualizaciones"), Some(850));
    }

    #[test]
    fn rotates_hit_queries_and_prioritizes_manual_tags() {
        let auto = vec![
            "flamenco".to_string(),
            "rumba flamenca".to_string(),
            "spanish".to_string(),
        ];
        let manual = vec!["90s".to_string()];
        let q0 = build_rotating_tag_query(&auto, &manual, 0).unwrap();
        let q1 = build_rotating_tag_query(&auto, &manual, 1).unwrap();
        let q2 = build_rotating_tag_query(&auto, &manual, 2).unwrap();
        assert_eq!(q0, "90s flamenco hits");
        assert_eq!(q1, "best 90s flamenco songs");
        assert_eq!(q2, "90s flamenco official audio");
        assert_ne!(q0, q1);
        assert_ne!(q1, q2);

        // Focused primary auto-tag query uses ONLY Tag #1 + decade and skips broad umbrellas
        let lp_tags = vec![
            "nu metal".to_string(),
            "alternative rock".to_string(),
            "2000s".to_string(),
        ];
        assert_eq!(
            build_primary_auto_tag_query(&lp_tags, 0).as_deref(),
            Some("nu metal 2000s hits")
        );
        assert_eq!(
            build_primary_auto_tag_query(&lp_tags, 1).as_deref(),
            Some("best nu metal songs")
        );
        assert_eq!(
            build_primary_auto_tag_query(&lp_tags, 2).as_deref(),
            Some("nu metal official audio")
        );
        assert!(build_primary_auto_tag_query(&["pop".to_string(), "2000s".to_string()], 0).is_none());
    }

    #[test]
    fn parses_ytm_structured_artist_year_and_atv_wrapper_without_title_guessing() {
        let sample = json!({
            "contents": [
                {
                    "playlistPanelVideoWrapperRenderer": {
                        "primaryRenderer": {
                            "playlistPanelVideoRenderer": {
                                "videoId": "omv11111111",
                                "title": { "runs": [{ "text": "Bring Me To Life" }] },
                                "longBylineText": {
                                    "runs": [
                                        {
                                            "text": "Evanescence",
                                            "navigationEndpoint": {
                                                "browseEndpoint": {
                                                    "browseEndpointContextSupportedConfigs": {
                                                        "browseEndpointContextMusicConfig": {
                                                            "pageType": "MUSIC_PAGE_TYPE_ARTIST"
                                                        }
                                                    }
                                                }
                                            }
                                        },
                                        { "text": " • " },
                                        { "text": "Fallen" },
                                        { "text": " • " },
                                        { "text": "2003" }
                                    ]
                                },
                                "lengthText": { "runs": [{ "text": "3:56" }] },
                                "navigationEndpoint": {
                                    "watchEndpoint": {
                                        "watchEndpointMusicSupportedConfigs": {
                                            "watchEndpointMusicConfig": {
                                                "musicVideoType": "MUSIC_VIDEO_TYPE_OMV"
                                            }
                                        }
                                    }
                                }
                            }
                        },
                        "counterpart": [
                            {
                                "counterpartRenderer": {
                                    "playlistPanelVideoRenderer": {
                                        "videoId": "atv22222222",
                                        "title": { "runs": [{ "text": "Bring Me To Life" }] },
                                        "longBylineText": {
                                            "runs": [
                                                {
                                                    "text": "Evanescence",
                                                    "navigationEndpoint": {
                                                        "browseEndpoint": {
                                                            "browseEndpointContextSupportedConfigs": {
                                                                "browseEndpointContextMusicConfig": {
                                                                    "pageType": "MUSIC_PAGE_TYPE_ARTIST"
                                                                }
                                                            }
                                                        }
                                                    }
                                                },
                                                { "text": " • " },
                                                { "text": "Fallen" },
                                                { "text": " • " },
                                                { "text": "2003" }
                                            ]
                                        },
                                        "lengthText": { "runs": [{ "text": "3:56" }] },
                                        "navigationEndpoint": {
                                            "watchEndpoint": {
                                                "watchEndpointMusicSupportedConfigs": {
                                                    "watchEndpointMusicConfig": {
                                                        "musicVideoType": "MUSIC_VIDEO_TYPE_ATV"
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        ]
                    }
                }
            ]
        });

        let mut hits = Vec::new();
        collect_ytm_next_renderers(&sample, &mut hits);
        assert_eq!(hits.len(), 1, "wrapper must not emit duplicate OMV+ATV");
        assert_eq!(hits[0].id, "atv22222222");
        assert_eq!(hits[0].title, "Bring Me To Life");
        assert_eq!(hits[0].channel, "Evanescence");
        assert!(hits[0].is_topic_channel);
        assert!(hits[0].has_structured_artist);
        assert_eq!(hits[0].detected_tags, vec!["2000s".to_string()]);
        assert_eq!(
            candidate_artist_for_verification(&hits[0]).as_deref(),
            Some("Evanescence")
        );

        // Fallback regular YouTube video with inverted "Song - Artist" title uses structured channel
        let inverted_web_hit = RelatedRawHit {
            id: "inv33333333".into(),
            title: "Crawling [Official HD Music Video] - Linkin Park".into(),
            channel: "Linkin Park".into(),
            duration: Some(216.0),
            is_live: false,
            is_topic_channel: false,
            is_verified_artist: false,
            has_structured_artist: false,
            view_count: None,
            from_mix: true,
            from_sidebar: false,
            from_anchor_mix: true,
            from_peer_mix: false,
            mix_source_count: 1,
            from_tag_search: false,
            mix_rank: 0,
            detected_tags: Vec::new(),
            category: None,
        };
        assert_eq!(
            candidate_artist_for_verification(&inverted_web_hit).as_deref(),
            Some("Linkin Park")
        );
    }

    #[test]
    fn enforces_json_content_type_and_sanitizes_control_bidi_and_oversized_text() {
        assert!(is_json_content_type(Some("application/json")));
        assert!(is_json_content_type(Some("application/json; charset=UTF-8")));
        assert!(is_json_content_type(Some("application/problem+json")));
        assert!(!is_json_content_type(Some("text/html; charset=utf-8")));
        assert!(!is_json_content_type(Some("text/plain")));
        assert!(!is_json_content_type(None));

        // Strips BiDi RLO spoofing (`\u{202E}`) and control chars while keeping multilingual titles intact
        let poisoned = json!({ "simpleText": "Laura Pausini\u{202E} — 山下達郎 '락 (樂)'\x07\0\nLive" });
        assert_eq!(
            extract_yt_text(Some(&poisoned)).as_deref(),
            Some("Laura Pausini — 山下達郎 '락 (樂)' Live")
        );

        // Caps pathological oversized strings cleanly at MAX_YT_TEXT_CHARS
        let huge = json!({ "simpleText": "A".repeat(1000) });
        let out = extract_yt_text(Some(&huge)).expect("should keep capped text");
        assert_eq!(out.chars().count(), MAX_YT_TEXT_CHARS);
    }
}
