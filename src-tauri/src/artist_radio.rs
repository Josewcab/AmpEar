use crate::discover_ranker::{
    ArtistGenreEval, ArtistStyleFit, DiscoverRanker, RelatedRawHit, StationTagProfile,
};
use crate::perflog::PerfLogger;
use crate::proxy::ProxyState;
use crate::seed_graph::{GraphNeighbor, NodeStatus, SeedAnchoredGraph, SeedGraphNodeMeta};
use crate::youtube::{
    clean_music_title, extract_yt_text, is_valid_id, parse_duration_text, parse_view_count_text,
    read_bounded_json_response, strip_topic_suffix, ytm_remix_context, INNERTUBE_UA,
    MAX_INNERTUBE_JSON_BYTES,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use url::Url;

const YTM_SEARCH_URL: &str = "https://music.youtube.com/youtubei/v1/search?prettyPrint=false";
const YTM_BROWSE_URL: &str = "https://music.youtube.com/youtubei/v1/browse?prettyPrint=false";
const YTM_NEXT_URL: &str = "https://music.youtube.com/youtubei/v1/next?prettyPrint=false";
const YTM_ARTIST_TIMEOUT: Duration = Duration::from_secs(4);
const ARTIST_CACHE_TTL: Duration = Duration::from_secs(30 * 60);
const ARTIST_CACHE_MAX: usize = 256;
/// Maximum Top Songs retained per artist after lazy `"See all"` expansion.
const MAX_DEEP_TOP_SONGS: usize = 45;
/// Final retained pool size after collecting up to `POOL_COLLECT_TARGET` (70) and cutting to Top 50.
const POOL_TARGET_ACCEPTED: usize = 50;
/// Collector gathers up to 70 verified non-T4 artists before ranking and cutting down to Top 50.
const POOL_COLLECT_TARGET: usize = 70;
/// Maximum unvalidated ListenBrainz-only artists allowed in the final 50-artist pool.
const POOL_MAX_UNVALIDATED_LB_ONLY: usize = 10;
/// Collector wall-clock deadline from start (cancelled immediately if seed changes).
const POOL_COLLECTOR_DEADLINE: Duration = Duration::from_secs(25);
/// Dedicated wall-clock budget for post-collection `SeedAnchoredGraph` validation.
const GRAPH_VAL_DEADLINE: Duration = Duration::from_secs(10);
/// Algorithm version included in session pool cache keys so tuning changes auto-invalidate.
const ALGO_VERSION: &str = "v3";
/// Hard safety cap on YTM artist pages probed by the background collector.
const POOL_MAX_PROBED: usize = 64;
/// Stop early if 3 consecutive background expansion waves add 0 new accepted artists.
const POOL_MAX_EMPTY_WAVES: usize = 3;
/// Parallel YTM page fetches per background wave.
const POOL_WAVE_SIZE: usize = 6;
/// Polite pause between background expansion waves (keeps Wikidata & YTM comfortably below limits).
const POOL_WAVE_PAUSE: Duration = Duration::from_millis(500);
/// Extra backoff when Wikidata returns a transient HTTP error / 429 so candidates are retried cleanly.
const POOL_RATE_LIMIT_BACKOFF: Duration = Duration::from_secs(2);
/// Max new artist candidates checked on Wikidata per background wave.
const POOL_WD_BATCH_PER_WAVE: usize = 10;
const POOL_CACHE_TTL: Duration = Duration::from_secs(45 * 60);
const POOL_CACHE_MAX: usize = 8;
/// Minimum audience/subscribers when YouTube Music explicitly reports it on a related artist card
/// (filters out tiny noise/spam channels while keeping niche real bands untouched).
const MIN_RELATED_ARTIST_AUDIENCE: u64 = 20_000;
/// Minimum number of Wikidata-verified musical artists required to trust a YTM artist graph;
/// if fewer than 2 related artists have verified genres (e.g. brand-new acts with noisy YTM
/// graphs), fall back cleanly to YouTube's `/next` Mix.
const MIN_VERIFIED_BANDS_FOR_ARTIST_RADIO: usize = 2;

#[derive(Debug, Clone)]
pub struct YtmTopSong {
    pub video_id: String,
    pub title: String,
    pub duration: Option<f64>,
    pub view_count: Option<u64>,
    pub is_audio_track: bool,
    /// Structured artist credits parsed from YTM `flexColumns` (0 extra HTTP calls).
    pub co_artists: Vec<String>,
}

/// Output of `fetch_artist_radio_hits`: curated hits plus whether the background 50-artist
/// pool collector is still warming up (`pool_warming == true` -> caller emits 1 fast safe track
/// and tops up `#3..#6` as soon as `graph_validated` finishes).
#[derive(Debug, Clone)]
pub struct ArtistRadioBatch {
    pub hits: Vec<RelatedRawHit>,
    pub pool_warming: bool,
}

#[derive(Debug, Clone)]
pub struct YtmRelatedArtist {
    pub name: String,
    pub browse_id: String,
    pub subscriber_count: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct YtmArtistPage {
    pub name: String,
    pub audience: Option<u64>,
    pub top_songs: Vec<YtmTopSong>,
    pub all_songs_target: Option<(String, Option<String>)>,
    pub all_songs_loaded: bool,
    pub related_artists: Vec<YtmRelatedArtist>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct YtmSeedIdentity {
    pub artist_name: String,
    pub browse_id: String,
    pub song_title: Option<String>,
    pub song_video_id: Option<String>,
}

// ---------------------------------------------------------------------------
// In-memory 30-min caches (zero accounts, zero cookies, session-local)
// ---------------------------------------------------------------------------

fn browse_id_cache() -> &'static Mutex<HashMap<String, (Instant, Option<String>)>> {
    static CACHE: OnceLock<Mutex<HashMap<String, (Instant, Option<String>)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn artist_page_cache() -> &'static Mutex<HashMap<String, (Instant, YtmArtistPage)>> {
    static CACHE: OnceLock<Mutex<HashMap<String, (Instant, YtmArtistPage)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn seed_identity_cache() -> &'static Mutex<HashMap<String, (Instant, Option<YtmSeedIdentity>)>> {
    static CACHE: OnceLock<Mutex<HashMap<String, (Instant, Option<YtmSeedIdentity>)>>> =
        OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn seed_identity_cache_key(title: &str, artist: &str) -> String {
    format!("{}||{}", normalize_artist_cmp(title), normalize_artist_cmp(artist))
}

fn cache_get_seed_identity(key: &str) -> Option<Option<YtmSeedIdentity>> {
    let mut guard = seed_identity_cache().lock().ok()?;
    let now = Instant::now();
    if let Some((ts, val)) = guard.get(key) {
        if now.duration_since(*ts) <= ARTIST_CACHE_TTL {
            return Some(val.clone());
        }
        guard.remove(key);
    }
    None
}

fn cache_put_seed_identity(key: String, val: Option<YtmSeedIdentity>) {
    if key.len() < 3 {
        return;
    }
    if let Ok(mut guard) = seed_identity_cache().lock() {
        if guard.len() >= ARTIST_CACHE_MAX && !guard.contains_key(&key) {
            if let Some(oldest) = guard
                .iter()
                .min_by_key(|(_, (ts, _))| *ts)
                .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest);
            }
        }
        guard.insert(key, (Instant::now(), val));
    }
}

pub fn get_cached_ytm_seed_identity(seed_title: &str, seed_artist: &str) -> Option<YtmSeedIdentity> {
    let key = seed_identity_cache_key(seed_title, seed_artist);
    cache_get_seed_identity(&key).flatten()
}

fn track_decade_cache() -> &'static Mutex<HashMap<String, (Instant, Option<String>)>> {
    static CACHE: OnceLock<Mutex<HashMap<String, (Instant, Option<String>)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn cache_get_track_decade(video_id: &str) -> Option<Option<String>> {
    let mut guard = track_decade_cache().lock().ok()?;
    let now = Instant::now();
    if let Some((ts, val)) = guard.get(video_id) {
        if now.duration_since(*ts) <= ARTIST_CACHE_TTL {
            return Some(val.clone());
        }
        guard.remove(video_id);
    }
    None
}

fn cache_put_track_decade(video_id: String, val: Option<String>) {
    if video_id.is_empty() {
        return;
    }
    if let Ok(mut guard) = track_decade_cache().lock() {
        if guard.len() >= ARTIST_CACHE_MAX && !guard.contains_key(&video_id) {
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

fn cache_get_browse_id(key: &str) -> Option<Option<String>> {
    let mut guard = browse_id_cache().lock().ok()?;
    let now = Instant::now();
    if let Some((ts, val)) = guard.get(key) {
        if now.duration_since(*ts) <= ARTIST_CACHE_TTL {
            return Some(val.clone());
        }
        guard.remove(key);
    }
    None
}

fn cache_put_browse_id(key: String, val: Option<String>) {
    if key.is_empty() {
        return;
    }
    if let Ok(mut guard) = browse_id_cache().lock() {
        if guard.len() >= ARTIST_CACHE_MAX && !guard.contains_key(&key) {
            if let Some(oldest) = guard
                .iter()
                .min_by_key(|(_, (ts, _))| *ts)
                .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest);
            }
        }
        guard.insert(key, (Instant::now(), val));
    }
}

fn cache_get_page(browse_id: &str) -> Option<YtmArtistPage> {
    let mut guard = artist_page_cache().lock().ok()?;
    let now = Instant::now();
    if let Some((ts, val)) = guard.get(browse_id) {
        if now.duration_since(*ts) <= ARTIST_CACHE_TTL {
            return Some(val.clone());
        }
        guard.remove(browse_id);
    }
    None
}

fn cache_put_page(browse_id: String, page: YtmArtistPage) {
    if browse_id.is_empty() {
        return;
    }
    if let Ok(mut guard) = artist_page_cache().lock() {
        if guard.len() >= ARTIST_CACHE_MAX && !guard.contains_key(&browse_id) {
            if let Some(oldest) = guard
                .iter()
                .min_by_key(|(_, (ts, _))| *ts)
                .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest);
            }
        }
        guard.insert(browse_id, (Instant::now(), page));
    }
}

// ---------------------------------------------------------------------------
// Text & ID validation helpers
// ---------------------------------------------------------------------------

pub fn is_valid_artist_browse_id(id: &str) -> bool {
    id.starts_with("UC")
        && (10..=48).contains(&id.len())
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

pub fn is_valid_songs_browse_id(id: &str) -> bool {
    (id.starts_with("VL") || id.starts_with("MPAD"))
        && (6..=80).contains(&id.len())
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn is_valid_browse_params(params: &str) -> bool {
    !params.is_empty()
        && params.len() <= 128
        && params
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '%' | '=' | '+' | '/'))
}

fn fold_latin_char(c: char) -> char {
    match c {
        'á' | 'à' | 'â' | 'ä' | 'ã' | 'å' | 'ā' => 'a',
        'é' | 'è' | 'ê' | 'ë' | 'ē' => 'e',
        'í' | 'ì' | 'î' | 'ï' | 'ī' => 'i',
        'ó' | 'ò' | 'ô' | 'ö' | 'õ' | 'ø' | 'ō' => 'o',
        'ú' | 'ù' | 'û' | 'ü' | 'ū' => 'u',
        'ñ' => 'n',
        'ç' => 'c',
        'ý' | 'ÿ' => 'y',
        'ž' => 'z',
        'š' => 's',
        'č' => 'c',
        'ł' => 'l',
        _ => c,
    }
}

fn normalize_artist_cmp(s: &str) -> String {
    strip_topic_suffix(s)
        .chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .map(fold_latin_char)
        .collect()
}

fn normalize_spaced_cmp(s: &str) -> String {
    strip_topic_suffix(s)
        .chars()
        .map(|c| {
            if c.is_alphanumeric() {
                c
            } else {
                ' '
            }
        })
        .flat_map(|c| c.to_lowercase())
        .map(fold_latin_char)
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn artist_mentioned_in(haystack_spaced: &str, artist_spaced: &str) -> bool {
    if artist_spaced.len() < 2 || haystack_spaced.len() < artist_spaced.len() {
        return false;
    }
    let mut from = 0usize;
    while let Some(rel) = haystack_spaced[from..].find(artist_spaced) {
        let start = from + rel;
        let end = start + artist_spaced.len();
        let left_ok = start == 0 || haystack_spaced.as_bytes()[start - 1] == b' ';
        let right_ok = end == haystack_spaced.len() || haystack_spaced.as_bytes()[end] == b' ';
        if left_ok && right_ok {
            return true;
        }
        if let Some(ch) = haystack_spaced[start..].chars().next() {
            from = start + ch.len_utf8();
        } else {
            break;
        }
    }
    false
}

// ---------------------------------------------------------------------------
// YouTube Music (`WEB_REMIX`) JSON parsers
// ---------------------------------------------------------------------------

fn extract_artist_browse_endpoint(nav: Option<&Value>) -> Option<String> {
    let ep = nav?.get("browseEndpoint")?;
    let page_type = ep
        .pointer("/browseEndpointContextSupportedConfigs/browseEndpointContextMusicConfig/pageType")
        .and_then(|v| v.as_str())?;
    if page_type != "MUSIC_PAGE_TYPE_ARTIST" {
        return None;
    }
    let bid = ep.get("browseId").and_then(|v| v.as_str())?;
    if is_valid_artist_browse_id(bid) {
        Some(bid.to_string())
    } else {
        None
    }
}

fn collect_search_artist_hits(val: &Value, out: &mut Vec<(String, String)>) {
    match val {
        Value::Object(map) => {
            // Top Result card for an artist (`musicCardShelfRenderer`)
            if let Some(card) = map.get("musicCardShelfRenderer").and_then(|v| v.as_object()) {
                if let Some(runs) = card
                    .get("title")
                    .and_then(|v| v.get("runs"))
                    .and_then(|v| v.as_array())
                {
                    for run in runs {
                        if let Some(bid) =
                            extract_artist_browse_endpoint(run.get("navigationEndpoint"))
                        {
                            if let Some(name) = run.get("text").and_then(|v| v.as_str()) {
                                let clean = name.trim();
                                if !clean.is_empty() && !out.iter().any(|(_, id)| id == &bid) {
                                    out.push((clean.to_string(), bid));
                                }
                            }
                        }
                    }
                }
            }

            // Artists shelf row (`musicResponsiveListItemRenderer`)
            if let Some(item) = map
                .get("musicResponsiveListItemRenderer")
                .and_then(|v| v.as_object())
            {
                if let Some(bid) = extract_artist_browse_endpoint(item.get("navigationEndpoint")) {
                    let name = item
                        .get("flexColumns")
                        .and_then(|v| v.as_array())
                        .and_then(|arr| arr.first())
                        .and_then(|c| {
                            extract_yt_text(c.pointer("/musicResponsiveListItemFlexColumnRenderer/text"))
                        })
                        .unwrap_or_default();
                    if !name.is_empty() && !out.iter().any(|(_, id)| id == &bid) {
                        out.push((name, bid));
                    }
                }
            }

            for v in map.values() {
                collect_search_artist_hits(v, out);
            }
        }
        Value::Array(arr) => {
            for item in arr {
                collect_search_artist_hits(item, out);
            }
        }
        _ => {}
    }
}

pub fn parse_ytm_artist_search_browse_id(json: &Value, expected_artist: &str) -> Option<String> {
    let mut hits = Vec::new();
    collect_search_artist_hits(json, &mut hits);
    if hits.is_empty() {
        return None;
    }
    let exp_norm = normalize_artist_cmp(expected_artist);
    if exp_norm.len() < 2 {
        return None;
    }
    // Pass 1: exact normalized artist name match
    if let Some((_, bid)) = hits
        .iter()
        .find(|(name, _)| normalize_artist_cmp(name) == exp_norm)
    {
        return Some(bid.clone());
    }
    // Pass 2: close containment match (e.g. "Camarón de la Isla" vs "Camarón")
    if let Some((_, bid)) = hits.iter().find(|(name, _)| {
        let n = normalize_artist_cmp(name);
        !n.is_empty() && (n.contains(&exp_norm) || exp_norm.contains(&n))
    }) {
        return Some(bid.clone());
    }
    // Pass 3: top search artist hit (handles localized scripts like 山下達郎 vs Tatsuro Yamashita)
    hits.into_iter().next().map(|(_, bid)| bid)
}

/// Strict YTM artist search matcher for external providers (e.g. ListenBrainz): requires
/// `MUSIC_PAGE_TYPE_ARTIST` with exact normalized name match or high-overlap containment (>= 6 chars
/// and >= 60% length ratio). Never falls back blindly to Pass 3 to prevent homonym collisions
/// ("Europe", "Camila", "Pantera", "Body Count").
pub fn parse_ytm_artist_search_browse_id_strict(
    json: &Value,
    expected_artist: &str,
) -> Option<String> {
    let mut hits = Vec::new();
    collect_search_artist_hits(json, &mut hits);
    if hits.is_empty() {
        return None;
    }
    let exp_norm = normalize_artist_cmp(expected_artist);
    if exp_norm.len() < 2 {
        return None;
    }
    // Pass 1: exact normalized artist name match
    if let Some((_, bid)) = hits
        .iter()
        .find(|(name, _)| normalize_artist_cmp(name) == exp_norm)
    {
        return Some(bid.clone());
    }
    // Pass 2: high-overlap containment only for longer unambiguous names (no short homonyms)
    if exp_norm.len() >= 6 {
        if let Some((_, bid)) = hits.iter().find(|(name, _)| {
            let n = normalize_artist_cmp(name);
            if n.len() < 6 {
                return false;
            }
            if !(n.contains(&exp_norm) || exp_norm.contains(&n)) {
                return false;
            }
            let min_l = n.len().min(exp_norm.len());
            let max_l = n.len().max(exp_norm.len());
            min_l * 10 >= max_l * 6
        }) {
            return Some(bid.clone());
        }
    }
    None
}

fn extract_first_artist_run(runs: &[Value]) -> Option<(String, String)> {
    for run in runs {
        if let Some(bid) = extract_artist_browse_endpoint(run.get("navigationEndpoint")) {
            if let Some(name) = run.get("text").and_then(|v| v.as_str()) {
                let clean = name.trim();
                if !clean.is_empty() {
                    return Some((clean.to_string(), bid));
                }
            }
        }
    }
    None
}

fn collect_search_song_identities(
    val: &Value,
    out: &mut Vec<(String, String, String, Option<String>)>,
) {
    match val {
        Value::Object(map) => {
            // Song Top Result card (`musicCardShelfRenderer`)
            if let Some(card) = map.get("musicCardShelfRenderer").and_then(|v| v.as_object()) {
                let watch_vid = card
                    .get("title")
                    .and_then(|v| v.get("runs"))
                    .and_then(|v| v.as_array())
                    .and_then(|runs| {
                        runs.iter().find_map(|r| {
                            r.pointer("/navigationEndpoint/watchEndpoint/videoId")
                                .and_then(|v| v.as_str())
                        })
                    })
                    .or_else(|| {
                        card.get("onTap")
                            .and_then(|v| v.pointer("/watchEndpoint/videoId"))
                            .and_then(|v| v.as_str())
                    })
                    .filter(|vid| is_valid_id(vid, 16))
                    .map(str::to_string);
                if watch_vid.is_some() {
                    let song_title = extract_yt_text(card.get("title")).unwrap_or_default();
                    let artist_hit = card
                        .get("subtitle")
                        .and_then(|v| v.get("runs"))
                        .and_then(|v| v.as_array())
                        .and_then(|runs| extract_first_artist_run(runs));
                    if let (false, Some((art_name, bid))) = (song_title.is_empty(), artist_hit) {
                        if !out.iter().any(|(t, _, id, _)| id == &bid && t == &song_title) {
                            out.push((song_title, art_name, bid, watch_vid));
                        }
                    }
                }
            }

            // Song shelf row (`musicResponsiveListItemRenderer`)
            if let Some(item) = map
                .get("musicResponsiveListItemRenderer")
                .and_then(|v| v.as_object())
            {
                let watch_vid = item
                    .get("playlistItemData")
                    .and_then(|v| v.get("videoId"))
                    .and_then(|v| v.as_str())
                    .or_else(|| {
                        item.get("overlay")
                            .and_then(|v| {
                                v.pointer("/musicItemThumbnailOverlayRenderer/content/musicPlayButtonRenderer/playNavigationEndpoint/watchEndpoint/videoId")
                            })
                            .and_then(|v| v.as_str())
                    })
                    .filter(|vid| is_valid_id(vid, 16))
                    .map(str::to_string);
                if watch_vid.is_some() {
                    if let Some(cols) = item.get("flexColumns").and_then(|v| v.as_array()) {
                        let song_title = cols
                            .first()
                            .and_then(|c| {
                                extract_yt_text(
                                    c.pointer("/musicResponsiveListItemFlexColumnRenderer/text"),
                                )
                            })
                            .unwrap_or_default();
                        let artist_hit = cols.iter().skip(1).find_map(|c| {
                            c.pointer("/musicResponsiveListItemFlexColumnRenderer/text/runs")
                                .and_then(|v| v.as_array())
                                .and_then(|runs| extract_first_artist_run(runs))
                        });
                        if let (false, Some((art_name, bid))) = (song_title.is_empty(), artist_hit) {
                            if !out.iter().any(|(t, _, id, _)| id == &bid && t == &song_title) {
                                out.push((song_title, art_name, bid, watch_vid));
                            }
                        }
                    }
                }
            }

            for v in map.values() {
                collect_search_song_identities(v, out);
            }
        }
        Value::Array(arr) => {
            for item in arr {
                collect_search_song_identities(item, out);
            }
        }
        _ => {}
    }
}

fn word_overlap_ratio(candidate: &str, haystack_spaced: &str) -> f32 {
    let cand_spaced = normalize_spaced_cmp(candidate);
    let words: Vec<&str> = cand_spaced
        .split_whitespace()
        .filter(|w| w.chars().count() >= 2)
        .collect();
    if words.is_empty() {
        return 0.0;
    }
    let hits = words
        .iter()
        .filter(|w| artist_mentioned_in(haystack_spaced, w))
        .count();
    hits as f32 / words.len() as f32
}

/// Extracts the canonical `(artist_name, browse_id, song_title)` from a YouTube Music search
/// payload, verifying coherence against the original YouTube video's title/channel so obscure
/// non-catalog uploads (e.g. anime OSTs) are never hijacked by an unrelated pop song.
pub fn parse_ytm_seed_identity(
    json: &Value,
    orig_title: &str,
    orig_artist: &str,
) -> Option<YtmSeedIdentity> {
    let orig_combined_norm = normalize_artist_cmp(&format!("{} {}", orig_title, orig_artist));
    let orig_combined_spaced = normalize_spaced_cmp(&format!("{} {}", orig_title, orig_artist));
    let orig_title_norm = normalize_artist_cmp(orig_title);
    let orig_title_spaced = normalize_spaced_cmp(orig_title);
    if orig_combined_norm.len() < 2 {
        return None;
    }

    let artist_matches = |ytm_artist: &str| -> bool {
        let art_norm = normalize_artist_cmp(ytm_artist);
        if art_norm.len() < 2 {
            return false;
        }
        (art_norm.len() >= 3 && orig_combined_norm.contains(&art_norm))
            || word_overlap_ratio(ytm_artist, &orig_combined_spaced) >= 0.5
    };

    let title_matches = |ytm_title: &str| -> bool {
        let tit_norm = normalize_artist_cmp(ytm_title);
        if tit_norm.len() < 3 {
            return false;
        }
        orig_title_norm.contains(&tit_norm)
            || (orig_title_norm.len() >= 4 && tit_norm.contains(&orig_title_norm))
            || word_overlap_ratio(ytm_title, &orig_title_spaced) >= 0.6
    };

    let mut song_hits: Vec<(String, String, String, Option<String>)> = Vec::new();
    collect_search_song_identities(json, &mut song_hits);

    let mut best: Option<(u8, YtmSeedIdentity)> = None;
    for (song_title, artist_name, browse_id, song_video_id) in song_hits.into_iter().take(6) {
        let art_ok = artist_matches(&artist_name);
        let tit_ok = title_matches(&song_title);
        let tit_words = normalize_spaced_cmp(&song_title).split_whitespace().count();
        let score = if art_ok && tit_ok {
            3
        } else if art_ok {
            2
        } else if tit_ok && tit_words >= 2 {
            1
        } else {
            0
        };
        if score == 0 {
            continue;
        }
        let candidate = YtmSeedIdentity {
            artist_name,
            browse_id,
            song_title: if tit_ok { Some(song_title) } else { None },
            song_video_id: if tit_ok { song_video_id } else { None },
        };
        if best.as_ref().is_none_or(|(s, _)| score > *s) {
            best = Some((score, candidate));
            if score == 3 {
                break;
            }
        }
    }
    if let Some((_, identity)) = best {
        return Some(identity);
    }

    // Fallback: direct artist match from YTM search (e.g. `laurapausinitv` -> `Laura Pausini`)
    let mut artist_hits = Vec::new();
    collect_search_artist_hits(json, &mut artist_hits);
    for (artist_name, browse_id) in artist_hits.into_iter().take(4) {
        if artist_matches(&artist_name) {
            return Some(YtmSeedIdentity {
                artist_name,
                browse_id,
                song_title: None,
                song_video_id: None,
            });
        }
    }
    None
}

fn build_ytm_seed_search_query(seed_title: &str, seed_artist: &str) -> String {
    let without_pipe = seed_title
        .split_once("||")
        .or_else(|| seed_title.split_once(" | "))
        .map(|(left, _)| left)
        .unwrap_or(seed_title);
    let has_quoted_song = ['"', '“', '«'].iter().any(|&q| {
        without_pipe
            .split_once(q)
            .is_some_and(|(l, r)| !l.trim().is_empty() && r.trim().chars().count() >= 2)
    }) || without_pipe
        .split_once(" '")
        .is_some_and(|(l, r)| !l.trim().is_empty() && r.trim().chars().count() >= 2);
    let clean_title = clean_music_title(without_pipe)
        .replace(['"', '“', '”', '«', '»', '\''], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let clean_artist = strip_topic_suffix(seed_artist).trim();
    let title_low = clean_title.to_lowercase();
    let title_has_artist_clue = has_quoted_song
        || title_low.contains(" - ")
        || title_low.contains(" — ")
        || title_low.contains(" – ")
        || title_low.contains(" by ")
        || title_low.contains(" y ")
        || title_low.contains(" & ")
        || title_low.contains(" feat")
        || title_low.contains(" ft.");
    let word_count = clean_title.split_whitespace().count();
    let artist_already_in_title = !clean_artist.is_empty()
        && normalize_artist_cmp(&clean_title).contains(&normalize_artist_cmp(clean_artist));
    let is_fan = crate::musicbrainz::clean_channel_artist(seed_artist).is_none();

    if !clean_artist.is_empty()
        && !is_fan
        && !artist_already_in_title
        && (!title_has_artist_clue && word_count <= 4)
    {
        format!("{} {}", clean_artist, clean_title)
    } else {
        clean_title
    }
}

/// Resolves the canonical artist name, artist `browse_id`, and clean song title for any chaotic
/// YouTube seed video via anonymous YouTube Music (`WEB_REMIX`) search (~250ms, 30-min cached).
/// Also pre-warms `browse_id_cache` so `fetch_artist_radio_hits` starts at 0ms.
pub async fn resolve_ytm_seed_identity(
    seed_title: &str,
    seed_artist: &str,
    proxy: &ProxyState,
    perf: &PerfLogger,
) -> Option<YtmSeedIdentity> {
    let key = seed_identity_cache_key(seed_title, seed_artist);
    if let Some(cached) = cache_get_seed_identity(&key) {
        return cached;
    }

    let t0 = Instant::now();
    let query = build_ytm_seed_search_query(seed_title, seed_artist);
    if query.chars().count() < 2 {
        return None;
    }

    let body = json!({
        "query": query,
        "context": {
            "client": ytm_remix_context()
        }
    });
    let mut found = ytm_post_json(YTM_SEARCH_URL, body, proxy)
        .await
        .and_then(|j| parse_ytm_seed_identity(&j, seed_title, seed_artist));

    // If combined search missed on a YouTube channel handle (e.g. `laurapausinitv`),
    // try resolving the channel handle directly as an artist on YouTube Music.
    if found.is_none() {
        let clean_ch = strip_topic_suffix(seed_artist).trim();
        let is_handle_like = clean_ch.chars().count() >= 4
            && !clean_ch.contains(' ')
            && crate::musicbrainz::clean_channel_artist(seed_artist).is_some()
            && normalize_artist_cmp(clean_ch) != normalize_artist_cmp(&query);
        if is_handle_like {
            let ch_body = json!({
                "query": clean_ch,
                "context": {
                    "client": ytm_remix_context()
                }
            });
            found = ytm_post_json(YTM_SEARCH_URL, ch_body, proxy)
                .await
                .and_then(|j| parse_ytm_seed_identity(&j, seed_title, seed_artist));
        }
    }

    if let Some(ref id) = found {
        cache_put_browse_id(
            normalize_artist_cmp(&id.artist_name),
            Some(id.browse_id.clone()),
        );
        perf.log_dev(
            "ytm.seed_identity",
            &format!(
                "hit=true q={} artist={} title={} browse={} ms={}",
                query,
                id.artist_name,
                id.song_title.as_deref().unwrap_or("-"),
                id.browse_id,
                t0.elapsed().as_millis()
            ),
        );
    } else {
        perf.log_dev(
            "ytm.seed_identity",
            &format!("hit=false q={} ms={}", query, t0.elapsed().as_millis()),
        );
    }
    cache_put_seed_identity(key, found.clone());
    found
}

fn parse_top_song_row(item: &serde_json::Map<String, Value>) -> Option<YtmTopSong> {
    let watch_ep = item
        .get("overlay")
        .and_then(|v| {
            v.pointer("/musicItemThumbnailOverlayRenderer/content/musicPlayButtonRenderer/playNavigationEndpoint/watchEndpoint")
        })
        .or_else(|| {
            item.get("flexColumns")
                .and_then(|v| v.as_array())
                .and_then(|arr| arr.first())
                .and_then(|c| {
                    c.pointer("/musicResponsiveListItemFlexColumnRenderer/text/runs/0/navigationEndpoint/watchEndpoint")
                })
        });

    let video_id = item
        .get("playlistItemData")
        .and_then(|v| v.get("videoId"))
        .and_then(|v| v.as_str())
        .or_else(|| {
            watch_ep
                .and_then(|ep| ep.get("videoId"))
                .and_then(|v| v.as_str())
        })?;
    if !is_valid_id(video_id, 16) {
        return None;
    }

    let cols = item.get("flexColumns").and_then(|v| v.as_array())?;
    let title = cols
        .first()
        .and_then(|c| extract_yt_text(c.pointer("/musicResponsiveListItemFlexColumnRenderer/text")))?;
    if title.is_empty() || title == "[Deleted video]" || title == "[Private video]" {
        return None;
    }

    let mv_type = watch_ep
        .and_then(|ep| {
            ep.pointer("/watchEndpointMusicSupportedConfigs/watchEndpointMusicConfig/musicVideoType")
        })
        .and_then(|v| v.as_str());
    let is_audio_track = mv_type != Some("MUSIC_VIDEO_TYPE_OMV");

    let mut duration: Option<f64> = None;
    let mut view_count: Option<u64> = None;
    let mut co_artists: Vec<String> = Vec::new();
    let mut seen_co_norms: HashSet<String> = HashSet::new();

    for col in cols.iter().skip(1) {
        if let Some(runs) = col
            .pointer("/musicResponsiveListItemFlexColumnRenderer/text/runs")
            .and_then(|v| v.as_array())
        {
            for run in runs {
                let bid = run
                    .pointer("/navigationEndpoint/browseEndpoint/browseId")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let page_type = run
                    .pointer("/navigationEndpoint/browseEndpoint/browseEndpointContextSupportedConfigs/browseEndpointContextMusicConfig/pageType")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let is_artist_run =
                    page_type == "MUSIC_PAGE_TYPE_ARTIST" || bid.starts_with("UC");
                if is_artist_run {
                    if let Some(name) = run.get("text").and_then(|v| v.as_str()) {
                        let trimmed = name.trim();
                        let norm = normalize_artist_cmp(trimmed);
                        if norm.len() >= 2 && seen_co_norms.insert(norm) {
                            co_artists.push(trimmed.to_string());
                        }
                    }
                }
            }
        }
        if let Some(txt) =
            extract_yt_text(col.pointer("/musicResponsiveListItemFlexColumnRenderer/text"))
        {
            if duration.is_none() && txt.contains(':') {
                duration = parse_duration_text(&txt);
            }
            if view_count.is_none() {
                let low = txt.to_lowercase();
                if low.contains("play")
                    || low.contains("reproducci")
                    || low.contains("view")
                    || low.contains("vista")
                {
                    view_count = parse_view_count_text(&txt);
                }
            }
        }
    }
    if duration.is_none() {
        if let Some(fixed) = item.get("fixedColumns").and_then(|v| v.as_array()) {
            for col in fixed {
                if let Some(txt) = extract_yt_text(
                    col.pointer("/musicResponsiveListItemFixedColumnRenderer/text"),
                ) {
                    if let Some(d) = parse_duration_text(&txt) {
                        duration = Some(d);
                        break;
                    }
                }
            }
        }
    }

    Some(YtmTopSong {
        video_id: video_id.to_string(),
        title,
        duration,
        view_count,
        is_audio_track,
        co_artists,
    })
}

fn extract_shelf_all_songs_target(
    shelf: &serde_json::Map<String, Value>,
) -> Option<(String, Option<String>)> {
    let ep = shelf
        .get("bottomEndpoint")
        .and_then(|v| v.get("browseEndpoint"))
        .or_else(|| {
            shelf
                .get("title")
                .and_then(|v| v.get("runs"))
                .and_then(|v| v.as_array())
                .and_then(|runs| {
                    runs.iter()
                        .find_map(|r| r.pointer("/navigationEndpoint/browseEndpoint"))
                })
        })?;
    let bid = ep.get("browseId").and_then(|v| v.as_str())?;
    if !is_valid_songs_browse_id(bid) {
        return None;
    }
    let params = ep
        .get("params")
        .and_then(|v| v.as_str())
        .filter(|p| is_valid_browse_params(p))
        .map(str::to_string);
    Some((bid.to_string(), params))
}

fn extract_header_audience(json: &Value) -> Option<u64> {
    const POINTERS: &[&str] = &[
        "/header/musicImmersiveHeaderRenderer/monthlyListenerCount",
        "/header/musicVisualHeaderRenderer/monthlyListenerCount",
        "/header/musicImmersiveHeaderRenderer/subscriptionButton/subscribeButtonRenderer/longSubscriberCountText",
        "/header/musicImmersiveHeaderRenderer/subscriptionButton/subscribeButtonRenderer/subscriberCountText",
        "/header/musicVisualHeaderRenderer/subscriptionButton/subscribeButtonRenderer/longSubscriberCountText",
        "/header/musicVisualHeaderRenderer/subscriptionButton/subscribeButtonRenderer/subscriberCountText",
    ];
    let mut best: Option<u64> = None;
    for ptr in POINTERS {
        if let Some(txt) = extract_yt_text(json.pointer(ptr)) {
            if let Some(cnt) = parse_view_count_text(&txt).filter(|&c| c >= 100) {
                best = Some(best.map_or(cnt, |prev| prev.max(cnt)));
            }
        }
    }
    best
}

fn collect_artist_page_sections(
    val: &Value,
    self_browse_id: &str,
    top_songs: &mut Vec<YtmTopSong>,
    seen_song_ids: &mut HashSet<String>,
    all_songs_target: &mut Option<(String, Option<String>)>,
    related_artists: &mut Vec<YtmRelatedArtist>,
    seen_artist_ids: &mut HashSet<String>,
) {
    match val {
        Value::Object(map) => {
            // Top Songs shelf (`musicShelfRenderer`)
            if let Some(shelf) = map.get("musicShelfRenderer").and_then(|v| v.as_object()) {
                let mut shelf_added = 0usize;
                if let Some(contents) = shelf.get("contents").and_then(|v| v.as_array()) {
                    for entry in contents {
                        if let Some(row) = entry
                            .get("musicResponsiveListItemRenderer")
                            .and_then(|v| v.as_object())
                        {
                            if let Some(song) = parse_top_song_row(row) {
                                if seen_song_ids.insert(song.video_id.clone()) {
                                    top_songs.push(song);
                                    shelf_added += 1;
                                }
                            }
                        }
                    }
                }
                if shelf_added > 0 && all_songs_target.is_none() {
                    *all_songs_target = extract_shelf_all_songs_target(shelf);
                }
            }

            // "Fans might also like" carousel items (`musicTwoRowItemRenderer` with MUSIC_PAGE_TYPE_ARTIST)
            if let Some(card) = map.get("musicTwoRowItemRenderer").and_then(|v| v.as_object()) {
                if let Some(bid) = extract_artist_browse_endpoint(card.get("navigationEndpoint")) {
                    if bid != self_browse_id && seen_artist_ids.insert(bid.clone()) {
                        if let Some(name) = extract_yt_text(card.get("title")) {
                            // Parse audience directly without brittle locale keyword whitelists
                            // (handles "4.8M monthly audience", "297 K usuarios mensuales",
                            // "15,2 mill. suscriptores", etc.).
                            let subscriber_count = extract_yt_text(card.get("subtitle"))
                                .and_then(|sub| parse_view_count_text(&sub))
                                .filter(|&cnt| cnt >= 100);
                            related_artists.push(YtmRelatedArtist {
                                name,
                                browse_id: bid,
                                subscriber_count,
                            });
                        }
                    }
                }
            }

            for v in map.values() {
                collect_artist_page_sections(
                    v,
                    self_browse_id,
                    top_songs,
                    seen_song_ids,
                    all_songs_target,
                    related_artists,
                    seen_artist_ids,
                );
            }
        }
        Value::Array(arr) => {
            for item in arr {
                collect_artist_page_sections(
                    item,
                    self_browse_id,
                    top_songs,
                    seen_song_ids,
                    all_songs_target,
                    related_artists,
                    seen_artist_ids,
                );
            }
        }
        _ => {}
    }
}

fn collect_songs_browse_rows(
    val: &Value,
    out: &mut Vec<YtmTopSong>,
    seen_ids: &mut HashSet<String>,
) {
    if out.len() >= MAX_DEEP_TOP_SONGS {
        return;
    }
    match val {
        Value::Object(map) => {
            if let Some(row) = map
                .get("musicResponsiveListItemRenderer")
                .and_then(|v| v.as_object())
            {
                if let Some(song) = parse_top_song_row(row) {
                    if seen_ids.insert(song.video_id.clone()) {
                        out.push(song);
                        if out.len() >= MAX_DEEP_TOP_SONGS {
                            return;
                        }
                    }
                }
            }
            for v in map.values() {
                collect_songs_browse_rows(v, out, seen_ids);
                if out.len() >= MAX_DEEP_TOP_SONGS {
                    return;
                }
            }
        }
        Value::Array(arr) => {
            for item in arr {
                collect_songs_browse_rows(item, out, seen_ids);
                if out.len() >= MAX_DEEP_TOP_SONGS {
                    return;
                }
            }
        }
        _ => {}
    }
}

pub fn parse_ytm_songs_browse(json: &Value) -> Vec<YtmTopSong> {
    let mut out = Vec::new();
    let mut seen_ids = HashSet::new();
    collect_songs_browse_rows(json, &mut out, &mut seen_ids);
    out
}

pub fn merge_deep_top_songs(page: &mut YtmArtistPage, extra: Vec<YtmTopSong>) {
    let mut seen: HashSet<String> = page.top_songs.iter().map(|s| s.video_id.clone()).collect();
    for song in extra {
        if page.top_songs.len() >= MAX_DEEP_TOP_SONGS {
            break;
        }
        if seen.insert(song.video_id.clone()) {
            page.top_songs.push(song);
        }
    }
    page.all_songs_loaded = true;
}

pub fn parse_ytm_artist_page(
    json: &Value,
    browse_id: &str,
    fallback_name: &str,
) -> Option<YtmArtistPage> {
    let header_name = extract_yt_text(json.pointer("/header/musicImmersiveHeaderRenderer/title"))
        .or_else(|| extract_yt_text(json.pointer("/header/musicVisualHeaderRenderer/title")))
        .or_else(|| extract_yt_text(json.pointer("/header/musicHeaderRenderer/title")))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| fallback_name.trim().to_string());
    let audience = extract_header_audience(json);

    let mut top_songs = Vec::new();
    let mut seen_song_ids = HashSet::new();
    let mut all_songs_target = None;
    let mut related_artists = Vec::new();
    let mut seen_artist_ids = HashSet::new();
    collect_artist_page_sections(
        json,
        browse_id,
        &mut top_songs,
        &mut seen_song_ids,
        &mut all_songs_target,
        &mut related_artists,
        &mut seen_artist_ids,
    );

    if top_songs.is_empty() && related_artists.is_empty() {
        return None;
    }

    let all_songs_loaded = all_songs_target.is_none();
    Some(YtmArtistPage {
        name: header_name,
        audience,
        top_songs,
        all_songs_target,
        all_songs_loaded,
        related_artists,
    })
}

// ---------------------------------------------------------------------------
// Network fetchers (HTTPS-only, anti-SSRF checked, zero accounts/cookies)
// ---------------------------------------------------------------------------

async fn ytm_post_json(url_str: &str, body: Value, proxy: &ProxyState) -> Option<Value> {
    let endpoint = Url::parse(url_str).ok()?;
    if endpoint.scheme() != "https" || endpoint.host_str() != Some("music.youtube.com") {
        return None;
    }
    if proxy.verify_host_public(&endpoint).await.is_err() {
        return None;
    }
    let body_bytes = serde_json::to_vec(&body).ok()?;
    let resp = tokio::time::timeout(
        YTM_ARTIST_TIMEOUT,
        proxy
            .http_client()
            .post(url_str)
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

    read_bounded_json_response(resp, YTM_ARTIST_TIMEOUT, MAX_INNERTUBE_JSON_BYTES).await
}

async fn resolve_ytm_artist_browse_id(artist_name: &str, proxy: &ProxyState) -> Option<String> {
    let clean = strip_topic_suffix(artist_name).trim();
    if clean.chars().count() < 2 {
        return None;
    }
    let key = normalize_artist_cmp(clean);
    if let Some(cached) = cache_get_browse_id(&key) {
        return cached;
    }

    let body = json!({
        "query": clean,
        "context": {
            "client": ytm_remix_context()
        }
    });
    let json = ytm_post_json(YTM_SEARCH_URL, body, proxy).await;
    let found = json
        .as_ref()
        .and_then(|j| parse_ytm_artist_search_browse_id(j, clean));
    cache_put_browse_id(key, found.clone());
    found
}

async fn resolve_ytm_artist_browse_id_strict(
    artist_name: &str,
    proxy: &ProxyState,
) -> Option<String> {
    let clean = strip_topic_suffix(artist_name).trim();
    if clean.chars().count() < 2 {
        return None;
    }
    let key = format!("strict:{}", normalize_artist_cmp(clean));
    if let Some(cached) = cache_get_browse_id(&key) {
        return cached;
    }

    let body = json!({
        "query": clean,
        "context": {
            "client": ytm_remix_context()
        }
    });
    let json = ytm_post_json(YTM_SEARCH_URL, body, proxy).await;
    let found = json
        .as_ref()
        .and_then(|j| parse_ytm_artist_search_browse_id_strict(j, clean));
    cache_put_browse_id(key, found.clone());
    found
}

/// Fetches a YTM artist page directly when `browse_id` is already known, or lazily resolves
/// it via strict YTM artist search (used for ListenBrainz-only candidates after Wikidata approval).
async fn fetch_or_resolve_ytm_artist_page(
    browse_id: &str,
    artist_name: &str,
    proxy: &ProxyState,
) -> Option<(String, YtmArtistPage)> {
    let resolved_bid = if is_valid_artist_browse_id(browse_id) {
        browse_id.to_string()
    } else {
        resolve_ytm_artist_browse_id_strict(artist_name, proxy).await?
    };
    let page = fetch_ytm_artist_page(&resolved_bid, artist_name, proxy).await?;
    Some((resolved_bid, page))
}

async fn fetch_ytm_artist_page(
    browse_id: &str,
    fallback_name: &str,
    proxy: &ProxyState,
) -> Option<YtmArtistPage> {
    if !is_valid_artist_browse_id(browse_id) {
        return None;
    }
    if let Some(cached) = cache_get_page(browse_id) {
        return Some(cached);
    }

    let body = json!({
        "browseId": browse_id,
        "context": {
            "client": ytm_remix_context()
        }
    });
    let json = ytm_post_json(YTM_BROWSE_URL, body, proxy).await?;
    let page = parse_ytm_artist_page(&json, browse_id, fallback_name)?;
    cache_put_page(browse_id.to_string(), page.clone());
    Some(page)
}

/// Global (`gl: "US"`, `hl: "en"`) fetch for the seed artist `A`, run in parallel with the
/// regional (`ES`) fetch to compute `ES U US` union and prioritize `ES ∩ US` intersection.
async fn fetch_ytm_artist_page_us(
    browse_id: &str,
    fallback_name: &str,
    proxy: &ProxyState,
) -> Option<YtmArtistPage> {
    if !is_valid_artist_browse_id(browse_id) {
        return None;
    }
    let cache_key = format!("{}::US", browse_id);
    if let Some(cached) = cache_get_page(&cache_key) {
        return Some(cached);
    }

    let mut client = ytm_remix_context();
    client["hl"] = json!("en");
    client["gl"] = json!("US");
    let body = json!({
        "browseId": browse_id,
        "context": {
            "client": client
        }
    });
    let json = ytm_post_json(YTM_BROWSE_URL, body, proxy).await?;
    let page = parse_ytm_artist_page(&json, browse_id, fallback_name)?;
    cache_put_page(cache_key, page.clone());
    Some(page)
}

async fn fetch_ytm_all_songs(
    songs_browse_id: &str,
    params: Option<&str>,
    proxy: &ProxyState,
) -> Option<Vec<YtmTopSong>> {
    if !is_valid_songs_browse_id(songs_browse_id) {
        return None;
    }
    let mut body = json!({
        "browseId": songs_browse_id,
        "context": {
            "client": ytm_remix_context()
        }
    });
    if let Some(p) = params.filter(|p| is_valid_browse_params(p)) {
        body["params"] = json!(p);
    }
    let json = ytm_post_json(YTM_BROWSE_URL, body, proxy).await?;
    let songs = parse_ytm_songs_browse(&json);
    if songs.is_empty() {
        None
    } else {
        Some(songs)
    }
}

fn count_fresh_songs(
    page: &YtmArtistPage,
    artist_name: &str,
    seed_video_id: &str,
    excl_ids: &HashSet<&str>,
    exclude_titles: &[String],
) -> usize {
    page.top_songs
        .iter()
        .filter(|song| {
            if song.video_id == seed_video_id || excl_ids.contains(song.video_id.as_str()) {
                return false;
            }
            let dedup_label = format!("{} - {}", artist_name, song.title);
            !exclude_titles
                .iter()
                .any(|ex| DiscoverRanker::are_duplicate_titles(&dedup_label, ex))
        })
        .count()
}

/// Extracts guest/featured artist names declared inside a song title
/// (e.g. `(feat. Daddy Yankee)`, `ft. Jay-Z`, `(con Amaia Montero)`, `(with Justin Bieber)`).
pub fn extract_title_featured_artists(title: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    let mut push_guests = |raw: &str| {
        // Trim any trailing non-guest qualifiers inside the same clause
        let cleaned = raw
            .split(" - ")
            .next()
            .unwrap_or(raw)
            .split('|')
            .next()
            .unwrap_or(raw)
            .trim();
        // Split guest lists (`Daddy Yankee & Justin Bieber`, `A, B`, `A x B`)
        let normalized_sep = cleaned
            .replace(" & ", ",")
            .replace(" x ", ",")
            .replace(" X ", ",")
            .replace(" and ", ",")
            .replace(" y ", ",");
        for part in normalized_sep.split(',') {
            let trimmed = part
                .trim()
                .trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | '"' | '\'' | '.'));
            let norm = normalize_artist_cmp(trimmed);
            if norm.len() >= 2 && seen.insert(norm) {
                out.push(trimmed.to_string());
            }
        }
    };

    // 1. Check `(...)` and `[...]` segments for `feat./ft./featuring/con/with`
    const CON_WITH_LYRIC_STARTS: &[&str] = &[
        "mi ", "tu ", "su ", "el ", "la ", "los ", "las ", "un ", "una ", "todo", "toda", "my ",
        "your ", "the ", "all ", "no ", "you", "me", "him", "her", "us", "them", "ti", "migo",
        "tigo",
    ];
    let chars: Vec<char> = title.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let close = match chars[i] {
            '(' => ')',
            '[' => ']',
            _ => {
                i += 1;
                continue;
            }
        };
        let start = i + 1;
        let mut j = start;
        while j < chars.len() && chars[j] != close {
            j += 1;
        }
        if j > start {
            let seg: String = chars[start..j].iter().collect();
            let seg_trim = seg.trim();
            let seg_low = seg_trim.to_lowercase();
            let matched_rest = [
                "featuring ",
                "feat. ",
                "feat.",
                "feat ",
                "ft. ",
                "ft.",
                "ft ",
            ]
            .iter()
            .find_map(|pfx| {
                seg_low
                    .strip_prefix(pfx)
                    .map(|_| &seg_trim[pfx.len()..])
            })
            .or_else(|| {
                ["con ", "with "].iter().find_map(|pfx| {
                    let rest_low = seg_low.strip_prefix(pfx)?.trim();
                    let word_count = rest_low.split_whitespace().count();
                    if (1..=4).contains(&word_count)
                        && !CON_WITH_LYRIC_STARTS
                            .iter()
                            .any(|bad| rest_low.starts_with(bad) || rest_low == bad.trim())
                    {
                        Some(&seg_trim[pfx.len()..])
                    } else {
                        None
                    }
                })
            });
            if let Some(rest) = matched_rest {
                push_guests(rest);
            }
        }
        i = if j < chars.len() { j + 1 } else { j };
    }

    // 2. Also check unparenthesized ` feat. ` / ` ft. ` / ` featuring `
    let title_low = title.to_lowercase();
    for marker in [" featuring ", " feat. ", " feat ", " ft. ", " ft "] {
        if let Some(pos) = title_low.find(marker) {
            let after_byte = pos + marker.len();
            if after_byte < title.len() && title.is_char_boundary(after_byte) {
                let tail = &title[after_byte..];
                let end_pos = tail
                    .find(|c: char| matches!(c, '(' | '[' | '|' | '\n'))
                    .unwrap_or(tail.len());
                push_guests(&tail[..end_pos]);
            }
        }
    }

    out
}

/// Returns `true` when `song` credits a co-artist (either in YTM's structured artist column or
/// via `feat./ft./con/with` in the title) who is neither `primary_artist_name` nor present in the
/// active station pool (`allowed_artist_norms`, which includes the seed artist).
pub fn is_external_collaboration(
    song: &YtmTopSong,
    primary_artist_name: &str,
    allowed_artist_norms: &HashSet<String>,
) -> bool {
    let primary_norm = normalize_artist_cmp(primary_artist_name);
    let title_guests = extract_title_featured_artists(&song.title);
    for guest in song.co_artists.iter().chain(title_guests.iter()) {
        let g_norm = normalize_artist_cmp(guest);
        if g_norm.len() < 2 || g_norm == primary_norm {
            continue;
        }
        if !allowed_artist_norms.contains(&g_norm) {
            return true;
        }
    }
    false
}

fn count_clean_fresh_songs(
    page: &YtmArtistPage,
    artist_name: &str,
    seed_video_id: &str,
    excl_ids: &HashSet<&str>,
    exclude_titles: &[String],
    allowed_artist_norms: &HashSet<String>,
    seed_wants_alt: bool,
) -> usize {
    page.top_songs
        .iter()
        .filter(|song| {
            if song.video_id == seed_video_id || excl_ids.contains(song.video_id.as_str()) {
                return false;
            }
            let dedup_label = format!("{} - {}", artist_name, song.title);
            if exclude_titles
                .iter()
                .any(|ex| DiscoverRanker::are_duplicate_titles(&dedup_label, ex))
            {
                return false;
            }
            let is_alt = !seed_wants_alt && DiscoverRanker::has_alt_version_marker(&song.title);
            let is_ext = is_external_collaboration(song, artist_name, allowed_artist_norms);
            !is_alt && !is_ext
        })
        .count()
}

/// Lazily expands an artist's `"See all / Ver todo"` Top Songs shelf (up to `MAX_DEEP_TOP_SONGS = 45`)
/// when fewer than 3 clean, non-alt, non-external-collab fresh hits remain in the initial overview.
#[allow(clippy::too_many_arguments)]
async fn ensure_artist_deep_songs(
    browse_id: &str,
    mut page: YtmArtistPage,
    artist_name: &str,
    seed_video_id: &str,
    excl_ids: &HashSet<&str>,
    exclude_titles: &[String],
    allowed_artist_norms: &HashSet<String>,
    seed_wants_alt: bool,
    proxy: &ProxyState,
) -> YtmArtistPage {
    if page.all_songs_loaded {
        return page;
    }
    let clean_fresh = count_clean_fresh_songs(
        &page,
        artist_name,
        seed_video_id,
        excl_ids,
        exclude_titles,
        allowed_artist_norms,
        seed_wants_alt,
    );
    if clean_fresh >= 3 {
        return page;
    }
    if let Some((ref target_bid, ref target_params)) = page.all_songs_target {
        let extra = fetch_ytm_all_songs(target_bid, target_params.as_deref(), proxy)
            .await
            .unwrap_or_default();
        merge_deep_top_songs(&mut page, extra);
        cache_put_page(browse_id.to_string(), page.clone());
    } else {
        page.all_songs_loaded = true;
    }
    page
}

/// Pure helper: builds the union (`ES U US`) of seed `A`'s related artists and marks artists
/// present in BOTH regions (`ES ∩ US`), placing the intersection first.
pub fn merge_regional_related_artists(
    es: &[YtmRelatedArtist],
    us: &[YtmRelatedArtist],
) -> Vec<(YtmRelatedArtist, bool)> {
    let us_ids: HashSet<&str> = us.iter().map(|a| a.browse_id.as_str()).collect();
    let us_norms: HashSet<String> = us.iter().map(|a| normalize_artist_cmp(&a.name)).collect();

    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut seen_norms: HashSet<String> = HashSet::new();
    let mut intersection: Vec<(YtmRelatedArtist, bool)> = Vec::new();
    let mut single_region: Vec<(YtmRelatedArtist, bool)> = Vec::new();

    for ra in es {
        let norm = normalize_artist_cmp(&ra.name);
        if !seen_ids.insert(ra.browse_id.clone()) || !seen_norms.insert(norm.clone()) {
            continue;
        }
        let in_both = us_ids.contains(ra.browse_id.as_str()) || us_norms.contains(&norm);
        let mut merged = ra.clone();
        if in_both {
            if let Some(us_match) = us
                .iter()
                .find(|u| u.browse_id == ra.browse_id || normalize_artist_cmp(&u.name) == norm)
            {
                merged.subscriber_count = match (merged.subscriber_count, us_match.subscriber_count)
                {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(b),
                    (None, None) => None,
                };
            }
            intersection.push((merged, true));
        } else {
            single_region.push((merged, false));
        }
    }

    for ra in us {
        let norm = normalize_artist_cmp(&ra.name);
        if seen_ids.contains(&ra.browse_id) || seen_norms.contains(&norm) {
            continue;
        }
        seen_ids.insert(ra.browse_id.clone());
        seen_norms.insert(norm);
        single_region.push((ra.clone(), false));
    }

    intersection.extend(single_region);
    intersection
}

fn find_first_panel_decade(val: &Value) -> Option<String> {
    match val {
        Value::Object(map) => {
            if let Some(renderer) = map
                .get("playlistPanelVideoRenderer")
                .and_then(|v| v.as_object())
            {
                if let Some(runs) = renderer
                    .get("longBylineText")
                    .and_then(|v| v.get("runs"))
                    .and_then(|v| v.as_array())
                {
                    for run in runs {
                        let txt = run.get("text").and_then(|v| v.as_str()).unwrap_or("").trim();
                        if txt.len() == 4 && txt.chars().all(|c| c.is_ascii_digit()) {
                            if let Ok(yr) = txt.parse::<u32>() {
                                if (1950..=2029).contains(&yr) {
                                    if let Some(dec) = DiscoverRanker::canonicalize_musical_tag(txt)
                                    {
                                        return Some(dec.to_string());
                                    }
                                }
                            }
                        }
                    }
                }
            }
            for v in map.values() {
                if let Some(dec) = find_first_panel_decade(v) {
                    return Some(dec);
                }
            }
            None
        }
        Value::Array(arr) => {
            for item in arr {
                if let Some(dec) = find_first_panel_decade(item) {
                    return Some(dec);
                }
            }
            None
        }
        _ => None,
    }
}

/// Pure parser for the seed track's release decade from YouTube Music `WEB_REMIX /next`
/// (`playlistPanelVideoRenderer.longBylineText.runs`, e.g. `Laura Pausini • Mi Respuesta • 1998`).
pub fn parse_ytm_next_track_decade(json: &Value) -> Option<String> {
    find_first_panel_decade(json)
}

/// Fetches the structured release decade of a YouTube Music track via anonymous `WEB_REMIX /next`
/// (~200ms, 30-min cached) so decade selection uses multi-source consensus instead of trusting
/// iTunes alone.
pub async fn fetch_ytm_track_decade(
    video_id: &str,
    proxy: &ProxyState,
    perf: &PerfLogger,
) -> Option<String> {
    let vid = video_id.trim();
    if !is_valid_id(vid, 16) {
        return None;
    }
    if let Some(cached) = cache_get_track_decade(vid) {
        return cached;
    }

    let t0 = Instant::now();
    let body = json!({
        "videoId": vid,
        "context": {
            "client": ytm_remix_context()
        }
    });
    let found = ytm_post_json(YTM_NEXT_URL, body, proxy)
        .await
        .and_then(|j| parse_ytm_next_track_decade(&j));

    perf.log_dev(
        "ytm.track_decade",
        &format!(
            "vid={} decade={} ms={}",
            vid,
            found.as_deref().unwrap_or("-"),
            t0.elapsed().as_millis()
        ),
    );
    cache_put_track_decade(vid.to_string(), found.clone());
    found
}

/// Minimum number of Wikidata-verified direct YTM peer bands required before computing
/// peer-genre consensus for the seed station (blocks green/noisy graphs like brand-new acts).
const MIN_VERIFIED_PEERS_FOR_TAG_CONSENSUS: usize = 3;

/// Computes high-confidence consensus genres across the seed artist's direct YouTube Music
/// related artists (each verified on Wikidata). Requires `>= 3` verified peer bands and a
/// genre must appear in BOTH `>= 3` distinct bands AND `>= 40%` of verified bands, so single-band
/// outliers (e.g. `rock` 1/7 or `flamenco` 1/7 on Laura Pausini's peers) never leak through.
pub fn compute_peer_genre_consensus(band_genres: &[Vec<String>]) -> Vec<(String, u32)> {
    let verified_bands = band_genres.iter().filter(|g| !g.is_empty()).count();
    if verified_bands < MIN_VERIFIED_PEERS_FOR_TAG_CONSENSUS {
        return Vec::new();
    }

    let mut counts: HashMap<String, usize> = HashMap::new();
    for genres in band_genres {
        let mut seen_in_band: HashSet<&str> = HashSet::new();
        for g in genres {
            if seen_in_band.insert(g.as_str()) {
                *counts.entry(g.clone()).or_insert(0) += 1;
            }
        }
    }

    let mut ranked: Vec<(String, usize, u32)> = counts
        .into_iter()
        .filter(|(_, cnt)| *cnt >= 3 && (*cnt * 5 >= verified_bands * 2))
        .map(|(tag, cnt)| {
            // Majority (>= 50%, e.g. 4/7 pop latino or 5/10 nu metal) gets weight 3;
            // solid plurality (40%-49%) gets weight 2.
            let weight = if cnt * 2 >= verified_bands { 3 } else { 2 };
            (tag, cnt, weight)
        })
        .collect();

    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    ranked
        .into_iter()
        .take(3)
        .map(|(tag, _, w)| (tag, w))
        .collect()
}

/// Computes per-tag occurrence fractions (`0.0..=1.0`) across Wikidata-verified seed peers
/// for gradual neighborhood membership (`w = clamp((frac - 0.30) / 0.20, 0, 1)`).
pub fn compute_peer_genre_fractions(band_genres: &[Vec<String>]) -> Vec<(String, f32)> {
    let verified_bands = band_genres.iter().filter(|g| !g.is_empty()).count();
    if verified_bands < MIN_VERIFIED_PEERS_FOR_TAG_CONSENSUS {
        return Vec::new();
    }
    let mut counts: HashMap<String, usize> = HashMap::new();
    for genres in band_genres {
        let mut seen: HashSet<&str> = HashSet::new();
        for g in genres {
            if seen.insert(g.as_str()) {
                *counts.entry(g.clone()).or_insert(0) += 1;
            }
        }
    }
    let mut out: Vec<(String, f32)> = counts
        .into_iter()
        .filter(|(_, cnt)| *cnt >= 2)
        .map(|(tag, cnt)| (tag, cnt as f32 / verified_bands as f32))
        .collect();
    out.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });
    out
}

/// Fetches the seed artist's direct YouTube Music related bands (`Fans might also like`),
/// resolves their Wikidata genres in parallel (warming both caches to 0ms for `artist_radio`),
/// and returns strong majority consensus genres (`>= 3` bands & `>= 40%`).
pub async fn fetch_seed_peer_genre_consensus(
    browse_id: &str,
    artist_name: &str,
    proxy: &ProxyState,
    perf: &PerfLogger,
) -> Vec<(String, u32)> {
    if !is_valid_artist_browse_id(browse_id) {
        return Vec::new();
    }
    let t0 = Instant::now();
    let Some(seed_page) = fetch_ytm_artist_page(browse_id, artist_name, proxy).await else {
        return Vec::new();
    };

    let seed_norm = normalize_artist_cmp(&seed_page.name);
    let mut peer_names: Vec<String> = Vec::with_capacity(10);
    let mut seen_norms: HashSet<String> = HashSet::new();
    for ra in &seed_page.related_artists {
        if ra
            .subscriber_count
            .is_some_and(|cnt| cnt < MIN_RELATED_ARTIST_AUDIENCE)
        {
            continue;
        }
        let norm = normalize_artist_cmp(&ra.name);
        if norm.len() < 2 || norm == seed_norm || !seen_norms.insert(norm) {
            continue;
        }
        peer_names.push(ra.name.clone());
        if peer_names.len() >= 10 {
            break;
        }
    }
    if peer_names.len() < MIN_VERIFIED_PEERS_FOR_TAG_CONSENSUS {
        return Vec::new();
    }

    let mut join_set = tokio::task::JoinSet::new();
    for name in peer_names {
        let p = proxy.clone();
        let pf = perf.clone();
        join_set.spawn(async move {
            crate::tag_providers::fetch_wikidata_artist_genres(&name, &p, &pf).await
        });
    }

    let mut band_genres: Vec<Vec<String>> = Vec::new();
    while let Some(res) = join_set.join_next().await {
        if let Ok(genres) = res {
            band_genres.push(genres);
        }
    }

    let verified = band_genres.iter().filter(|g| !g.is_empty()).count();
    let consensus = compute_peer_genre_consensus(&band_genres);
    if !consensus.is_empty() || verified > 0 {
        let labels: Vec<String> = consensus
            .iter()
            .map(|(t, w)| format!("{}(w{})", t, w))
            .collect();
        perf.log_dev(
            "ytm.peer_genres",
            &format!(
                "seed={} verified={} consensus=[{}] ms={}",
                seed_page.name,
                verified,
                labels.join(","),
                t0.elapsed().as_millis()
            ),
        );
    }
    consensus
}

// ---------------------------------------------------------------------------
// Module A: Persistent Artist Pool & Parallel Background Collector (<= 50 artists)
// Module B: Pure Agnostic Artist Ranker (metadata-only, smooth monotonic audience)
// Module C: On-Demand Song Selector (short batches + soft decay + lazy 45-hit catalog)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PoolArtist {
    pub norm: String,
    pub name: String,
    pub browse_id: String,
    /// Optional MusicBrainz Artist UUID (from ListenBrainz) for unambiguous Wikidata `P434` lookup.
    #[allow(dead_code)]
    pub mbid: Option<String>,
    pub audience: Option<u64>,
    pub discovery_count: u32,
    /// Weighted peer consensus accumulated from recommending artists (weighted by each
    /// recommender's own genre fidelity & seed-graph bond; `Primary` peers weigh 4-5x more
    /// than fringe `Compatible` peers).
    pub consensus_weight: f32,
    pub in_global_intersection: bool,
    /// Whether this artist appeared directly in YTM `ES U US` seed neighbors.
    pub in_ytm_seed: bool,
    /// True if this artist entered exclusively from ListenBrainz and has not yet been confirmed
    /// in YTM neighbors or via `F -> A` graph validation (subject to the max-10 LB-only quota).
    pub lb_only: bool,
    /// Optional 0-indexed rank from ListenBrainz `similar-artists` (`None` = absent, 0 penalty).
    pub lb_rank: Option<usize>,
    /// Total valid ListenBrainz neighbors returned for the seed (used to scale `lb = 1..=12`).
    pub lb_total: usize,
    pub wd_genres: Vec<String>,
    pub style_fit: ArtistStyleFit,
    pub specific_tag_count: u8,
    /// True when the artist's own-tag match was in position >= 3 of a sprawling (>=5) Wikidata list.
    #[allow(dead_code)]
    pub is_tail_match: bool,
    /// Fraction (`0.0..=1.0`) of the artist's specific Wikidata genres outside the seed's families.
    pub foreign_specific_ratio: f32,
    /// True when `Compatible (42g)` came solely from an explicit cross-family bridge outside `own_families`.
    pub via_bridge_only: bool,
    /// Base genre points from `evaluate_artist_style_with_profile` before graph promotion.
    pub base_genre_pts: i32,
    /// True once smooth viral-hit audience scaling was applied from the artist's Top 5 songs
    /// (prevents later neighbor cards from overwriting the corrected audience back to raw peak).
    pub viral_corrected: bool,
    /// Enrichment metadata from decoupled `SeedAnchoredGraph` (direct/back-link/mutual with seed A).
    pub graph_meta: SeedGraphNodeMeta,
    pub expanded: bool,
}

/// Deterministic priority tiers for `pending_candidates`:
/// `T1` YTM seed level-1 -> `T2` LB Top 15 (Wikidata check) -> `T3` YTM level-2 consensus >= 2 ->
/// `T4` LB-only doubtful awaiting `F -> A` YTM check -> `T5` YTM level-2 single recommender.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum CandidateTier {
    #[cfg_attr(not(test), allow(dead_code))]
    T1YtmSeed = 1,
    T2LbTop15 = 2,
    T3YtmConsensus = 3,
    T4LbDoubtful = 4,
    T5YtmSingle = 5,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingSortKey {
    pub norm: String,
    pub tier: CandidateTier,
    pub intra_score: i32,
    pub audience: u64,
    pub name: String,
}

/// Pure deterministic sorter for `pending_candidates` (`T1..T5`, then intra-tier score, audience, name).
pub fn sort_pending_keys(items: &mut [PendingSortKey]) {
    items.sort_by(|a, b| {
        a.tier
            .cmp(&b.tier)
            .then_with(|| b.intra_score.cmp(&a.intra_score))
            .then_with(|| b.audience.cmp(&a.audience))
            .then_with(|| a.name.cmp(&b.name))
    });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CollectorCloseReason {
    TargetReached,
    Deadline,
    Exhausted,
}

impl CollectorCloseReason {
    pub fn as_str(self) -> &'static str {
        match self {
            CollectorCloseReason::TargetReached => "target_reached",
            CollectorCloseReason::Deadline => "deadline",
            CollectorCloseReason::Exhausted => "exhausted",
        }
    }
}

/// Pure stopping predicate returning the close reason (`target_reached | deadline | exhausted`)
/// or `None` to keep collecting. `verified_non_t4` never includes unvalidated T4 LB-only entries.
pub fn decide_collector_close(
    verified_non_t4: usize,
    probed_count: usize,
    empty_waves: usize,
    work_remaining: usize,
    elapsed: Duration,
) -> Option<CollectorCloseReason> {
    if verified_non_t4 >= POOL_COLLECT_TARGET {
        Some(CollectorCloseReason::TargetReached)
    } else if elapsed >= POOL_COLLECTOR_DEADLINE {
        Some(CollectorCloseReason::Deadline)
    } else if probed_count >= POOL_MAX_PROBED
        || empty_waves >= POOL_MAX_EMPTY_WAVES
        || work_remaining == 0
    {
        Some(CollectorCloseReason::Exhausted)
    } else {
        None
    }
}

/// Hub outlier guard: rejects mega-hubs (`audience > 3 * seed_audience`) when they are NOT
/// a strong own-genre match (`P` or `S_especifico`), protecting mid-sized seeds like Laura Pausini
/// or Linkin Park from global pop/rock hubs (Queen, The Beatles).
pub fn is_hub_outlier(
    artist_audience: Option<u64>,
    seed_audience: Option<u64>,
    strong_own_match: bool,
) -> bool {
    if strong_own_match {
        return false;
    }
    match (artist_audience, seed_audience) {
        (Some(a), Some(s)) if s >= 100_000 => a > s.saturating_mul(3),
        _ => false,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LbOnlyDecision {
    AdmitDirect,
    DeferValidateBackLink,
    Reject,
}

/// Pure strict admission rule for candidates discovered ONLY via ListenBrainz (absent from YTM):
/// - `P` or `S_especifico` on **REAL** (non-`promo`) seed own tags (never tail match) -> `AdmitDirect`.
/// - `Clash` or `Unknown` or hub outlier -> `Reject`.
/// - `S_generico` / tail match / `promo`-only match / `C` -> `DeferValidateBackLink` (T4: enters ONLY if YTM confirms `->A`).
pub fn evaluate_lb_only_admission(
    eval: ArtistGenreEval,
    artist_audience: Option<u64>,
    seed_audience: Option<u64>,
) -> LbOnlyDecision {
    if eval.style_fit == ArtistStyleFit::Clash || eval.style_fit == ArtistStyleFit::Unknown {
        return LbOnlyDecision::Reject;
    }
    if eval.is_strong_real_own_match() {
        return LbOnlyDecision::AdmitDirect;
    }
    if is_hub_outlier(artist_audience, seed_audience, false) {
        return LbOnlyDecision::Reject;
    }
    LbOnlyDecision::DeferValidateBackLink
}

/// Smooth single-viral-hit audience scaling (same unit: monthly audience scaled by internal catalog
/// dominance ratio, zero unit mixing between cumulative plays and monthly listeners):
/// - Applied ONLY when `audience > seed_audience` (never shrinks mid-size peers like Fonseca/Medrano
///   below the seed; still corrects mega-viral outliers like Fonsi 138M vs Pausini ~17M).
/// - Requires `>= 5` Top Songs with play counts; if fewer than 5, returns `audience` untouched.
/// - `dom = top1 / sum(top5)`
/// - `t = clamp((dom - 0.50) / 0.20, 0, 1)` (`<= 0.50` -> no correction; `>= 0.70` -> full scaling)
/// - `factor = 1 - t * (1 - max(median(top2..5) / top1, 0.25))`
/// - Returns `(corrected_audience, was_scaled)`.
pub fn correct_viral_audience(
    audience: Option<u64>,
    seed_audience: Option<u64>,
    top_songs: &[YtmTopSong],
) -> (Option<u64>, bool) {
    let Some(aud) = audience else {
        return (None, false);
    };
    if let Some(seed_aud) = seed_audience {
        if aud <= seed_aud {
            return (Some(aud), false);
        }
    }
    let mut plays: Vec<u64> = top_songs
        .iter()
        .take(5)
        .filter_map(|s| s.view_count.filter(|&v| v > 0))
        .collect();
    if plays.len() < 5 {
        return (Some(aud), false);
    }
    plays.sort_by(|a, b| b.cmp(a));
    let top1 = plays[0];
    let sum5: u64 = plays.iter().copied().sum();
    if top1 == 0 || sum5 == 0 {
        return (Some(aud), false);
    }
    let dom = top1 as f64 / sum5 as f64;
    let t = ((dom - 0.50) / 0.20).clamp(0.0, 1.0);
    if t <= 0.0 {
        return (Some(aud), false);
    }
    // Median of the remaining 4 tracks (indices 1..5, sorted descending)
    let median_rest = (plays[2] as f64 + plays[3] as f64) / 2.0;
    let floor_ratio = (median_rest / top1 as f64).clamp(0.25, 1.0);
    let factor = 1.0 - t * (1.0 - floor_ratio);
    let adjusted = ((aud as f64) * factor).round().max(1.0) as u64;
    (Some(adjusted), factor < 0.995)
}

/// Computes proportional Tier A / Tier B cutoff indices for any pool size `n`:
/// - For `n = 50`: exact `12 / 30 / 50`.
/// - For smaller pools (e.g. `n = 35`): scales proportionally (`8 / 21 / 35`) so Tier C stays alive.
pub fn proportional_tier_bounds(n: usize) -> (usize, usize) {
    if n == 0 {
        return (0, 0);
    }
    let a_end = ((n * 24 + 50) / 100).clamp(4, 12).min(n);
    let b_end = ((n * 60 + 50) / 100).clamp(a_end, 30).min(n);
    (a_end, b_end)
}

/// Final pool cutoff (`70 -> 50`) enforcing at most `max_unvalidated_lb_only` (10) unvalidated
/// LB-only artists while keeping all valid artists when fewer than `max_pool` were collected.
pub fn cut_final_pool(
    artists: &[PoolArtist],
    max_pool: usize,
    max_unvalidated_lb_only: usize,
) -> Vec<PoolArtist> {
    let ranked = rank_artists_agnostically(artists);
    let mut out = Vec::with_capacity(ranked.len().min(max_pool));
    let mut unvalidated_lb_count = 0usize;
    for art in ranked {
        if out.len() >= max_pool {
            break;
        }
        let counts_against_lb_quota = art.lb_only && !art.graph_meta.back_links_to_seed;
        if counts_against_lb_quota {
            if unvalidated_lb_count >= max_unvalidated_lb_only {
                continue;
            }
            unvalidated_lb_count += 1;
        }
        out.push(art);
    }
    out
}

/// Builds the validation priority order starting from the **cutoff zone** (ranks `#35..#60`),
/// followed by `#1..#34`, then any tail beyond `#60`, so limited validation time decides pool entry first.
pub fn build_cutoff_first_validation_order(ranked: &[PoolArtist]) -> Vec<usize> {
    let n = ranked.len();
    let mut order = Vec::with_capacity(n);
    let cut_start = 34.min(n);
    let cut_end = 60.min(n);
    for i in cut_start..cut_end {
        order.push(i);
    }
    for i in 0..cut_start {
        order.push(i);
    }
    for i in cut_end..n {
        order.push(i);
    }
    order
}

#[derive(Debug, Clone)]
struct PendingCandidate {
    artist: YtmRelatedArtist,
    mbid: Option<String>,
    lb_rank: Option<usize>,
    lb_total: usize,
    /// True if discovered ONLY from ListenBrainz so far (flips false if spotted in YTM neighbors).
    from_lb_only: bool,
    /// True if already checked on Wikidata and deferred to `T4LbDoubtful` awaiting `F -> A` YTM check.
    needs_t4_backlink: bool,
    /// True if discovered exclusively via E2 fallback expansion (requires >= 2 recommenders to pop).
    requires_consensus_min2: bool,
    /// Cached Wikidata genres + eval for deferred T4 candidates (avoids duplicate Wikidata lookup).
    cached_wd_genres: Option<Vec<String>>,
    cached_eval: Option<ArtistGenreEval>,
    discovery_count: u32,
    total_vote_weight: f32,
    max_single_vote: f32,
}

impl PendingCandidate {
    fn extra_consensus_weight(&self) -> f32 {
        (self.total_vote_weight - self.max_single_vote).max(0.0)
    }

    fn tier(&self) -> CandidateTier {
        if self.needs_t4_backlink {
            CandidateTier::T4LbDoubtful
        } else if self.from_lb_only {
            CandidateTier::T2LbTop15
        } else if self.discovery_count >= 2 {
            CandidateTier::T3YtmConsensus
        } else {
            CandidateTier::T5YtmSingle
        }
    }
}

#[derive(Debug, Clone)]
struct ArtistPoolState {
    seed_browse_id: String,
    seed_name: String,
    seed_norm: String,
    seed_audience: Option<u64>,
    tag_profile: StationTagProfile,
    created_at: Instant,
    artists: HashMap<String, PoolArtist>,
    /// Decoupled seed-anchored relation graph providing enrichment metadata (`+5 / +6 / +14 / +18`).
    seed_graph: SeedAnchoredGraph,
    /// Persistent queue of discovered neighbors awaiting Wikidata genre verification
    /// (never truncated/dropped across waves!).
    pending_candidates: HashMap<String, PendingCandidate>,
    rejected_norms: HashSet<String>,
    /// Bounded diagnostic log of `(artist_name, reason)` for dev-mode rejection visibility.
    rejected_log: Vec<(String, &'static str)>,
    probed_count: usize,
    empty_waves: usize,
    worker_running: bool,
    done: bool,
}

const PERSISTED_POOL_FILENAME: &str = "discover_pool.json";
const PERSISTED_POOL_MAX_BYTES: u64 = 2 * 1024 * 1024;
const PERSISTED_POOL_TTL_SECS: u64 = 7 * 24 * 3600;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedDiscoverPool {
    algo_version: String,
    pool_key: String,
    seed_browse_id: String,
    seed_name: String,
    seed_norm: String,
    seed_audience: Option<u64>,
    tag_profile: StationTagProfile,
    artists: Vec<PoolArtist>,
    rejected_count: usize,
    saved_at_unix: u64,
}

fn persistent_pool_path_slot() -> &'static OnceLock<PathBuf> {
    static SLOT: OnceLock<PathBuf> = OnceLock::new();
    &SLOT
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Registers the local `data/` directory for Discover pool persistence and hydrates any valid
/// saved 50-artist pool into RAM so reopening AmpEar resumes the same radio in 0ms without
/// recalculating `SeedAnchoredGraph`.
pub fn init_persistent_pool_dir(data_dir: &Path, perf: &PerfLogger) {
    let Ok(canon_data) = fs::canonicalize(data_dir) else {
        return;
    };
    let pool_path = canon_data.join(PERSISTED_POOL_FILENAME);
    let _ = persistent_pool_path_slot().set(pool_path.clone());
    let Ok(meta) = fs::symlink_metadata(&pool_path) else {
        return;
    };
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > PERSISTED_POOL_MAX_BYTES {
        return;
    }
    let Ok(raw) = fs::read_to_string(&pool_path) else {
        return;
    };
    let Ok(saved) = serde_json::from_str::<PersistedDiscoverPool>(&raw) else {
        return;
    };
    if saved.algo_version != ALGO_VERSION
        || saved.pool_key.is_empty()
        || saved.seed_browse_id.is_empty()
        || saved.artists.is_empty()
    {
        return;
    }
    let age_secs = now_unix_secs().saturating_sub(saved.saved_at_unix);
    if age_secs > PERSISTED_POOL_TTL_SECS {
        let _ = fs::remove_file(&pool_path);
        return;
    }

    let artist_count = saved.artists.len();
    let mut artist_map = HashMap::with_capacity(artist_count);
    for art in saved.artists {
        artist_map.insert(art.norm.clone(), art);
    }
    let mut rejected_norms = HashSet::new();
    for i in 0..saved.rejected_count.min(200) {
        rejected_norms.insert(format!("__persisted_rej_{}", i));
    }
    let state = ArtistPoolState {
        seed_browse_id: saved.seed_browse_id.clone(),
        seed_name: saved.seed_name.clone(),
        seed_norm: saved.seed_norm.clone(),
        seed_audience: saved.seed_audience,
        tag_profile: saved.tag_profile,
        created_at: Instant::now(),
        artists: artist_map,
        seed_graph: SeedAnchoredGraph::new(
            saved.seed_norm.clone(),
            saved.seed_browse_id.clone(),
            saved.seed_name.clone(),
        ),
        pending_candidates: HashMap::new(),
        rejected_norms,
        rejected_log: Vec::new(),
        probed_count: 0,
        empty_waves: 0,
        worker_running: false,
        done: true,
    };

    if let Ok(mut cache) = artist_pool_cache().lock() {
        cache.insert(saved.pool_key.clone(), state);
    }
    perf.log(
        "ytm.pool_restore",
        &format!(
            "seed={} artists={} age_s={}",
            saved.seed_name, artist_count, age_secs
        ),
    );
}

fn persist_discover_pool_to_disk(pool_key: &str, pool: &ArtistPoolState) {
    let Some(pool_path) = persistent_pool_path_slot().get() else {
        return;
    };
    if pool.artists.is_empty() || pool.seed_browse_id.is_empty() {
        return;
    }
    let payload = PersistedDiscoverPool {
        algo_version: ALGO_VERSION.to_string(),
        pool_key: pool_key.to_string(),
        seed_browse_id: pool.seed_browse_id.clone(),
        seed_name: pool.seed_name.clone(),
        seed_norm: pool.seed_norm.clone(),
        seed_audience: pool.seed_audience,
        tag_profile: pool.tag_profile.clone(),
        artists: pool.artists.values().cloned().collect(),
        rejected_count: pool.rejected_norms.len(),
        saved_at_unix: now_unix_secs(),
    };
    let Ok(bytes) = serde_json::to_vec(&payload) else {
        return;
    };
    let tmp_path = pool_path.with_extension("json.tmp");
    for p in [pool_path.as_path(), tmp_path.as_path()] {
        if let Ok(meta) = fs::symlink_metadata(p) {
            if meta.file_type().is_symlink() {
                return;
            }
        }
    }
    if fs::write(&tmp_path, &bytes).is_ok() {
        if fs::rename(&tmp_path, pool_path).is_err() {
            let _ = fs::remove_file(pool_path);
            let _ = fs::rename(&tmp_path, pool_path);
        }
    }
}

/// Clears the persisted `data/discover_pool.json` snapshot (e.g. when the user deletes the
/// Discover playlist or starts a completely new Discover station).
pub fn clear_persistent_discover_pool() {
    if let Some(pool_path) = persistent_pool_path_slot().get() {
        if let Ok(meta) = fs::symlink_metadata(pool_path) {
            if meta.file_type().is_symlink() {
                return;
            }
        }
        let _ = fs::remove_file(pool_path);
    }
}

fn find_hydrated_pool_seed_identity(seed_title: &str, seed_artist: &str) -> Option<(String, String)> {
    let cand = crate::musicbrainz::extract_quick_artist_candidate(seed_title, seed_artist)
        .or_else(|| crate::musicbrainz::clean_channel_artist(seed_artist))?;
    let cand_norm = normalize_artist_cmp(&cand);
    if cand_norm.is_empty() {
        return None;
    }
    let cache = artist_pool_cache().lock().ok()?;
    for pool in cache.values() {
        if pool.done && !pool.seed_browse_id.is_empty() && pool.seed_norm == cand_norm {
            return Some((pool.seed_name.clone(), pool.seed_browse_id.clone()));
        }
    }
    None
}

impl ArtistPoolState {
    fn record_rejection(&mut self, norm: String, name: &str, reason: &'static str) {
        if self.rejected_norms.insert(norm) && self.rejected_log.len() < 60 {
            self.rejected_log.push((name.to_string(), reason));
        }
    }
}

fn artist_pool_cache() -> &'static Mutex<HashMap<String, ArtistPoolState>> {
    static CACHE: OnceLock<Mutex<HashMap<String, ArtistPoolState>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn active_pool_generation() -> &'static AtomicU64 {
    static GEN: AtomicU64 = AtomicU64::new(0);
    &GEN
}

fn active_pool_key_slot() -> &'static Mutex<String> {
    static SLOT: OnceLock<Mutex<String>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(String::new()))
}

/// Cache key for the per-seed artist pool: `(ALGO_VERSION, seed_browse_id, manual_tags)`.
/// Intentionally excludes transient auto UI `active_tags` (which refine asynchronously via
/// `tags.nourish` while the background pool collector is already running) so a completed 50-artist
/// pool is never invalidated or rebuilt twice for the same seed!
fn make_pool_key(seed_browse_id: &str, _active_tags: &[String], manual_tags: &[String]) -> String {
    let mut tags: Vec<String> = manual_tags
        .iter()
        .map(|t| t.trim().to_lowercase())
        .filter(|t| !t.is_empty())
        .collect();
    tags.sort();
    tags.dedup();
    format!("{}||{}||{}", ALGO_VERSION, seed_browse_id, tags.join(","))
}

/// Activates `pool_key` as the sole active Discover station so any previous seed's background
/// collector exits cleanly on its next wave check.
fn activate_pool_key(pool_key: &str) -> u64 {
    if let Ok(mut current) = active_pool_key_slot().lock() {
        if current.as_str() != pool_key {
            *current = pool_key.to_string();
            return active_pool_generation().fetch_add(1, Ordering::SeqCst) + 1;
        }
    }
    active_pool_generation().load(Ordering::SeqCst)
}

/// Strictly monotonic smooth logarithmic audience score (`0..=50`):
/// - Never inverts real audience order (`140M > 50M > 15M > 8M > 3M > 1M > 200k > 50k > 20k`).
/// - Keeps small bands (`50k` -> `8`, `1.2M` -> `25`) clearly below multi-million pillars
///   (`13.5M` -> `38`, `50M` -> `44`), while capping mega-outliers (`>= 160M` -> `50`).
pub fn smooth_audience_score(audience: Option<u64>) -> i32 {
    match audience {
        None => 12,
        Some(n) if n < 100 => 0,
        Some(n) => {
            let log_val = (n as f64).log10();
            (((log_val - 4.0).clamp(0.0, 4.2)) * 12.0).round() as i32
        }
    }
}

/// Weight of a recommending artist's vote when building peer consensus:
/// `Primary` / specific-subgenre & seed-anchored peers carry full weight (`0.9..=1.25`),
/// while fringe `Compatible` / `Unknown` peers carry minimal weight (`0.10..=0.25`).
pub fn recommender_vote_weight(src: &PoolArtist) -> f32 {
    let style_w = match src.style_fit {
        ArtistStyleFit::Primary => 1.0,
        ArtistStyleFit::Secondary if src.specific_tag_count >= 1 => 0.9,
        ArtistStyleFit::Secondary => 0.55,
        ArtistStyleFit::Compatible => 0.25,
        ArtistStyleFit::Unknown | ArtistStyleFit::Clash => 0.10,
    };
    let graph_mult = if src.graph_meta.mutual_with_seed {
        1.25
    } else if src.graph_meta.back_links_to_seed || src.graph_meta.direct_from_seed {
        1.10
    } else {
        1.0
    };
    style_w * graph_mult
}

/// Diminishing-returns weighted peer consensus score (`0..=12`) from unique recommending peers:
/// avoids echo chambers both from raw volume and from fringe `Compatible` clusters.
pub fn smooth_weighted_consensus_score(consensus_weight: f32) -> i32 {
    if consensus_weight <= 0.05 {
        return 0;
    }
    let val = (12.0 * ((1.0 + consensus_weight as f64).ln() / 6.0_f64.ln())).round() as i32;
    val.clamp(0, 12)
}

/// Counts how many distinct **specific** (non-umbrella, non-decade) active/manual tags of the
/// station match the artist's verified Wikidata genres (e.g. `alternative metal` + `nu metal` = 2,
/// or `pop latino` + `balada` = 2; broad tags like `rock` / `pop` / `alternative rock` are 0).
/// For sprawling Wikidata lists (`>= 5` genres, e.g. RHCP with 8), only the artist's core top-3
/// genres count so marginal tail tags don't inflate specific-subgenre matches.
#[cfg(test)]
fn count_specific_station_tag_matches(
    artist_genres: &[String],
    active_tags: &[String],
    manual_tags: &[String],
) -> u8 {
    if artist_genres.is_empty() {
        return 0;
    }
    let mut specific_station: Vec<String> = active_tags
        .iter()
        .chain(manual_tags.iter())
        .map(|t| t.trim().to_lowercase())
        .filter(|t| {
            t.chars().count() >= 2
                && !matches!(
                    t.as_str(),
                    "50s" | "60s" | "70s" | "80s" | "90s" | "2000s" | "2010s" | "2020s"
                        | "alternative rock"
                        | "indie rock"
                )
                && !DiscoverRanker::is_umbrella_genre(t)
        })
        .collect();
    specific_station.sort();
    specific_station.dedup();
    if specific_station.is_empty() {
        return 0;
    }
    let core_genres: &[String] = if artist_genres.len() >= 5 {
        &artist_genres[..3]
    } else {
        artist_genres
    };
    let matches = specific_station
        .iter()
        .filter(|st| core_genres.iter().any(|g| g.trim().eq_ignore_ascii_case(st)))
        .count();
    matches.min(u8::MAX as usize) as u8
}

/// Priority score for draining `pending_candidates` before Wikidata verification:
/// combines the honest smooth audience scale, diminishing-returns weighted consensus, and
/// ListenBrainz rank priority so both YTM icons and Top ListenBrainz matches verify early.
pub fn pending_candidate_priority(
    audience: Option<u64>,
    consensus_weight: f32,
    lb_rank: Option<usize>,
    lb_total: usize,
) -> i32 {
    let lb_pts = lb_rank
        .map(|r| crate::listenbrainz::listenbrainz_signal_points(r, lb_total))
        .unwrap_or(0);
    smooth_audience_score(audience) + smooth_weighted_consensus_score(consensus_weight) + lb_pts * 2
}

/// Component-by-component breakdown of `agnostic_artist_score` for transparent diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgnosticScoreBreakdown {
    pub genre_pts: i32,
    pub audience_pts: i32,
    pub consensus_pts: i32,
    pub seed_link_pts: i32,
    pub total: i32,
    /// True when `foreign_specific_ratio > 0.5` with zero relation evidence demoted `genre_pts` to 42.
    pub foreign_demoted: bool,
    /// True when a proven unlinked (`~Ax`, no LB, `c == 0`) artist was capped from `> 72g` down to `72g`.
    pub unlinked_capped: bool,
}

/// Pure Agnostic Artist Ranker score breakdown: evaluates an artist strictly on its own musical
/// metadata:
/// - `base_genre_pts` from own vs implicit-umbrella vs neighborhood/bridge tags
/// - Missing Wikidata (`U`) floor ONLY for direct seed neighbors: `A<->` -> `72g`, `A->` -> `64g`,
///   and dual-source (`2 of {YTM edge, LB, c >= 7}`) -> `88g`; unanchored `U` stays `16g`.
/// - Foreign-genre demotion: if `foreign_specific_ratio > 0.5` AND zero relation evidence
///   (no YTM edge with A, no LB, `c < 7`) -> `min(g, 42)`
/// - Unlinked ceiling: if proven `~Ax` AND no LB AND `c == 0` -> `min(g, 72)`
/// - Dual-source "2 of 3" promotion (`A<->` or >= 2 of `{YTM edge with A, LB, c >= 9}`): promotes
///   `C` / tail `S` (`g < 88`) to `88g` (NEVER unanchored `Unknown` or `Clash`)
/// - Smooth audience `0..=50`, weighted consensus `0..=12`, shared-cap seed link `0..=30`.
pub fn agnostic_artist_breakdown(artist: &PoolArtist) -> AgnosticScoreBreakdown {
    let audience_pts = smooth_audience_score(artist.audience);
    let consensus_pts = smooth_weighted_consensus_score(artist.consensus_weight);
    let is_direct_seed_neighbor = artist.in_ytm_seed || artist.graph_meta.direct_from_seed;
    let has_ytm_seed_bond = is_direct_seed_neighbor || artist.graph_meta.back_links_to_seed;
    let has_lb = artist.lb_rank.is_some();
    let has_high_consensus_promote = consensus_pts >= 9;
    let has_consensus_shield = consensus_pts >= 7;
    let promotion_sources =
        (has_ytm_seed_bond as u8) + (has_lb as u8) + (has_high_consensus_promote as u8);
    let u_promotion_sources =
        (has_ytm_seed_bond as u8) + (has_lb as u8) + (has_consensus_shield as u8);
    let has_demotion_shield = has_ytm_seed_bond || has_lb || has_consensus_shield;
    let has_strong_promotion_evidence =
        artist.graph_meta.mutual_with_seed || promotion_sources >= 2;

    let mut genre_pts = artist.base_genre_pts;
    // Neutral floor for missing Wikidata P136 (`U`) ONLY on direct YTM seed neighbors
    if artist.style_fit == ArtistStyleFit::Unknown && is_direct_seed_neighbor {
        genre_pts = if artist.graph_meta.mutual_with_seed {
            72
        } else {
            64
        };
    }

    let mut foreign_demoted = false;
    // Foreign-majority demotion: artists whose specific genres are >50% outside the seed's families
    // with ZERO relation evidence (no YTM edge, no LB, c < 7) drop to Compatible (42g).
    if artist.foreign_specific_ratio > 0.5 && !has_demotion_shield && genre_pts > 42 {
        genre_pts = 42;
        foreign_demoted = true;
    }

    // Proven unlinked ceiling: if confirmed `~Ax`, absent from LB, and zero peer consensus (`c == 0`),
    // genre label alone caps at `72g` so unanchored level-2 acts don't outrank direct seed neighbors.
    let is_proven_no_edge =
        artist.graph_meta.status == NodeStatus::NoDirectEdge && !has_ytm_seed_bond;
    let mut unlinked_capped = false;
    if is_proven_no_edge && !has_lb && consensus_pts == 0 && genre_pts > 72 {
        genre_pts = 72;
        unlinked_capped = true;
    }

    // Dual-source promotion to 88g:
    // - `Compatible | Secondary` (< 88g): `A<->` or >= 2 of `{YTM edge, LB, c >= 9}`
    // - Direct seed-neighbor `Unknown` (< 88g): >= 2 of `{YTM edge, LB, c >= 7}`
    // - NEVER on unanchored `Unknown` or `Clash`!
    let eligible_for_promotion = matches!(
        artist.style_fit,
        ArtistStyleFit::Compatible | ArtistStyleFit::Secondary
    ) && genre_pts < 88;
    if eligible_for_promotion && has_strong_promotion_evidence {
        genre_pts = 88;
    } else if artist.style_fit == ArtistStyleFit::Unknown
        && is_direct_seed_neighbor
        && u_promotion_sources >= 2
        && genre_pts < 88
    {
        genre_pts = 88;
    }

    let s_ytm = (if artist.in_global_intersection { 4 } else { 0 })
        + artist.graph_meta.bonus_score();
    let lb_pts = artist
        .lb_rank
        .map(|r| crate::listenbrainz::listenbrainz_signal_points(r, artist.lb_total))
        .unwrap_or(0);
    let cross_source_bonus = if has_lb && has_ytm_seed_bond { 4 } else { 0 };
    let seed_link_pts = (s_ytm + lb_pts + cross_source_bonus).min(30);
    let total = genre_pts + audience_pts + consensus_pts + seed_link_pts;
    AgnosticScoreBreakdown {
        genre_pts,
        audience_pts,
        consensus_pts,
        seed_link_pts,
        total,
        foreign_demoted,
        unlinked_capped,
    }
}

pub fn agnostic_artist_score(artist: &PoolArtist) -> i32 {
    agnostic_artist_breakdown(artist).total
}

fn related_to_graph_neighbors(related: &[YtmRelatedArtist]) -> Vec<GraphNeighbor> {
    related
        .iter()
        .filter_map(|ra| {
            let key = normalize_artist_cmp(&ra.name);
            if key.len() < 2 {
                return None;
            }
            Some(GraphNeighbor {
                key,
                browse_id: ra.browse_id.clone(),
                name: ra.name.clone(),
            })
        })
        .collect()
}

/// Pure Agnostic Artist Ranker: sorts a slice of pool artists strictly by metadata score,
/// audience, and peer consensus (never by discovery depth or alphabetical order ahead of audience).
pub fn rank_artists_agnostically(artists: &[PoolArtist]) -> Vec<PoolArtist> {
    let mut ranked: Vec<PoolArtist> = artists
        .iter()
        .filter(|a| a.style_fit != ArtistStyleFit::Clash)
        .cloned()
        .collect();
    ranked.sort_by(|a, b| {
        agnostic_artist_score(b)
            .cmp(&agnostic_artist_score(a))
            .then_with(|| b.audience.unwrap_or(0).cmp(&a.audience.unwrap_or(0)))
            .then_with(|| b.discovery_count.cmp(&a.discovery_count))
            .then_with(|| a.name.cmp(&b.name))
    });
    ranked
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RadioTier {
    /// Top 1–12 genre pillars (~60% of tracks)
    A,
    /// Ranks 13–30 solid genre artists (~30% of tracks)
    B,
    /// Ranks 31–50 discovery gems (~10% of tracks)
    C,
    /// Safety backup slot (used only if DiscoverRanker filters a primary hit)
    Backup,
}

impl RadioTier {
    fn label(self) -> &'static str {
        match self {
            RadioTier::A => "A",
            RadioTier::B => "B",
            RadioTier::C => "C",
            RadioTier::Backup => "Bk",
        }
    }
}

/// Fast zero-dependency PRNG (`xorshift64*`) for weighted radio sampling.
fn next_rng_u64(state: &mut u64) -> u64 {
    let mut x = if *state == 0 {
        0x9e37_79b9_7f4a_7c15
    } else {
        *state
    };
    x ^= x >> 12;
    x ^= x << 25;
    x ^= x >> 27;
    *state = x;
    x.wrapping_mul(0x2545_f491_4f6c_dd1d)
}

fn make_radio_rng_seed(seed_video_id: &str, playlist_len: usize) -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x517c_c1b7_2722_0a95);
    let mut h: u64 = nanos ^ ((playlist_len as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15));
    for b in seed_video_id.as_bytes() {
        h = h.rotate_left(7) ^ (*b as u64);
        h = h.wrapping_mul(0x1000_0000_01b3);
    }
    if h == 0 {
        0x9e37_79b9_7f4a_7c15
    } else {
        h
    }
}

/// Intrinsic radio eligibility gate applied **before** rank indexing so unanchored fringe noise
/// gets exact `weight = 0` regardless of rank position, without ever inflating small tail buckets:
/// - Excludes `foreign_demoted` (`P->C(ajena)` / `S->C(ajena)`), `Clash`, unanchored `Compatible`
///   (no YTM seed edge and no ListenBrainz), and unanchored `Unknown` (no YTM seed edge).
/// - Keeps all `Primary`, `Secondary` (including same-family umbrella `pop=own` like Chayanne,
///   Bisbal, Ubago, La Oreja de Van Gogh), and any YTM/LB-anchored artist.
/// - Safe when ListenBrainz is down (never requires LB; only uses it as optional positive rescue).
pub fn is_radio_eligible_artist(artist: &PoolArtist) -> bool {
    let bd = agnostic_artist_breakdown(artist);
    if bd.foreign_demoted {
        return false;
    }
    let has_ytm_edge = artist.in_ytm_seed
        || artist.graph_meta.direct_from_seed
        || artist.graph_meta.back_links_to_seed;
    let has_lb = artist.lb_rank.is_some();
    match artist.style_fit {
        ArtistStyleFit::Primary | ArtistStyleFit::Secondary => true,
        ArtistStyleFit::Compatible => has_ytm_edge || has_lb,
        ArtistStyleFit::Unknown => has_ytm_edge,
        ArtistStyleFit::Clash => false,
    }
}

/// Smooth, strictly monotonic exponential rank weight with a 30-track sliding repetition window:
/// `w(i) = exp(-i / max(8.0, 0.30 * N)) / (1 + 0.5 * played_last_30)`
/// - Eliminates hard boundary cliffs (`#8/#9`, `#12/#13`) and small-tail inflation.
/// - Scales smoothly across `N = 50` (~57% Top 12 / ~33% mid / ~10% tail), `N = 32` (~58% Top 8),
///   and `N = 15` (`tau = 8.0` floor -> ~46% Top 4, preventing small-pool over-concentration).
pub fn smooth_rank_weight(rank_idx: usize, eligible_len: usize, played_last_30: usize) -> f64 {
    let tau = (0.30 * (eligible_len.max(1) as f64)).max(8.0);
    let base = (-(rank_idx as f64) / tau).exp();
    base / (1.0 + 0.5 * (played_last_30 as f64))
}

/// Adaptive recency cooldown (`min(5, N / 3)`) so tiny pools (`N < 15`) never exhaust all fresh
/// artists while normal pools (`N >= 15`) keep a full 5-track non-repetition window.
pub fn adaptive_radio_cooldown(eligible_len: usize) -> usize {
    (eligible_len / 3).min(5)
}

fn artist_sampling_weight(artist: &PoolArtist, played_count: usize) -> u64 {
    // Used by fast-start `select_safe_quick_bands` while the pool is still warming up.
    let base = (agnostic_artist_score(artist).max(20) as u64).saturating_sub(15);
    let scaled = base.saturating_mul(10);
    let denom = 1u64.saturating_add((played_count as u64).saturating_mul(2));
    (scaled / denom).max(1)
}

fn weighted_pick_from_indices(
    indices: &[usize],
    ranked: &[PoolArtist],
    played_counts: &HashMap<String, usize>,
    recent_norms: &HashSet<String>,
    already_picked: &HashSet<String>,
    rng: &mut u64,
) -> Option<usize> {
    let fresh_pool: Vec<usize> = indices
        .iter()
        .copied()
        .filter(|&i| {
            let norm = &ranked[i].norm;
            !already_picked.contains(norm) && !recent_norms.contains(norm)
        })
        .collect();
    let pool = if !fresh_pool.is_empty() {
        fresh_pool
    } else {
        indices
            .iter()
            .copied()
            .filter(|&i| !already_picked.contains(&ranked[i].norm))
            .collect()
    };
    if pool.is_empty() {
        return None;
    }
    let weights: Vec<u64> = pool
        .iter()
        .map(|&i| {
            let played = played_counts.get(&ranked[i].norm).copied().unwrap_or(0);
            artist_sampling_weight(&ranked[i], played)
        })
        .collect();
    let total: u64 = weights.iter().sum();
    if total == 0 {
        return Some(pool[0]);
    }
    let mut roll = next_rng_u64(rng) % total;
    for (idx, &w) in weights.iter().enumerate() {
        if roll < w {
            return Some(pool[idx]);
        }
        roll -= w;
    }
    pool.last().copied()
}

/// Smooth Exponential Radio Selector (replaces hard 60/30/10 bucket steps):
/// - Filters `ranked` through `is_radio_eligible_artist` (falling back to all `ranked` only if
///   fewer than 4 artists pass) while preserving the exact frozen Agnostic Artist Ranking order.
/// - Samples `4` primary unique artists (`3` if the seed takes 1 slot) + `2` safety backups
///   without replacement using `smooth_rank_weight(elig_idx, eligible.len(), played_last_30)`.
/// - Respects the recent cooldown (`recent_norms`) and relaxes it only if all remaining eligible
///   artists are currently on cooldown.
pub fn select_weighted_tier_bands(
    ranked: &[PoolArtist],
    played_counts: &HashMap<String, usize>,
    recent_norms: &HashSet<String>,
    seed_takes_tier_a_slot: bool,
    rng: &mut u64,
) -> Vec<(PoolArtist, RadioTier)> {
    if ranked.is_empty() {
        return Vec::new();
    }
    let mut eligible: Vec<usize> = (0..ranked.len())
        .filter(|&i| is_radio_eligible_artist(&ranked[i]))
        .collect();
    if eligible.len() < 4 {
        eligible = (0..ranked.len()).collect();
    }
    let eligible_len = eligible.len();
    let (a_end, b_end) = proportional_tier_bounds(ranked.len());

    let primary_slots = if seed_takes_tier_a_slot { 3 } else { 4 };
    let total_slots = (primary_slots + 2).min(eligible_len);
    let mut picked: Vec<(PoolArtist, RadioTier)> = Vec::with_capacity(total_slots);
    let mut picked_norms: HashSet<String> = HashSet::new();

    for slot_pos in 0..total_slots {
        let fresh: Vec<(usize, usize)> = eligible
            .iter()
            .enumerate()
            .filter(|(_, &orig_idx)| {
                let norm = &ranked[orig_idx].norm;
                !picked_norms.contains(norm) && !recent_norms.contains(norm)
            })
            .map(|(elig_pos, &orig_idx)| (elig_pos, orig_idx))
            .collect();
        let pool: Vec<(usize, usize)> = if !fresh.is_empty() {
            fresh
        } else {
            eligible
                .iter()
                .enumerate()
                .filter(|(_, &orig_idx)| !picked_norms.contains(&ranked[orig_idx].norm))
                .map(|(elig_pos, &orig_idx)| (elig_pos, orig_idx))
                .collect()
        };
        if pool.is_empty() {
            break;
        }
        let weights: Vec<f64> = pool
            .iter()
            .map(|&(elig_pos, orig_idx)| {
                let played = played_counts.get(&ranked[orig_idx].norm).copied().unwrap_or(0);
                smooth_rank_weight(elig_pos, eligible_len, played)
            })
            .collect();
        let total_w: f64 = weights.iter().sum();
        let chosen_orig = if total_w <= 0.0 || !total_w.is_finite() {
            pool[0].1
        } else {
            let u = ((next_rng_u64(rng) >> 11) as f64) / ((1u64 << 53) as f64);
            let mut target = u * total_w;
            let mut selected = pool.last().unwrap().1;
            for (k, &w) in weights.iter().enumerate() {
                if target < w {
                    selected = pool[k].1;
                    break;
                }
                target -= w;
            }
            selected
        };

        let artist = ranked[chosen_orig].clone();
        picked_norms.insert(artist.norm.clone());
        let tier = if slot_pos >= primary_slots {
            RadioTier::Backup
        } else if chosen_orig < a_end {
            RadioTier::A
        } else if chosen_orig < b_end {
            RadioTier::B
        } else {
            RadioTier::C
        };
        picked.push((artist, tier));
    }

    picked
}

/// Picks a hit from the artist's **Top 5 remaining fresh Top Songs** with gentle popularity
/// weights `[5, 4, 3, 2, 1]`, keeping every pick a recognized hit while making each radio
/// session feel fresh instead of repeating song #1 every time.
pub fn pick_weighted_fresh_song<'a>(
    fresh_songs: &[&'a YtmTopSong],
    rng: &mut u64,
) -> Option<(usize, &'a YtmTopSong)> {
    const WEIGHTS: [u64; 5] = [5, 4, 3, 2, 1];
    let window = fresh_songs.len().min(WEIGHTS.len());
    if window == 0 {
        return None;
    }
    let total: u64 = WEIGHTS[..window].iter().sum();
    let mut roll = next_rng_u64(rng) % total;
    for i in 0..window {
        if roll < WEIGHTS[i] {
            return Some((i, fresh_songs[i]));
        }
        roll -= WEIGHTS[i];
    }
    Some((0, fresh_songs[0]))
}

/// Smart catalog-wide song selector combining:
/// 1. **Alt-version demotion** (`DiscoverRanker::has_alt_version_marker`, disabled if the seed
///    itself is an alt version): scans the full loaded catalog (Top 10 / up to 45 songs) before
///    ever settling for acoustic/live/remix/solo-cut tracks.
/// 2. **External-collaborator demotion**: if a song credits a co-artist NOT in the active station
///    pool (and not the seed), it is moved behind clean studio songs whenever `>= 3` clean songs
///    exist (e.g. *Despacito ft. Daddy Yankee* in a ballad station), while preserving in-pool
///    duets (*Sanz ft. Alborán*) and solo anthems (*The Reason*).
/// Returns `(original_index_in_fresh_songs, chosen_song)`.
pub fn pick_weighted_fresh_song_filtered<'a>(
    fresh_songs: &[&'a YtmTopSong],
    primary_artist_name: &str,
    allowed_artist_norms: &HashSet<String>,
    seed_wants_alt: bool,
    rng: &mut u64,
) -> Option<(usize, &'a YtmTopSong)> {
    if fresh_songs.is_empty() {
        return None;
    }
    let mut clean: Vec<(usize, &'a YtmTopSong)> = Vec::new();
    let mut ext_collab: Vec<(usize, &'a YtmTopSong)> = Vec::new();
    let mut alt: Vec<(usize, &'a YtmTopSong)> = Vec::new();

    for (orig_idx, &song) in fresh_songs.iter().enumerate() {
        let is_alt = !seed_wants_alt && DiscoverRanker::has_alt_version_marker(&song.title);
        if is_alt {
            alt.push((orig_idx, song));
            continue;
        }
        if is_external_collaboration(song, primary_artist_name, allowed_artist_norms) {
            ext_collab.push((orig_idx, song));
        } else {
            clean.push((orig_idx, song));
        }
    }

    let prioritized: Vec<(usize, &'a YtmTopSong)> = if clean.len() >= 3 {
        clean
    } else if !clean.is_empty() || !ext_collab.is_empty() {
        let mut combined = clean;
        combined.extend(ext_collab);
        combined
    } else {
        alt
    };

    let refs: Vec<&'a YtmTopSong> = prioritized.iter().map(|(_, s)| *s).collect();
    let (picked_local_idx, song) = pick_weighted_fresh_song(&refs, rng)?;
    let orig_idx = prioritized[picked_local_idx].0;
    Some((orig_idx, song))
}

/// Fast-start safe artist selector used ONLY while the background 50-artist pool is still
/// warming up (`!(pool.done && !pool.worker_running)`).
/// Restricts the quick track `#2` to direct seed neighbors (`A->` / `A<->`) with `P` or specific
/// `S` genre match (`base_genre_pts >= 96`) and `audience <= seed_audience` (excluding uncorrected
/// viral giants like Fonsi 137M before viral scaling runs), with gentle fallbacks for sparse seeds.
pub fn select_safe_quick_bands(
    ranked: &[PoolArtist],
    seed_audience: Option<u64>,
    played_counts: &HashMap<String, usize>,
    recent_norms: &HashSet<String>,
    rng: &mut u64,
) -> Vec<(PoolArtist, RadioTier)> {
    let within_seed_aud = |a: &PoolArtist| -> bool {
        match (a.audience, seed_audience) {
            (Some(aud), Some(s)) if s > 0 => aud <= s,
            _ => true,
        }
    };

    // Tier 1 (strict): direct neighbor + P/S specific + audience <= seed_audience
    let mut candidates: Vec<usize> = ranked
        .iter()
        .enumerate()
        .filter(|(_, a)| {
            (a.in_ytm_seed || a.graph_meta.direct_from_seed)
                && a.base_genre_pts >= 96
                && within_seed_aud(a)
        })
        .map(|(i, _)| i)
        .collect();

    // Tier 2 (sparse-seed fallback): P/S specific + audience <= seed_audience (any edge)
    if candidates.is_empty() {
        candidates = ranked
            .iter()
            .enumerate()
            .filter(|(_, a)| a.base_genre_pts >= 96 && within_seed_aud(a))
            .map(|(i, _)| i)
            .collect();
    }

    // Tier 3 (fallback): umbrella/same-family >= 72 + audience <= seed_audience
    if candidates.is_empty() {
        candidates = ranked
            .iter()
            .enumerate()
            .filter(|(_, a)| a.base_genre_pts >= 72 && within_seed_aud(a))
            .map(|(i, _)| i)
            .collect();
    }

    // Tier 4 (last resort): top 6 of ranked pool
    if candidates.is_empty() {
        candidates = (0..ranked.len().min(6)).collect();
    }

    let mut picked: Vec<(PoolArtist, RadioTier)> = Vec::with_capacity(2);
    let mut picked_norms: HashSet<String> = HashSet::new();
    for slot in 0..2 {
        if let Some(idx) = weighted_pick_from_indices(
            &candidates,
            ranked,
            played_counts,
            recent_norms,
            &picked_norms,
            rng,
        ) {
            let art = ranked[idx].clone();
            picked_norms.insert(art.norm.clone());
            let tier = if slot == 0 {
                RadioTier::A
            } else {
                RadioTier::Backup
            };
            picked.push((art, tier));
        }
    }
    picked
}

/// Zero-HTTP in-memory readiness check: returns `true` when the active seed's artist radio pool
/// has finished background collection + `graph_validated` (or when no pool exists / expired, so
/// callers never hang waiting).
pub fn is_artist_pool_ready(
    seed_title: Option<&str>,
    seed_artist: Option<&str>,
    active_tags: &[String],
    manual_tags: &[String],
) -> bool {
    let s_title = seed_title.unwrap_or("");
    let s_artist = seed_artist.unwrap_or("");
    let Some(ytm_id) = get_cached_ytm_seed_identity(s_title, s_artist) else {
        return true;
    };
    let pool_key = make_pool_key(&ytm_id.browse_id, active_tags, manual_tags);
    let Ok(cache) = artist_pool_cache().lock() else {
        return true;
    };
    match cache.get(&pool_key) {
        Some(pool) => pool.done && !pool.worker_running,
        None => true,
    }
}

/// Pure stopping-condition predicate for the background artist collector.
#[cfg(test)]
pub fn should_stop_pool_collector(
    accepted_count: usize,
    probed_count: usize,
    empty_waves: usize,
    unexpanded_count: usize,
) -> bool {
    accepted_count >= POOL_TARGET_ACCEPTED
        || probed_count >= POOL_MAX_PROBED
        || empty_waves >= POOL_MAX_EMPTY_WAVES
        || unexpanded_count == 0
}

fn format_compact_audience(aud: Option<u64>) -> String {
    match aud {
        None => "?".to_string(),
        Some(n) if n >= 1_000_000_000 => format!("{:.1}B", n as f64 / 1_000_000_000.0),
        Some(n) if n >= 1_000_000 => format!("{:.1}M", n as f64 / 1_000_000.0),
        Some(n) if n >= 1_000 => format!("{}K", n / 1_000),
        Some(n) => n.to_string(),
    }
}

fn style_fit_short(fit: ArtistStyleFit) -> &'static str {
    match fit {
        ArtistStyleFit::Primary => "P",
        ArtistStyleFit::Secondary => "S",
        ArtistStyleFit::Compatible => "C",
        ArtistStyleFit::Unknown => "U",
        ArtistStyleFit::Clash => "X",
    }
}

fn artist_link_badge(artist: &PoolArtist) -> String {
    let graph_badge = artist.graph_meta.short_badge();
    match (graph_badge.is_empty(), artist.lb_rank.is_some()) {
        (false, true) => format!("{}+LB", graph_badge),
        (true, true) => "LB".to_string(),
        (false, false) => graph_badge.to_string(),
        (true, false) => String::new(),
    }
}

/// Logs the complete live Agnostic Ranking in <= 500-char chunks (matching `PerfLogger`'s
fn format_style_fit_label(fit: ArtistStyleFit, bd: AgnosticScoreBreakdown) -> String {
    if bd.foreign_demoted {
        format!("{}->C(ajena)", style_fit_short(fit))
    } else if bd.unlinked_capped {
        format!("{}->72(~Ax)", style_fit_short(fit))
    } else {
        style_fit_short(fit).to_string()
    }
}

/// Diagnostic metric measuring how well the seed's genre profile explains its own direct YTM
/// level-1 neighbors (`|A-> with base_genre_pts >= 96| / |A->|`). Logged in dev only.
pub fn compute_profile_coverage(artists: &[PoolArtist]) -> (usize, usize, f32) {
    let mut total = 0usize;
    let mut covered = 0usize;
    for a in artists {
        if a.in_ytm_seed || a.graph_meta.direct_from_seed {
            total += 1;
            if a.base_genre_pts >= 96 {
                covered += 1;
            }
        }
    }
    let ratio = if total > 0 {
        covered as f32 / total as f32
    } else {
        0.0
    };
    (covered, total, ratio)
}

/// Logs the live ranked pool snapshot in dev mode (`perf.log_dev`, chunked so lines stay under
/// per-line cap) so we can inspect every position as the pool mutates and reorders.
fn log_live_pool_ranking(
    perf: &PerfLogger,
    seed_name: &str,
    stage: &str,
    extra_meta: &str,
    artists: &[PoolArtist],
) {
    let ranked = rank_artists_agnostically(artists);
    perf.log_dev(
        "ytm.pool_rank",
        &format!(
            "seed={} stage={} count={}/{} {}",
            seed_name,
            stage,
            ranked.len(),
            POOL_TARGET_ACCEPTED,
            extra_meta
        ),
    );
    for (chunk_idx, chunk) in ranked.chunks(8).enumerate() {
        let start = chunk_idx * 8 + 1;
        let end = start + chunk.len() - 1;
        let row: Vec<String> = chunk
            .iter()
            .enumerate()
            .map(|(i, a)| {
                let bd = agnostic_artist_breakdown(a);
                let badge = artist_link_badge(a);
                let badge_suffix = if badge.is_empty() {
                    String::new()
                } else {
                    format!(", {}", badge)
                };
                format!(
                    "{}.{}({}[{}g+{}a+{}c+{}s], {}, {}{})",
                    start + i,
                    a.name,
                    bd.total,
                    bd.genre_pts,
                    bd.audience_pts,
                    bd.consensus_pts,
                    bd.seed_link_pts,
                    format_compact_audience(a.audience),
                    format_style_fit_label(a.style_fit, bd),
                    badge_suffix
                )
            })
            .collect();
        perf.log_dev("ytm.pool_rank", &format!("#{}-{}: {}", start, end, row.join(" | ")));
    }
}

fn log_rejected_summary(perf: &PerfLogger, seed_name: &str, stage: &str, rejected: &[(String, &'static str)]) {
    if rejected.is_empty() {
        return;
    }
    for (chunk_idx, chunk) in rejected.chunks(10).enumerate() {
        let start = chunk_idx * 10 + 1;
        let end = start + chunk.len() - 1;
        let items: Vec<String> = chunk
            .iter()
            .map(|(name, reason)| format!("{}({})", name, reason))
            .collect();
        perf.log_dev(
            "ytm.pool_rejected",
            &format!(
                "seed={} stage={} #{}-{}/{}: {}",
                seed_name,
                stage,
                start,
                end,
                rejected.len(),
                items.join(" | ")
            ),
        );
    }
}

fn merge_opt_audience(old: Option<u64>, new: Option<u64>) -> Option<u64> {
    match (old, new) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn spawn_artist_pool_collector(
    pool_key: String,
    gen_id: u64,
    proxy: ProxyState,
    perf: PerfLogger,
) {
    tokio::spawn(async move {
        let t_start = Instant::now();
        let mut waves_run = 0usize;
        let mut close_reason = CollectorCloseReason::Exhausted;
        let mut no_edge_waves = 0usize;
        let mut no_edge_t4 = 0usize;
        let mut no_edge_final = 0usize;

        loop {
            if active_pool_generation().load(Ordering::SeqCst) != gen_id {
                return;
            }

            // 1. Check stop conditions (`target_reached | deadline | exhausted`) and decide
            //    expansion using tiered policy:
            //    - E1 (always): nodes with a YTM edge to A (`A-> / ->A / A<->`) or `YTM∩LB`
            //    - E2 (fallback if `< 35` verified and E1 empty or >= 60% deadline): top `P`/`S`
            //      specific nodes without edge, whose children require consensus >= 2
            //    - E∅ (never): unvalidated `lb_only` nodes (blocks Shakira -> Karol G drift!)
            let (seed_norm, seed_audience, tag_profile, wave_targets): (
                String,
                Option<u64>,
                StationTagProfile,
                Vec<(String, String, String, bool)>,
            ) = {
                let Ok(mut cache) = artist_pool_cache().lock() else {
                    break;
                };
                let Some(pool) = cache.get_mut(&pool_key) else {
                    break;
                };
                // E1 priority 1: expand ALL direct level-1 YTM seed neighbors (`P`, `S`, `C`, and `U`)
                // ordered by audience descending so level-1 exploration isn't monopolized by one cluster.
                let mut e1_level1: Vec<PoolArtist> = pool
                    .artists
                    .values()
                    .filter(|a| {
                        !a.expanded
                            && !a.lb_only
                            && a.style_fit != ArtistStyleFit::Clash
                            && a.in_ytm_seed
                    })
                    .cloned()
                    .collect();
                e1_level1.sort_by(|a, b| {
                    b.audience
                        .unwrap_or(0)
                        .cmp(&a.audience.unwrap_or(0))
                        .then_with(|| a.name.cmp(&b.name))
                });
                // E1 priority 2: other anchored nodes (e.g. T4-confirmed `->A` artists like Maná)
                let e1_anchored_rest: Vec<PoolArtist> = pool
                    .artists
                    .values()
                    .filter(|a| {
                        !a.expanded
                            && !a.lb_only
                            && !a.in_ytm_seed
                            && a.style_fit >= ArtistStyleFit::Compatible
                            && (a.graph_meta.direct_from_seed || a.graph_meta.back_links_to_seed)
                    })
                    .cloned()
                    .collect();
                let e1_remaining = e1_level1.len() + e1_anchored_rest.len();
                let allow_e2 = pool.artists.len() < 35
                    && (e1_remaining == 0
                        || t_start.elapsed() >= POOL_COLLECTOR_DEADLINE * 3 / 5);
                let e2_unexpanded: Vec<PoolArtist> = if allow_e2 {
                    pool.artists
                        .values()
                        .filter(|a| {
                            !a.expanded
                                && !a.lb_only
                                && !a.via_bridge_only
                                && !a.is_tail_match
                                && (a.style_fit == ArtistStyleFit::Primary
                                    || (a.style_fit == ArtistStyleFit::Secondary
                                        && a.specific_tag_count >= 1))
                                && !(a.in_ytm_seed
                                    || a.graph_meta.direct_from_seed
                                    || a.graph_meta.back_links_to_seed)
                        })
                        .cloned()
                        .collect()
                } else {
                    Vec::new()
                };
                let non_t4_ready_pending = pool
                    .pending_candidates
                    .values()
                    .filter(|p| {
                        !p.needs_t4_backlink
                            && (!p.requires_consensus_min2 || p.discovery_count >= 2)
                    })
                    .count();
                let ready_pending = pool
                    .pending_candidates
                    .values()
                    .filter(|p| !p.requires_consensus_min2 || p.discovery_count >= 2)
                    .count();
                let work_remaining = e1_remaining + e2_unexpanded.len() + ready_pending;
                if let Some(reason) = decide_collector_close(
                    pool.artists.len(),
                    pool.probed_count,
                    pool.empty_waves,
                    work_remaining,
                    t_start.elapsed(),
                ) {
                    close_reason = reason;
                    pool.done = true;
                    break;
                }
                let targets: Vec<(String, String, String, bool)> =
                    if non_t4_ready_pending < POOL_WD_BATCH_PER_WAVE {
                        let chosen: Vec<(String, String, String, bool)> = if !e1_level1.is_empty() {
                            e1_level1
                                .into_iter()
                                .take(POOL_WAVE_SIZE)
                                .map(|a| (a.norm, a.browse_id, a.name, false))
                                .collect()
                        } else if !e1_anchored_rest.is_empty() {
                            rank_artists_agnostically(&e1_anchored_rest)
                                .into_iter()
                                .take(POOL_WAVE_SIZE)
                                .map(|a| (a.norm, a.browse_id, a.name, false))
                                .collect()
                        } else if !e2_unexpanded.is_empty() {
                            rank_artists_agnostically(&e2_unexpanded)
                                .into_iter()
                                .take(POOL_WAVE_SIZE)
                                .map(|a| (a.norm, a.browse_id, a.name, true))
                                .collect()
                        } else {
                            Vec::new()
                        };
                        for (norm, _, _, _) in &chosen {
                            if let Some(a) = pool.artists.get_mut(norm) {
                                a.expanded = true;
                            }
                        }
                        pool.probed_count += chosen.len();
                        chosen
                    } else {
                        Vec::new()
                    };
                (
                    pool.seed_norm.clone(),
                    pool.seed_audience,
                    pool.tag_profile.clone(),
                    targets,
                )
            };

            waves_run += 1;

            // 2. Fetch YTM artist pages when expanding (no locks held across .await!)
            let mut fetched_pages: Vec<(String, String, YtmArtistPage, bool)> = Vec::new();
            if !wave_targets.is_empty() {
                let mut page_join = tokio::task::JoinSet::new();
                for (norm, bid, name, is_e2) in wave_targets {
                    let p = proxy.clone();
                    page_join.spawn(async move {
                        let page = fetch_or_resolve_ytm_artist_page(&bid, &name, &p).await;
                        (norm, page, is_e2)
                    });
                }
                while let Some(res) = page_join.join_next().await {
                    if let Ok((norm, Some((resolved_bid, page)), is_e2)) = res {
                        fetched_pages.push((norm, resolved_bid, page, is_e2));
                    }
                }
            }

            if active_pool_generation().load(Ordering::SeqCst) != gen_id {
                return;
            }

            // 3. Merge newly discovered neighbors into the persistent `pending_candidates` queue
            //    with weighted recommender votes and pop up to `POOL_WD_BATCH_PER_WAVE` ordered
            //    strictly by deterministic tier (`T1 < T2 < T3 < T4 < T5`).
            let cand_list: Vec<(String, PendingCandidate)> = {
                let Ok(mut cache) = artist_pool_cache().lock() else {
                    break;
                };
                let Some(pool) = cache.get_mut(&pool_key) else {
                    break;
                };
                for (src_norm, resolved_bid, page, is_e2) in &fetched_pages {
                    let g_neighbors = related_to_graph_neighbors(&page.related_artists);
                    if let Some(src_art) = pool.artists.get_mut(src_norm) {
                        if src_art.browse_id.is_empty() && !resolved_bid.is_empty() {
                            src_art.browse_id = resolved_bid.clone();
                        }
                        let bid = src_art.browse_id.clone();
                        let nm = src_art.name.clone();
                        let was_val = pool.seed_graph.is_validated(src_norm);
                        let st = pool
                            .seed_graph
                            .record_node_neighbors(src_norm, &bid, &nm, &g_neighbors);
                        if !was_val && st == NodeStatus::NoDirectEdge {
                            no_edge_waves += 1;
                        }
                    }
                    let updated_meta = pool.seed_graph.metadata_for(src_norm);
                    let vote_w = if let Some(src_art) = pool.artists.get_mut(src_norm) {
                        let base_aud = if src_art.viral_corrected {
                            page.audience.or(src_art.audience)
                        } else {
                            merge_opt_audience(src_art.audience, page.audience)
                        };
                        let (eff_aud, scaled) =
                            correct_viral_audience(base_aud, seed_audience, &page.top_songs);
                        src_art.audience = eff_aud;
                        if scaled {
                            src_art.viral_corrected = true;
                        }
                        if let Some(meta) = updated_meta {
                            src_art.graph_meta = meta;
                            if meta.back_links_to_seed {
                                src_art.lb_only = false;
                            }
                        }
                        recommender_vote_weight(src_art)
                    } else {
                        0.5
                    };
                    for ra in &page.related_artists {
                        if ra
                            .subscriber_count
                            .is_some_and(|cnt| cnt < MIN_RELATED_ARTIST_AUDIENCE)
                        {
                            continue;
                        }
                        let norm = normalize_artist_cmp(&ra.name);
                        if norm.len() < 2
                            || norm == seed_norm
                            || pool.rejected_norms.contains(&norm)
                        {
                            continue;
                        }
                        if let Some(existing) = pool.artists.get_mut(&norm) {
                            existing.discovery_count = existing.discovery_count.saturating_add(1);
                            existing.consensus_weight += vote_w;
                            if !existing.viral_corrected {
                                existing.audience =
                                    merge_opt_audience(existing.audience, ra.subscriber_count);
                            }
                            existing.lb_only = false;
                            if existing.browse_id.is_empty() && !ra.browse_id.is_empty() {
                                existing.browse_id = ra.browse_id.clone();
                            }
                        } else {
                            let entry = pool
                                .pending_candidates
                                .entry(norm)
                                .or_insert_with(|| PendingCandidate {
                                    artist: ra.clone(),
                                    mbid: None,
                                    lb_rank: None,
                                    lb_total: 0,
                                    from_lb_only: false,
                                    needs_t4_backlink: false,
                                    requires_consensus_min2: *is_e2,
                                    cached_wd_genres: None,
                                    cached_eval: None,
                                    discovery_count: 0,
                                    total_vote_weight: 0.0,
                                    max_single_vote: 0.0,
                                });
                            // Spotted in YTM neighbors -> no longer LB-only; E1 clears E2 consensus gate
                            entry.from_lb_only = false;
                            entry.needs_t4_backlink = false;
                            if !*is_e2 {
                                entry.requires_consensus_min2 = false;
                            }
                            if entry.artist.browse_id.is_empty() && !ra.browse_id.is_empty() {
                                entry.artist.browse_id = ra.browse_id.clone();
                            }
                            entry.discovery_count = entry.discovery_count.saturating_add(1);
                            entry.total_vote_weight += vote_w;
                            if vote_w > entry.max_single_vote {
                                entry.max_single_vote = vote_w;
                            }
                            entry.artist.subscriber_count =
                                merge_opt_audience(entry.artist.subscriber_count, ra.subscriber_count);
                        }
                    }
                }

                let mut sort_keys: Vec<PendingSortKey> = pool
                    .pending_candidates
                    .iter()
                    .filter(|(_, pend)| !pend.requires_consensus_min2 || pend.discovery_count >= 2)
                    .map(|(norm, pend)| PendingSortKey {
                        norm: norm.clone(),
                        tier: pend.tier(),
                        intra_score: pending_candidate_priority(
                            pend.artist.subscriber_count,
                            pend.extra_consensus_weight(),
                            pend.lb_rank,
                            pend.lb_total,
                        ),
                        audience: pend.artist.subscriber_count.unwrap_or(0),
                        name: pend.artist.name.clone(),
                    })
                    .collect();
                sort_pending_keys(&mut sort_keys);
                let mut popped = Vec::with_capacity(POOL_WD_BATCH_PER_WAVE);
                for key in sort_keys.into_iter().take(POOL_WD_BATCH_PER_WAVE) {
                    if let Some(pend) = pool.pending_candidates.remove(&key.norm) {
                        popped.push((key.norm, pend));
                    }
                }
                popped
            };

            if cand_list.is_empty() {
                if let Ok(mut cache) = artist_pool_cache().lock() {
                    if let Some(pool) = cache.get_mut(&pool_key) {
                        pool.empty_waves += 1;
                        let unexpanded_left = pool
                            .artists
                            .values()
                            .filter(|a| {
                                !a.expanded
                                    && !a.lb_only
                                    && (a.in_ytm_seed && a.style_fit != ArtistStyleFit::Clash
                                        || a.style_fit >= ArtistStyleFit::Compatible)
                            })
                            .count();
                        if let Some(reason) = decide_collector_close(
                            pool.artists.len(),
                            pool.probed_count,
                            pool.empty_waves,
                            unexpanded_left + pool.pending_candidates.len(),
                            t_start.elapsed(),
                        ) {
                            close_reason = reason;
                            pool.done = true;
                            break;
                        }
                    }
                }
                tokio::time::sleep(POOL_WAVE_PAUSE).await;
                continue;
            }

            // Split popped batch into normal Wikidata verification vs T4 doubtful LB-only YTM back-link checks
            let mut wd_cands: Vec<(String, PendingCandidate)> = Vec::new();
            let mut t4_cands: Vec<(String, PendingCandidate)> = Vec::new();
            for (norm, pend) in cand_list {
                if pend.needs_t4_backlink {
                    t4_cands.push((norm, pend));
                } else {
                    wd_cands.push((norm, pend));
                }
            }

            // 4a. Verify normal candidates' Wikidata genres politely (P434 MBID when available)
            let mut wd_join = tokio::task::JoinSet::new();
            for (norm, pend) in wd_cands {
                if let (Some(genres), Some(eval)) =
                    (pend.cached_wd_genres.clone(), pend.cached_eval)
                {
                    wd_join.spawn(async move {
                        (
                            norm,
                            pend,
                            crate::tag_providers::WikidataGenreLookup::Found(genres),
                            Some(eval),
                        )
                    });
                    continue;
                }
                let p = proxy.clone();
                let pf = perf.clone();
                wd_join.spawn(async move {
                    let lookup = if let Some(ref mbid) = pend.mbid {
                        crate::tag_providers::fetch_wikidata_artist_genres_by_mbid(
                            mbid,
                            &pend.artist.name,
                            &p,
                            &pf,
                        )
                        .await
                    } else {
                        crate::tag_providers::fetch_wikidata_artist_genres_checked(
                            &pend.artist.name,
                            &p,
                            &pf,
                        )
                        .await
                    };
                    (norm, pend, lookup, None)
                });
            }

            // 4b. Validate T4 doubtful LB-only candidates via YTM (`F -> A`, plus 1 US retry if ES misses)
            let mut t4_join = tokio::task::JoinSet::new();
            for (norm, pend) in t4_cands {
                let p = proxy.clone();
                let snorm = seed_norm.clone();
                t4_join.spawn(async move {
                    let Some((resolved_bid, es_page)) =
                        fetch_or_resolve_ytm_artist_page(&pend.artist.browse_id, &pend.artist.name, &p)
                            .await
                    else {
                        return (norm, pend, String::new(), None, false, Vec::new(), None);
                    };
                    let es_neighbors = related_to_graph_neighbors(&es_page.related_artists);
                    let es_has_seed = es_neighbors.iter().any(|nb| nb.key == snorm);
                    let mut final_aud = es_page.audience;
                    let us_neighbors = if !es_has_seed {
                        if let Some(us_page) =
                            fetch_ytm_artist_page_us(&resolved_bid, &pend.artist.name, &p).await
                        {
                            final_aud = merge_opt_audience(final_aud, us_page.audience);
                            Some(related_to_graph_neighbors(&us_page.related_artists))
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    let (eff_aud, scaled) =
                        correct_viral_audience(final_aud, seed_audience, &es_page.top_songs);
                    (
                        norm,
                        pend,
                        resolved_bid,
                        eff_aud,
                        scaled,
                        es_neighbors,
                        us_neighbors,
                    )
                });
            }

            let mut verified_batch: Vec<(String, PendingCandidate, Vec<String>, ArtistGenreEval)> =
                Vec::new();
            let mut requeue_batch: Vec<(String, PendingCandidate)> = Vec::new();
            while let Some(res) = wd_join.join_next().await {
                if let Ok((norm, pend, lookup, pre_eval)) = res {
                    match lookup {
                        crate::tag_providers::WikidataGenreLookup::TransientError => {
                            requeue_batch.push((norm, pend));
                        }
                        crate::tag_providers::WikidataGenreLookup::NotFound => {
                            verified_batch.push((
                                norm,
                                pend,
                                Vec::new(),
                                ArtistGenreEval {
                                    style_fit: ArtistStyleFit::Unknown,
                                    specific_own_count: 0,
                                    matched_real_own_specific: false,
                                    is_tail_match: false,
                                    foreign_specific_ratio: 0.0,
                                    via_bridge_only: false,
                                    base_genre_pts: 16,
                                },
                            ));
                        }
                        crate::tag_providers::WikidataGenreLookup::Found(genres) => {
                            let eval = pre_eval.unwrap_or_else(|| {
                                DiscoverRanker::evaluate_artist_style_with_profile(
                                    &genres,
                                    &tag_profile,
                                )
                            });
                            verified_batch.push((norm, pend, genres, eval));
                        }
                    }
                }
            }
            let mut t4_results: Vec<(
                String,
                PendingCandidate,
                String,
                Option<u64>,
                bool,
                Vec<GraphNeighbor>,
                Option<Vec<GraphNeighbor>>,
            )> = Vec::new();
            while let Some(res) = t4_join.join_next().await {
                if let Ok(item) = res {
                    t4_results.push(item);
                }
            }
            let transient_errors = requeue_batch.len();

            if active_pool_generation().load(Ordering::SeqCst) != gen_id {
                return;
            }

            // 5. Commit accepted genre-verified artists into the pool up to `POOL_COLLECT_TARGET` (70)
            //    with strict LB-only entry filter & hub outlier guard.
            let mut should_stop = false;
            let wave_log_snapshot = {
                let Ok(mut cache) = artist_pool_cache().lock() else {
                    break;
                };
                let Some(pool) = cache.get_mut(&pool_key) else {
                    break;
                };
                for (norm, pend) in requeue_batch {
                    if !pool.artists.contains_key(&norm) && !pool.rejected_norms.contains(&norm) {
                        let entry = pool
                            .pending_candidates
                            .entry(norm)
                            .or_insert_with(|| pend.clone());
                        if entry.discovery_count < pend.discovery_count {
                            entry.discovery_count = pend.discovery_count;
                        }
                        if entry.total_vote_weight < pend.total_vote_weight {
                            entry.total_vote_weight = pend.total_vote_weight;
                        }
                        if entry.max_single_vote < pend.max_single_vote {
                            entry.max_single_vote = pend.max_single_vote;
                        }
                        if entry.mbid.is_none() && pend.mbid.is_some() {
                            entry.mbid = pend.mbid.clone();
                        }
                        if entry.lb_rank.is_none() && pend.lb_rank.is_some() {
                            entry.lb_rank = pend.lb_rank;
                            entry.lb_total = pend.lb_total;
                        }
                        entry.artist.subscriber_count = merge_opt_audience(
                            entry.artist.subscriber_count,
                            pend.artist.subscriber_count,
                        );
                    }
                }
                let mut added_this_wave = 0usize;
                for (norm, mut pend, genres, eval) in verified_batch {
                    if pool.artists.contains_key(&norm) || pool.rejected_norms.contains(&norm) {
                        continue;
                    }
                    if eval.style_fit == ArtistStyleFit::Clash
                        || eval.style_fit == ArtistStyleFit::Unknown
                    {
                        let reason = if eval.style_fit == ArtistStyleFit::Clash {
                            "clash"
                        } else if genres.is_empty() {
                            "no_wd"
                        } else {
                            "unknown"
                        };
                        pool.record_rejection(norm, &pend.artist.name, reason);
                        continue;
                    }
                    // Strict LB-only admission gate (P / S_especifico on own tags enter directly;
                    // S_generico / tail / C defer to T4 requiring `F -> A` YTM confirmation).
                    if pend.from_lb_only {
                        match evaluate_lb_only_admission(
                            eval,
                            pend.artist.subscriber_count,
                            seed_audience,
                        ) {
                            LbOnlyDecision::Reject => {
                                let reason = if is_hub_outlier(
                                    pend.artist.subscriber_count,
                                    seed_audience,
                                    eval.is_strong_own_match(),
                                ) {
                                    "lb_hub"
                                } else {
                                    "lb_gate"
                                };
                                pool.record_rejection(norm, &pend.artist.name, reason);
                                continue;
                            }
                            LbOnlyDecision::DeferValidateBackLink => {
                                pend.needs_t4_backlink = true;
                                pend.cached_wd_genres = Some(genres);
                                pend.cached_eval = Some(eval);
                                pool.pending_candidates.insert(norm, pend);
                                continue;
                            }
                            LbOnlyDecision::AdmitDirect => {}
                        }
                    } else if is_hub_outlier(
                        pend.artist.subscriber_count,
                        seed_audience,
                        eval.is_strong_own_match(),
                    ) {
                        pool.record_rejection(norm, &pend.artist.name, "hub");
                        continue;
                    }
                    if pool.artists.len() >= POOL_COLLECT_TARGET {
                        break;
                    }
                    let graph_meta = pool.seed_graph.metadata_for(&norm).unwrap_or_default();
                    let consensus_weight = pend.extra_consensus_weight();
                    pool.artists.insert(
                        norm.clone(),
                        PoolArtist {
                            norm,
                            name: pend.artist.name,
                            browse_id: pend.artist.browse_id,
                            mbid: pend.mbid,
                            audience: pend.artist.subscriber_count,
                            discovery_count: pend.discovery_count.max(1),
                            consensus_weight,
                            in_global_intersection: false,
                            in_ytm_seed: false,
                            lb_only: pend.from_lb_only && !graph_meta.back_links_to_seed,
                            lb_rank: pend.lb_rank,
                            lb_total: pend.lb_total,
                            wd_genres: genres,
                            style_fit: eval.style_fit,
                            specific_tag_count: eval.specific_own_count,
                            is_tail_match: eval.is_tail_match,
                            foreign_specific_ratio: eval.foreign_specific_ratio,
                            via_bridge_only: eval.via_bridge_only,
                            base_genre_pts: eval.base_genre_pts,
                            viral_corrected: false,
                            graph_meta,
                            expanded: false,
                        },
                    );
                    added_this_wave += 1;
                }

                // Commit T4 doubtful LB-only candidates ONLY if YTM confirmed `F -> A` and not a hub outlier
                for (norm, pend, resolved_bid, aud_opt, viral_scaled, es_neighbors, us_neighbors) in
                    t4_results
                {
                    if pool.artists.contains_key(&norm) || pool.rejected_norms.contains(&norm) {
                        continue;
                    }
                    let Some(eval) = pend.cached_eval else {
                        pool.record_rejection(norm, &pend.artist.name, "t4_no_eval");
                        continue;
                    };
                    let consensus_weight = pend.extra_consensus_weight();
                    let genres = pend.cached_wd_genres.unwrap_or_default();
                    let eff_aud = if viral_scaled {
                        aud_opt
                    } else {
                        merge_opt_audience(pend.artist.subscriber_count, aud_opt)
                    };
                    if is_hub_outlier(eff_aud, seed_audience, eval.is_strong_own_match()) {
                        pool.record_rejection(norm, &pend.artist.name, "t4_hub");
                        continue;
                    }
                    let was_val = pool.seed_graph.is_validated(&norm);
                    let mut status = pool.seed_graph.record_node_neighbors(
                        &norm,
                        &resolved_bid,
                        &pend.artist.name,
                        &es_neighbors,
                    );
                    if status == NodeStatus::NoDirectEdge {
                        if let Some(ref us_nbs) = us_neighbors {
                            status = pool.seed_graph.retry_alternate_region_once(&norm, us_nbs);
                        }
                    }
                    if !was_val && status == NodeStatus::NoDirectEdge {
                        no_edge_t4 += 1;
                    }
                    if status != NodeStatus::Accepted {
                        pool.record_rejection(norm, &pend.artist.name, "t4_no_edge");
                        continue;
                    }
                    if pool.artists.len() >= POOL_COLLECT_TARGET {
                        break;
                    }
                    let graph_meta = pool.seed_graph.metadata_for(&norm).unwrap_or_default();
                    pool.artists.insert(
                        norm.clone(),
                        PoolArtist {
                            norm,
                            name: pend.artist.name,
                            browse_id: resolved_bid,
                            mbid: pend.mbid,
                            audience: eff_aud,
                            discovery_count: pend.discovery_count.max(1),
                            consensus_weight,
                            in_global_intersection: false,
                            in_ytm_seed: false,
                            lb_only: false, // YTM `->A` confirmed!
                            lb_rank: pend.lb_rank,
                            lb_total: pend.lb_total,
                            wd_genres: genres,
                            style_fit: eval.style_fit,
                            specific_tag_count: eval.specific_own_count,
                            is_tail_match: eval.is_tail_match,
                            foreign_specific_ratio: eval.foreign_specific_ratio,
                            via_bridge_only: eval.via_bridge_only,
                            base_genre_pts: eval.base_genre_pts,
                            viral_corrected: viral_scaled,
                            graph_meta,
                            expanded: false, // page is already cached -> E1 expands confirmed `->A` nodes at 0 extra HTTP calls!
                        },
                    );
                    added_this_wave += 1;
                }

                if added_this_wave == 0 && transient_errors == 0 {
                    pool.empty_waves += 1;
                } else if added_this_wave > 0 {
                    pool.empty_waves = 0;
                }
                let unexpanded_left = pool
                    .artists
                    .values()
                    .filter(|a| !a.expanded && a.style_fit >= ArtistStyleFit::Compatible)
                    .count();
                if let Some(reason) = decide_collector_close(
                    pool.artists.len(),
                    pool.probed_count,
                    pool.empty_waves,
                    unexpanded_left + pool.pending_candidates.len(),
                    t_start.elapsed(),
                ) {
                    close_reason = reason;
                    pool.done = true;
                    should_stop = true;
                }
                (
                    pool.seed_name.clone(),
                    added_this_wave,
                    pool.rejected_norms.len(),
                    pool.pending_candidates.len(),
                    pool.done,
                    pool.artists.values().cloned().collect::<Vec<_>>(),
                )
            };

            let (s_name, added_n, rej_n, pend_n, is_done, snap) = wave_log_snapshot;
            log_live_pool_ranking(
                &perf,
                &s_name,
                &format!("wave_{}", waves_run),
                &format!(
                    "added=+{} pending={} rejected={} retries={} done={}",
                    added_n, pend_n, rej_n, transient_errors, is_done
                ),
                &snap,
            );

            if should_stop {
                break;
            }
            if transient_errors > 0 {
                tokio::time::sleep(POOL_RATE_LIMIT_BACKOFF).await;
            } else {
                tokio::time::sleep(POOL_WAVE_PAUSE).await;
            }
        }

        // Dedicated 10s SeedAnchoredGraph validation pass starting from the CUTOFF ZONE (#35..#60)
        // first, then #1..#34, with 1 single US-region retry when a `+LB` artist gets `~Ax` in ES.
        let t_val = Instant::now();
        let mut graph_validated_now = 0usize;
        let mut us_retries_now = 0usize;
        while t_val.elapsed() < GRAPH_VAL_DEADLINE {
            if active_pool_generation().load(Ordering::SeqCst) != gen_id {
                return;
            }
            let (seed_norm_v, seed_aud_v, val_targets): (
                String,
                Option<u64>,
                Vec<(String, String, String, bool)>,
            ) = {
                let Ok(cache) = artist_pool_cache().lock() else {
                    break;
                };
                let Some(pool) = cache.get(&pool_key) else {
                    break;
                };
                let all_ranked = rank_artists_agnostically(
                    &pool.artists.values().cloned().collect::<Vec<_>>(),
                );
                let order = build_cutoff_first_validation_order(&all_ranked);
                let targets: Vec<(String, String, String, bool)> = order
                    .into_iter()
                    .filter_map(|idx| {
                        let a = &all_ranked[idx];
                        if pool.seed_graph.is_validated(&a.norm) {
                            return None;
                        }
                        Some((
                            a.norm.clone(),
                            a.browse_id.clone(),
                            a.name.clone(),
                            a.lb_rank.is_some(),
                        ))
                    })
                    .take(POOL_WAVE_SIZE)
                    .collect();
                (pool.seed_norm.clone(), pool.seed_audience, targets)
            };
            if val_targets.is_empty() {
                break;
            }
            graph_validated_now += val_targets.len();

            let mut v_join = tokio::task::JoinSet::new();
            for (norm, bid, name, has_lb) in val_targets {
                let p = proxy.clone();
                let snorm = seed_norm_v.clone();
                v_join.spawn(async move {
                    let resolved = fetch_or_resolve_ytm_artist_page(&bid, &name, &p).await;
                    let mut us_retry_nbs: Option<Vec<GraphNeighbor>> = None;
                    let mut us_retry_aud: Option<u64> = None;
                    if let Some((ref rbid, ref pg)) = resolved {
                        if has_lb {
                            let es_has_seed = pg
                                .related_artists
                                .iter()
                                .any(|ra| normalize_artist_cmp(&ra.name) == snorm);
                            if !es_has_seed {
                                if let Some(us_pg) = fetch_ytm_artist_page_us(rbid, &name, &p).await
                                {
                                    us_retry_aud = us_pg.audience;
                                    us_retry_nbs =
                                        Some(related_to_graph_neighbors(&us_pg.related_artists));
                                }
                            }
                        }
                    }
                    (norm, bid, name, resolved, us_retry_nbs, us_retry_aud)
                });
            }
            let mut v_pages = Vec::new();
            while let Some(res) = v_join.join_next().await {
                if let Ok(item) = res {
                    v_pages.push(item);
                }
            }
            if active_pool_generation().load(Ordering::SeqCst) != gen_id {
                return;
            }
            {
                let Ok(mut cache) = artist_pool_cache().lock() else {
                    break;
                };
                let Some(pool) = cache.get_mut(&pool_key) else {
                    break;
                };
                let mut hub_removals: Vec<String> = Vec::new();
                for (norm, bid, name, resolved_opt, us_nbs_opt, us_aud_opt) in v_pages {
                    let (effective_bid, g_neighbors, mut aud_opt, top_songs) = match resolved_opt {
                        Some((rbid, pg)) => (
                            rbid,
                            related_to_graph_neighbors(&pg.related_artists),
                            pg.audience,
                            pg.top_songs,
                        ),
                        None => (bid, Vec::new(), None, Vec::new()),
                    };
                    aud_opt = merge_opt_audience(aud_opt, us_aud_opt);
                    let was_val = pool.seed_graph.is_validated(&norm);
                    let mut status = pool.seed_graph.record_node_neighbors(
                        &norm,
                        &effective_bid,
                        &name,
                        &g_neighbors,
                    );
                    if status == NodeStatus::NoDirectEdge {
                        if let Some(ref us_nbs) = us_nbs_opt {
                            us_retries_now += 1;
                            status = pool.seed_graph.retry_alternate_region_once(&norm, us_nbs);
                        }
                    }
                    if !was_val && status == NodeStatus::NoDirectEdge {
                        no_edge_final += 1;
                    }
                    let updated_meta = pool.seed_graph.metadata_for(&norm);
                    if let Some(art) = pool.artists.get_mut(&norm) {
                        if art.browse_id.is_empty() && !effective_bid.is_empty() {
                            art.browse_id = effective_bid;
                        }
                        let raw_aud = if art.viral_corrected {
                            aud_opt.or(art.audience)
                        } else {
                            merge_opt_audience(art.audience, aud_opt)
                        };
                        let (eff_aud, scaled) =
                            correct_viral_audience(raw_aud, seed_aud_v, &top_songs);
                        art.audience = eff_aud;
                        if scaled {
                            art.viral_corrected = true;
                        }
                        if let Some(meta) = updated_meta {
                            art.graph_meta = meta;
                            if status == NodeStatus::Accepted && meta.back_links_to_seed {
                                art.lb_only = false;
                            }
                        }
                        let strong_own = !art.is_tail_match
                            && (art.style_fit == ArtistStyleFit::Primary
                                || (art.style_fit == ArtistStyleFit::Secondary
                                    && art.specific_tag_count >= 1));
                        if is_hub_outlier(art.audience, seed_aud_v, strong_own) {
                            hub_removals.push(norm.clone());
                        }
                    }
                }
                for rem in hub_removals {
                    let rem_name = pool
                        .artists
                        .remove(&rem)
                        .map(|a| a.name)
                        .unwrap_or_else(|| rem.clone());
                    pool.record_rejection(rem, &rem_name, "hub_post");
                }
            }
            if t_val.elapsed() >= GRAPH_VAL_DEADLINE {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }

        // Final cutoff: rank all verified artists (up to 70) and cut to Top 50 (max 10 unvalidated LB-only)
        let final_log_snap = {
            artist_pool_cache().lock().ok().and_then(|mut cache| {
                cache.get_mut(&pool_key).map(|pool| {
                    let pre_cut = pool.artists.len();
                    let all_vec: Vec<PoolArtist> = pool.artists.values().cloned().collect();
                    let kept = cut_final_pool(
                        &all_vec,
                        POOL_TARGET_ACCEPTED,
                        POOL_MAX_UNVALIDATED_LB_ONLY,
                    );
                    let mut next_map = HashMap::with_capacity(kept.len());
                    for art in &kept {
                        next_map.insert(art.norm.clone(), art.clone());
                    }
                    pool.artists = next_map;
                    pool.done = true;
                    pool.worker_running = false;
                    persist_discover_pool_to_disk(&pool_key, pool);
                    let pending_left = kept
                        .iter()
                        .filter(|a| a.graph_meta.status == NodeStatus::Pending)
                        .count();
                    let lb_only_kept = kept
                        .iter()
                        .filter(|a| a.lb_only && !a.graph_meta.back_links_to_seed)
                        .count();
                    (
                        pool.seed_name.clone(),
                        pool.tag_profile.format_log_summary(),
                        pre_cut,
                        pool.seed_graph.accepted_count(),
                        pool.seed_graph.no_edge_count(),
                        pending_left,
                        lb_only_kept,
                        pool.rejected_norms.len(),
                        pool.rejected_log.clone(),
                        pool.probed_count,
                        kept,
                    )
                })
            })
        };

        if let Some((
            s_name,
            tags_summary,
            pre_cut,
            g_acc,
            g_no_edge,
            g_pending,
            lb_only_kept,
            rej_n,
            rej_log,
            probed_n,
            snap,
        )) = final_log_snap
        {
            let (cov_hit, cov_tot, cov_ratio) = compute_profile_coverage(&snap);
            log_live_pool_ranking(
                &perf,
                &s_name,
                "graph_validated",
                &format!(
                    "close={} pre_cut={} checked={} graph_acc={} graph_no_edge={}[final={},waves={},t4={}] graph_pending={} us_retries={} lb_only={} profile_coverage={:.2}({}/{}) tags=[{}]",
                    close_reason.as_str(),
                    pre_cut,
                    graph_validated_now,
                    g_acc,
                    g_no_edge,
                    no_edge_final,
                    no_edge_waves,
                    no_edge_t4,
                    g_pending,
                    us_retries_now,
                    lb_only_kept,
                    cov_ratio,
                    cov_hit,
                    cov_tot,
                    tags_summary
                ),
                &snap,
            );
            log_rejected_summary(&perf, &s_name, "final", &rej_log);
            let top_preview: Vec<String> = snap
                .iter()
                .take(8)
                .map(|a| format!("{}({})", a.name, agnostic_artist_score(a)))
                .collect();
            perf.log_dev(
                "ytm.pool_feeder",
                &format!(
                    "seed={} close={} pre_cut={} accepted={} rejected={} probed={} waves={} graph_acc={} graph_no_edge={}[final={},waves={},t4={}] us_retries={} profile_coverage={:.2}({}/{}) tags=[{}] top=[{}] ms={}",
                    s_name,
                    close_reason.as_str(),
                    pre_cut,
                    snap.len(),
                    rej_n,
                    probed_n,
                    waves_run,
                    g_acc,
                    g_no_edge,
                    no_edge_final,
                    no_edge_waves,
                    no_edge_t4,
                    us_retries_now,
                    cov_ratio,
                    cov_hit,
                    cov_tot,
                    tags_summary,
                    top_preview.join(","),
                    t_start.elapsed().as_millis()
                ),
            );
        }
    });
}

/// Initializes the per-seed artist pool (using parallel `ES U US` seed pages + Wikidata genre
/// verification) if not already warm, and ensures the background collector is running up to 50
/// accepted artists. Returns a snapshot of the live pool alongside the seed page.
async fn get_or_init_artist_pool(
    seed_browse_id: &str,
    seed_artist_name: &str,
    active_tags: &[String],
    manual_tags: &[String],
    proxy: &ProxyState,
    perf: &PerfLogger,
) -> Option<(YtmArtistPage, Vec<PoolArtist>, usize, bool)> {
    let pool_key = make_pool_key(seed_browse_id, active_tags, manual_tags);
    let gen_id = activate_pool_key(&pool_key);

    // Check warm pool cache first (0ms after song #1!)
    let cached_snapshot: Option<(Vec<PoolArtist>, usize, bool, bool)> = {
        if let Ok(mut cache) = artist_pool_cache().lock() {
            let now = Instant::now();
            if let Some(pool) = cache.get_mut(&pool_key) {
                if now.duration_since(pool.created_at) <= POOL_CACHE_TTL {
                    let should_spawn = !pool.done
                        && !pool.worker_running
                        && pool.artists.len() < POOL_TARGET_ACCEPTED;
                    if should_spawn {
                        pool.worker_running = true;
                    }
                    let pool_ready = pool.done && !pool.worker_running;
                    Some((
                        pool.artists.values().cloned().collect(),
                        pool.rejected_norms.len(),
                        should_spawn,
                        pool_ready,
                    ))
                } else {
                    cache.remove(&pool_key);
                    None
                }
            } else {
                None
            }
        } else {
            None
        }
    };

    if let Some((snapshot, rejected_count, should_spawn, pool_ready)) = cached_snapshot {
        let seed_page = fetch_ytm_artist_page(seed_browse_id, seed_artist_name, proxy).await?;
        if should_spawn {
            spawn_artist_pool_collector(pool_key, gen_id, proxy.clone(), perf.clone());
        }
        return Some((seed_page, snapshot, rejected_count, pool_ready));
    }

    // Cold pool initialization: parallel ES + US seed artist fetch, seed's OWN Wikidata genres,
    // and decoupled ListenBrainz similar-artists (Top 15 via Wikidata P434 MBID).
    let (es_page_opt, us_page_opt, seed_own_genres, lb_neighbors) = tokio::join!(
        fetch_ytm_artist_page(seed_browse_id, seed_artist_name, proxy),
        fetch_ytm_artist_page_us(seed_browse_id, seed_artist_name, proxy),
        crate::tag_providers::fetch_wikidata_artist_genres(seed_artist_name, proxy, perf),
        async {
            if let Some(mbid) =
                crate::tag_providers::fetch_wikidata_artist_mbid(seed_artist_name, proxy, perf)
                    .await
            {
                crate::listenbrainz::fetch_similar_artists_by_mbid(
                    &mbid,
                    seed_artist_name,
                    proxy,
                    perf,
                )
                .await
            } else {
                Vec::new()
            }
        }
    );
    let seed_page = es_page_opt.or_else(|| us_page_opt.clone())?;
    let us_related = us_page_opt
        .map(|p| p.related_artists)
        .unwrap_or_default();
    let seed_related_union =
        merge_regional_related_artists(&seed_page.related_artists, &us_related);
    if seed_related_union.is_empty() {
        return None;
    }

    let seed_norm = normalize_artist_cmp(&seed_page.name);
    let seed_audience = seed_page.audience;
    let mut seed_graph = SeedAnchoredGraph::new(
        seed_norm.clone(),
        seed_browse_id.to_string(),
        seed_page.name.clone(),
    );
    let seed_union_list: Vec<YtmRelatedArtist> =
        seed_related_union.iter().map(|(ra, _)| ra.clone()).collect();
    seed_graph.ingest_seed_neighbors(&related_to_graph_neighbors(&seed_union_list));

    // Index deterministic ListenBrainz Top-15 neighbors by normalized artist name
    let lb_total = lb_neighbors.len();
    let mut lb_by_norm: HashMap<String, (String, String, usize)> = HashMap::new();
    for lb in lb_neighbors {
        let norm = normalize_artist_cmp(&lb.name);
        if norm.len() < 2 || norm == seed_norm {
            continue;
        }
        lb_by_norm
            .entry(norm)
            .or_insert((lb.mbid, lb.name, lb.rank));
    }
    let lb_injected_total = lb_by_norm.len();

    let mut initial_candidates: Vec<(String, YtmRelatedArtist, bool, Option<String>, Option<usize>)> =
        Vec::new();
    let mut seen_norms: HashSet<String> = HashSet::new();
    for (ra, in_intersection) in seed_related_union {
        if ra
            .subscriber_count
            .is_some_and(|cnt| cnt < MIN_RELATED_ARTIST_AUDIENCE)
        {
            continue;
        }
        let norm = normalize_artist_cmp(&ra.name);
        if norm.len() < 2 || norm == seed_norm || !seen_norms.insert(norm.clone()) {
            continue;
        }
        let (mbid_opt, lb_rank_opt) = match lb_by_norm.remove(&norm) {
            Some((m, _, r)) => (Some(m), Some(r)),
            None => (None, None),
        };
        initial_candidates.push((norm, ra, in_intersection, mbid_opt, lb_rank_opt));
    }

    // Inject remaining ListenBrainz-only Top-15 neighbors as T2 candidates (strictly gated after WD!)
    let mut initial_pending: HashMap<String, PendingCandidate> = HashMap::new();
    for (norm, (mbid, name, rank)) in lb_by_norm {
        initial_pending.insert(
            norm,
            PendingCandidate {
                artist: YtmRelatedArtist {
                    name,
                    browse_id: String::new(),
                    subscriber_count: None,
                },
                mbid: Some(mbid),
                lb_rank: Some(rank),
                lb_total,
                from_lb_only: true,
                needs_t4_backlink: false,
                requires_consensus_min2: false,
                cached_wd_genres: None,
                cached_eval: None,
                discovery_count: 1,
                total_vote_weight: 0.0,
                max_single_vote: 0.0,
            },
        );
    }

    // Verify up to 20 initial seed peers in parallel on Wikidata (using P434 MBID when known!)
    let mut wd_join = tokio::task::JoinSet::new();
    for (norm, ra, in_inter, mbid_opt, lb_rank_opt) in initial_candidates.into_iter().take(20) {
        let p = proxy.clone();
        let pf = perf.clone();
        wd_join.spawn(async move {
            let genres = if let Some(ref mbid) = mbid_opt {
                match crate::tag_providers::fetch_wikidata_artist_genres_by_mbid(
                    mbid, &ra.name, &p, &pf,
                )
                .await
                {
                    crate::tag_providers::WikidataGenreLookup::Found(g) => g,
                    _ => Vec::new(),
                }
            } else {
                crate::tag_providers::fetch_wikidata_artist_genres(&ra.name, &p, &pf).await
            };
            (norm, ra, in_inter, mbid_opt, lb_rank_opt, genres)
        });
    }

    let mut initial_verified: Vec<(
        String,
        YtmRelatedArtist,
        bool,
        Option<String>,
        Option<usize>,
        Vec<String>,
    )> = Vec::new();
    while let Some(res) = wd_join.join_next().await {
        if let Ok(item) = res {
            initial_verified.push(item);
        }
    }

    // Build structured own-vs-neighborhood StationTagProfile from seed's own Wikidata genres
    // + gradual peer fractions from initial verified YTM neighbors.
    let peer_genre_lists: Vec<Vec<String>> = initial_verified
        .iter()
        .map(|(_, _, _, _, _, g)| g.clone())
        .collect();
    let peer_fractions = compute_peer_genre_fractions(&peer_genre_lists);
    let tag_profile = DiscoverRanker::build_station_tag_profile(
        &seed_own_genres,
        &peer_fractions,
        active_tags,
        manual_tags,
    );

    let mut artists: HashMap<String, PoolArtist> = HashMap::new();
    let mut rejected_norms: HashSet<String> = HashSet::new();
    let mut rejected_log: Vec<(String, &'static str)> = Vec::new();
    for (norm, ra, in_inter, mbid_opt, lb_rank_opt, genres) in initial_verified {
        let eval = if genres.is_empty() {
            ArtistGenreEval {
                style_fit: ArtistStyleFit::Unknown,
                specific_own_count: 0,
                matched_real_own_specific: false,
                is_tail_match: false,
                foreign_specific_ratio: 0.0,
                via_bridge_only: false,
                base_genre_pts: 16,
            }
        } else {
            DiscoverRanker::evaluate_artist_style_with_profile(&genres, &tag_profile)
        };
        if eval.style_fit == ArtistStyleFit::Clash {
            if rejected_norms.insert(norm) && rejected_log.len() < 60 {
                rejected_log.push((ra.name.clone(), "clash"));
            }
            continue;
        }
        let graph_meta = seed_graph.metadata_for(&norm).unwrap_or_default();
        artists.insert(
            norm.clone(),
            PoolArtist {
                norm,
                name: ra.name,
                browse_id: ra.browse_id,
                mbid: mbid_opt,
                audience: ra.subscriber_count,
                discovery_count: 1,
                consensus_weight: 0.0,
                in_global_intersection: in_inter,
                in_ytm_seed: true,
                lb_only: false,
                lb_rank: lb_rank_opt,
                lb_total: if lb_rank_opt.is_some() { lb_total } else { 0 },
                wd_genres: genres,
                style_fit: eval.style_fit,
                specific_tag_count: eval.specific_own_count,
                is_tail_match: eval.is_tail_match,
                foreign_specific_ratio: eval.foreign_specific_ratio,
                via_bridge_only: eval.via_bridge_only,
                base_genre_pts: eval.base_genre_pts,
                viral_corrected: false,
                graph_meta,
                expanded: false,
            },
        );
    }

    let verified_count = artists.values().filter(|a| !a.wd_genres.is_empty()).count();
    if verified_count < MIN_VERIFIED_BANDS_FOR_ARTIST_RADIO {
        return None;
    }

    let snapshot: Vec<PoolArtist> = artists.values().cloned().collect();
    let rejected_count = rejected_norms.len();
    let should_spawn = artists.len() < POOL_COLLECT_TARGET;

    let (init_cov_hit, init_cov_tot, init_cov_ratio) = compute_profile_coverage(&snapshot);
    log_live_pool_ranking(
        perf,
        &seed_page.name,
        "init",
        &format!(
            "rejected={} lb_injected={} spawning={} profile_coverage={:.2}({}/{}) tags=[{}]",
            rejected_count,
            lb_injected_total,
            should_spawn,
            init_cov_ratio,
            init_cov_hit,
            init_cov_tot,
            tag_profile.format_log_summary()
        ),
        &snapshot,
    );
    log_rejected_summary(perf, &seed_page.name, "init", &rejected_log);

    {
        if let Ok(mut cache) = artist_pool_cache().lock() {
            if cache.len() >= POOL_CACHE_MAX && !cache.contains_key(&pool_key) {
                if let Some(oldest) = cache
                    .iter()
                    .min_by_key(|(_, st)| st.created_at)
                    .map(|(k, _)| k.clone())
                {
                    cache.remove(&oldest);
                }
            }
            let new_pool = ArtistPoolState {
                seed_browse_id: seed_browse_id.to_string(),
                seed_name: seed_page.name.clone(),
                seed_norm,
                seed_audience,
                tag_profile,
                created_at: Instant::now(),
                artists,
                seed_graph,
                pending_candidates: initial_pending,
                rejected_norms,
                rejected_log,
                probed_count: 0,
                empty_waves: 0,
                worker_running: should_spawn,
                done: !should_spawn,
            };
            if !should_spawn {
                persist_discover_pool_to_disk(&pool_key, &new_pool);
            }
            cache.insert(pool_key.clone(), new_pool);
        }
    }

    if should_spawn {
        spawn_artist_pool_collector(pool_key, gen_id, proxy.clone(), perf.clone());
    }

    let pool_ready = !should_spawn;
    Some((seed_page, snapshot, rejected_count, pool_ready))
}

/// Builds a short, high-precision batch of official Top Hits from the live **Agnostic Artist
/// Ranking** (decoupled from the background 50-artist pool collector). Uses soft repetition decay
/// + 5-track recency cooldown + lazy `"See all"` (45-song) catalog loading.
/// While the background pool is still warming up (`pool_warming == true`), emits a fast safe
/// quick pick (`A->`/`A<->`, `P`/`S` specific, `audience <= seed_audience`) so track `#2` plays
/// immediately without filling `#3..#6` from an incomplete pool.
/// Returns `None` if the seed has no catalog artist page (caller falls back seamlessly to `/next` Mix).
#[allow(clippy::too_many_arguments)]
pub async fn fetch_artist_radio_hits(
    seed_video_id: &str,
    seed_title: Option<&str>,
    seed_artist: Option<&str>,
    active_tags: &[String],
    manual_tags: &[String],
    _rotation_step: usize,
    avoid_artists: &[String],
    recent_artists: &[String],
    exclude_ids: &[String],
    exclude_titles: &[String],
    proxy: &ProxyState,
    perf: &PerfLogger,
) -> Option<ArtistRadioBatch> {
    let t0 = Instant::now();
    let s_title = seed_title.unwrap_or("");
    let s_artist = seed_artist.unwrap_or("");

    // 1. Resolve deterministic seed artist name & browse_id (prefer 0ms cached YTM identity or
    // hydrated disk pool identity!)
    let (seed_artist_name, seed_browse_id) =
        if let Some(ytm_id) = get_cached_ytm_seed_identity(s_title, s_artist) {
            (ytm_id.artist_name, ytm_id.browse_id)
        } else if let Some((hydrated_name, hydrated_bid)) =
            find_hydrated_pool_seed_identity(s_title, s_artist)
        {
            (hydrated_name, hydrated_bid)
        } else {
            let name = crate::tag_providers::get_cached_itunes_artist(s_title, s_artist)
                .and_then(|a| crate::musicbrainz::primary_artist_from_structured(&a))
                .or_else(|| crate::musicbrainz::extract_quick_artist_candidate(s_title, s_artist))
                .or_else(|| crate::musicbrainz::clean_channel_artist(s_artist))?;
            let bid = resolve_ytm_artist_browse_id(&name, proxy).await?;
            (name, bid)
        };

    // 2. Module A: get live artist pool snapshot & ensure parallel background collector is active
    let Some((seed_page_raw, pool_snapshot, rejected_count, pool_ready)) = get_or_init_artist_pool(
        &seed_browse_id,
        &seed_artist_name,
        active_tags,
        manual_tags,
        proxy,
        perf,
    )
    .await
    else {
        perf.log_dev(
            "ytm.artist_radio",
            &format!(
                "miss=no_pool seed={} browse={} ms={}",
                seed_artist_name,
                seed_browse_id,
                t0.elapsed().as_millis()
            ),
        );
        return None;
    };
    let pool_warming = !pool_ready;
    let seed_wants_alt = DiscoverRanker::has_alt_version_marker(s_title);
    let mut allowed_artist_norms: HashSet<String> = pool_snapshot
        .iter()
        .map(|a| normalize_artist_cmp(&a.name))
        .collect();
    allowed_artist_norms.insert(normalize_artist_cmp(&seed_page_raw.name));
    allowed_artist_norms.insert(normalize_artist_cmp(&seed_artist_name));

    let avoid_spaced: Vec<String> = avoid_artists
        .iter()
        .map(|entry| {
            let (ch, ti) = entry.split_once("||").unwrap_or((entry.as_str(), ""));
            normalize_spaced_cmp(&format!("{} {}", ch, ti))
        })
        .filter(|s| s.len() >= 2)
        .collect();
    let exclude_spaced: Vec<String> = exclude_titles
        .iter()
        .map(|t| normalize_spaced_cmp(t))
        .filter(|s| s.len() >= 2)
        .collect();
    let excl_ids: HashSet<&str> = exclude_ids.iter().map(String::as_str).collect();

    // 3. Module B & C: rank pool agnostically, compute 30-track sliding repetition counts &
    //    adaptive recency cooldown (`min(5, N / 3)`), and skip exhausted 45-song catalogs.
    let agnostic_ranked = rank_artists_agnostically(&pool_snapshot);
    let mut playable_ranked: Vec<PoolArtist> = Vec::with_capacity(agnostic_ranked.len());
    for artist in agnostic_ranked {
        let spaced = normalize_spaced_cmp(&artist.name);
        if avoid_spaced
            .iter()
            .any(|av| artist_mentioned_in(av, &spaced))
        {
            continue;
        }
        // Skip artists whose full 45-song catalog is already loaded and completely played
        if let Some(cached_page) = cache_get_page(&artist.browse_id) {
            if cached_page.all_songs_loaded
                && count_fresh_songs(
                    &cached_page,
                    &artist.name,
                    seed_video_id,
                    &excl_ids,
                    exclude_titles,
                ) == 0
            {
                continue;
            }
        }
        playable_ranked.push(artist);
    }

    if playable_ranked.is_empty() {
        return None;
    }

    let eligible_for_cooldown = playable_ranked
        .iter()
        .filter(|a| is_radio_eligible_artist(a))
        .count()
        .max(playable_ranked.len().min(4));
    let cooldown_len = adaptive_radio_cooldown(eligible_for_cooldown);
    let recent30_spaced: Vec<&String> = exclude_spaced.iter().rev().take(30).collect();
    let mut recent_window_spaced: Vec<String> = exclude_spaced
        .iter()
        .rev()
        .take(cooldown_len)
        .cloned()
        .collect();
    if cooldown_len > 0 {
        for entry in recent_artists {
            let (ch, ti) = entry.split_once("||").unwrap_or((entry.as_str(), ""));
            let sp = normalize_spaced_cmp(&format!("{} {}", ch, ti));
            if sp.len() >= 2 && !recent_window_spaced.contains(&sp) {
                recent_window_spaced.push(sp);
            }
        }
    }

    let mut played_counts: HashMap<String, usize> = HashMap::new();
    let mut recent_norms: HashSet<String> = HashSet::new();
    for artist in &playable_ranked {
        let spaced = normalize_spaced_cmp(&artist.name);
        let played = recent30_spaced
            .iter()
            .filter(|ex| artist_mentioned_in(ex, &spaced))
            .count();
        let is_recent = recent_window_spaced
            .iter()
            .any(|rc| artist_mentioned_in(rc, &spaced));
        played_counts.insert(artist.norm.clone(), played);
        if is_recent {
            recent_norms.insert(artist.norm.clone());
        }
    }

    // Log the live Agnostic Ranking in dev mode with tier, play count, and cooldown status
    perf.log_dev(
        "ytm.pool_rank",
        &format!(
            "seed={} stage=select count={}/{} playlist_tracks={}",
            seed_artist_name,
            playable_ranked.len(),
            POOL_TARGET_ACCEPTED,
            exclude_titles.len()
        ),
    );
    let (sel_a_end, sel_b_end) = proportional_tier_bounds(playable_ranked.len());
    for (chunk_idx, chunk) in playable_ranked.chunks(10).enumerate() {
        let start = chunk_idx * 10 + 1;
        let end = start + chunk.len() - 1;
        let row: Vec<String> = chunk
            .iter()
            .enumerate()
            .map(|(i, a)| {
                let rank_pos = start + i;
                let tier_tag = if rank_pos <= sel_a_end {
                    "A"
                } else if rank_pos <= sel_b_end {
                    "B"
                } else {
                    "C"
                };
                let played = played_counts.get(&a.norm).copied().unwrap_or(0);
                let rec = if recent_norms.contains(&a.norm) {
                    ",R"
                } else {
                    ""
                };
                let badge = artist_link_badge(a);
                let badge_suffix = if badge.is_empty() {
                    String::new()
                } else {
                    format!(", {}", badge)
                };
                let bd = agnostic_artist_breakdown(a);
                format!(
                    "{}.{}({}, {}, {}, c{}, {}, p{}{}{})",
                    rank_pos,
                    a.name,
                    tier_tag,
                    bd.total,
                    format_compact_audience(a.audience),
                    a.discovery_count,
                    format_style_fit_label(a.style_fit, bd),
                    played,
                    rec,
                    badge_suffix
                )
            })
            .collect();
        perf.log_dev(
            "ytm.pool_rank",
            &format!("#{}-{}: {}", start, end, row.join(" | ")),
        );
    }

    // Check if the seed artist itself is ready for a spaced return (occupying 1 primary slot).
    // Never return the seed while the pool is still warming up (`pool_warming`).
    let seed_spaced = normalize_spaced_cmp(&seed_page_raw.name);
    let seed_is_recent = recent_window_spaced
        .iter()
        .any(|rc| artist_mentioned_in(rc, &seed_spaced));
    let seed_ready_for_return = !pool_warming && exclude_titles.len() >= 4 && !seed_is_recent;

    let mut rng = make_radio_rng_seed(seed_video_id, exclude_titles.len());
    let picked_bands: Vec<(PoolArtist, RadioTier)> = if pool_warming {
        select_safe_quick_bands(
            &playable_ranked,
            seed_page_raw.audience,
            &played_counts,
            &recent_norms,
            &mut rng,
        )
    } else {
        select_weighted_tier_bands(
            &playable_ranked,
            &played_counts,
            &recent_norms,
            seed_ready_for_return,
            &mut rng,
        )
    };

    // 4. Fetch YTM pages (0ms when already warmed by pool collector!) + lazy "See all" deep hits
    let excl_ids_owned: HashSet<String> = exclude_ids.iter().cloned().collect();
    let excl_titles_owned: Vec<String> = exclude_titles.to_vec();
    let seed_vid_owned = seed_video_id.to_string();

    let mut page_join = tokio::task::JoinSet::new();
    for (idx, (band, _tier)) in picked_bands.iter().enumerate() {
        let bid = band.browse_id.clone();
        let name = band.name.clone();
        let p = proxy.clone();
        let svid = seed_vid_owned.clone();
        let eids = excl_ids_owned.clone();
        let etitles = excl_titles_owned.clone();
        let allowed_norms = allowed_artist_norms.clone();
        page_join.spawn(async move {
            let (resolved_bid, page) = fetch_or_resolve_ytm_artist_page(&bid, &name, &p).await?;
            let id_refs: HashSet<&str> = eids.iter().map(String::as_str).collect();
            let deep = ensure_artist_deep_songs(
                &resolved_bid,
                page,
                &name,
                &svid,
                &id_refs,
                &etitles,
                &allowed_norms,
                seed_wants_alt,
                &p,
            )
            .await;
            Some((idx, resolved_bid, deep))
        });
    }

    let mut fetched_pages: HashMap<usize, YtmArtistPage> = HashMap::new();
    let mut header_updates: Vec<(
        String,
        String,
        String,
        Option<u64>,
        bool,
        Vec<GraphNeighbor>,
    )> = Vec::new();
    while let Some(res) = page_join.join_next().await {
        if let Ok(Some((idx, resolved_bid, page))) = res {
            if let Some((band, _)) = picked_bands.get(idx) {
                let (eff_aud, scaled) =
                    correct_viral_audience(page.audience, seed_page_raw.audience, &page.top_songs);
                header_updates.push((
                    band.norm.clone(),
                    resolved_bid,
                    band.name.clone(),
                    eff_aud,
                    scaled,
                    related_to_graph_neighbors(&page.related_artists),
                ));
            }
            fetched_pages.insert(idx, page);
        }
    }

    // Feed newly discovered browse_ids, viral-corrected header audiences & SeedAnchoredGraph back
    if !header_updates.is_empty() {
        let pool_key = make_pool_key(&seed_browse_id, active_tags, manual_tags);
        if let Ok(mut cache) = artist_pool_cache().lock() {
            if let Some(pool) = cache.get_mut(&pool_key) {
                for (norm, bid, name, aud_opt, scaled, g_neighbors) in header_updates {
                    if !pool.seed_graph.is_validated(&norm) {
                        pool.seed_graph
                            .record_node_neighbors(&norm, &bid, &name, &g_neighbors);
                    }
                    let updated_meta = pool.seed_graph.metadata_for(&norm);
                    if let Some(art) = pool.artists.get_mut(&norm) {
                        if art.browse_id.is_empty() && !bid.is_empty() {
                            art.browse_id = bid;
                        }
                        if scaled {
                            art.audience = aud_opt;
                            art.viral_corrected = true;
                        } else if !art.viral_corrected {
                            art.audience = merge_opt_audience(art.audience, aud_opt);
                        }
                        if let Some(meta) = updated_meta {
                            art.graph_meta = meta;
                            if meta.back_links_to_seed {
                                art.lb_only = false;
                            }
                        }
                    }
                }
            }
        }
    }

    // 5. Emit 1 weighted-chosen hit (from Top 5 remaining fresh hits) per selected artist.
    //    Primary tier slots (A/B/C) get `mix_source_count: 3` so DiscoverRanker preserves our
    //    60/30/10 tier balance while still protecting against remixes/live/duplicates via Backups!
    let mut hits: Vec<RelatedRawHit> = Vec::new();
    let mut picked_band_labels: Vec<String> = Vec::new();

    for (idx, (band, tier)) in picked_bands.iter().enumerate() {
        let Some(page) = fetched_pages.get(&idx) else {
            continue;
        };
        let fresh_songs: Vec<&YtmTopSong> = page
            .top_songs
            .iter()
            .filter(|song| {
                if song.video_id == seed_video_id || excl_ids.contains(song.video_id.as_str()) {
                    return false;
                }
                let dedup_label = format!("{} - {}", band.name, song.title);
                !exclude_titles
                    .iter()
                    .any(|ex| DiscoverRanker::are_duplicate_titles(&dedup_label, ex))
            })
            .collect();
        let Some((chosen_pos, song)) = pick_weighted_fresh_song_filtered(
            &fresh_songs,
            &band.name,
            &allowed_artist_norms,
            seed_wants_alt,
            &mut rng,
        ) else {
            continue;
        };
        picked_band_labels.push(format!(
            "{}({},sc={},hit#{})",
            band.name,
            tier.label(),
            agnostic_artist_score(band),
            chosen_pos + 1
        ));
        let is_backup = *tier == RadioTier::Backup;
        hits.push(RelatedRawHit {
            id: song.video_id.clone(),
            title: song.title.clone(),
            channel: band.name.clone(),
            duration: song.duration,
            is_live: false,
            is_topic_channel: song.is_audio_track,
            is_verified_artist: true,
            has_structured_artist: true,
            view_count: song.view_count.or(Some(2_000_000)),
            from_mix: true,
            from_sidebar: false,
            from_anchor_mix: !is_backup,
            from_peer_mix: is_backup,
            mix_source_count: if is_backup { 1 } else { 3 },
            from_tag_search: false,
            mix_rank: if is_backup { 12 + idx } else { idx },
            detected_tags: band.wd_genres.clone(),
            category: Some("Music".to_string()),
        });
    }

    // 6. Spaced seed artist return (occupying 1 Tier A slot with weighted Top 5 hit selection
    //    and lazy 45-song deep catalog loading).
    if seed_ready_for_return {
        let seed_page = ensure_artist_deep_songs(
            &seed_browse_id,
            seed_page_raw,
            &seed_artist_name,
            seed_video_id,
            &excl_ids,
            exclude_titles,
            &allowed_artist_norms,
            seed_wants_alt,
            proxy,
        )
        .await;
        let seed_wd = crate::tag_providers::get_cached_artist_genres(&seed_page.name)
            .unwrap_or_default();
        let fresh_seed_songs: Vec<&YtmTopSong> = seed_page
            .top_songs
            .iter()
            .filter(|song| {
                if song.video_id == seed_video_id || excl_ids.contains(song.video_id.as_str()) {
                    return false;
                }
                let dedup_label = format!("{} - {}", seed_page.name, song.title);
                !exclude_titles
                    .iter()
                    .any(|ex| DiscoverRanker::are_duplicate_titles(&dedup_label, ex))
            })
            .collect();
        if let Some((chosen_pos, song)) = pick_weighted_fresh_song_filtered(
            &fresh_seed_songs,
            &seed_page.name,
            &allowed_artist_norms,
            seed_wants_alt,
            &mut rng,
        ) {
            picked_band_labels.push(format!("{}(Seed,hit#{})", seed_page.name, chosen_pos + 1));
            hits.push(RelatedRawHit {
                id: song.video_id.clone(),
                title: song.title.clone(),
                channel: seed_page.name.clone(),
                duration: song.duration,
                is_live: false,
                is_topic_channel: song.is_audio_track,
                is_verified_artist: true,
                has_structured_artist: true,
                view_count: song.view_count.or(Some(5_000_000)),
                from_mix: true,
                from_sidebar: false,
                from_anchor_mix: true,
                from_peer_mix: false,
                mix_source_count: 3,
                from_tag_search: false,
                mix_rank: 0,
                detected_tags: seed_wd,
                category: Some("Music".to_string()),
            });
        }
    }

    perf.log_dev(
        "ytm.artist_radio",
        &format!(
            "seed={} browse={} pool={} warming={} rejected={} picked=[{}] seed_return={} songs={} ms={}",
            seed_artist_name,
            seed_browse_id,
            pool_snapshot.len(),
            pool_warming,
            rejected_count,
            picked_band_labels.join(","),
            seed_ready_for_return,
            hits.len(),
            t0.elapsed().as_millis()
        ),
    );

    if hits.is_empty() {
        None
    } else {
        Some(ArtistRadioBatch { hits, pool_warming })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ytm_artist_search_and_artist_page_top_songs_and_related_bands() {
        let search_json = json!({
            "contents": {
                "tabbedSearchResultsRenderer": {
                    "tabs": [{
                        "tabRenderer": {
                            "content": {
                                "sectionListRenderer": {
                                    "contents": [{
                                        "musicCardShelfRenderer": {
                                            "title": {
                                                "runs": [{
                                                    "text": "Linkin Park",
                                                    "navigationEndpoint": {
                                                        "browseEndpoint": {
                                                            "browseId": "UCZU9T1ceaOgwfLRq7OKFU4Q",
                                                            "browseEndpointContextSupportedConfigs": {
                                                                "browseEndpointContextMusicConfig": {
                                                                    "pageType": "MUSIC_PAGE_TYPE_ARTIST"
                                                                }
                                                            }
                                                        }
                                                    }
                                                }]
                                            }
                                        }
                                    }]
                                }
                            }
                        }
                    }]
                }
            }
        });
        assert_eq!(
            parse_ytm_artist_search_browse_id(&search_json, "LINKIN PARK").as_deref(),
            Some("UCZU9T1ceaOgwfLRq7OKFU4Q")
        );
        // Strict search accepts exact normalized match and rejects unrelated homonyms
        assert_eq!(
            parse_ytm_artist_search_browse_id_strict(&search_json, "LINKIN PARK").as_deref(),
            Some("UCZU9T1ceaOgwfLRq7OKFU4Q")
        );
        assert_eq!(
            parse_ytm_artist_search_browse_id_strict(&search_json, "Pantera"),
            None
        );

        let browse_json = json!({
            "header": {
                "musicImmersiveHeaderRenderer": {
                    "title": { "runs": [{ "text": "Linkin Park" }] }
                }
            },
            "contents": {
                "singleColumnBrowseResultsRenderer": {
                    "tabs": [{
                        "tabRenderer": {
                            "content": {
                                "sectionListRenderer": {
                                    "contents": [
                                        {
                                            "musicShelfRenderer": {
                                                "contents": [{
                                                    "musicResponsiveListItemRenderer": {
                                                        "playlistItemData": { "videoId": "eVTXPUF4Oz4" },
                                                        "flexColumns": [
                                                            {
                                                                "musicResponsiveListItemFlexColumnRenderer": {
                                                                    "text": { "runs": [{ "text": "In the End" }] }
                                                                }
                                                            },
                                                            {
                                                                "musicResponsiveListItemFlexColumnRenderer": {
                                                                    "text": { "runs": [{ "text": "2.4B plays" }] }
                                                                }
                                                            }
                                                        ]
                                                    }
                                                }]
                                            }
                                        },
                                        {
                                            "musicCarouselShelfRenderer": {
                                                "contents": [
                                                    {
                                                        "musicTwoRowItemRenderer": {
                                                            "title": { "runs": [{ "text": "Korn" }] },
                                                            "subtitle": { "runs": [{ "text": "4.8M subscribers" }] },
                                                            "navigationEndpoint": {
                                                                "browseEndpoint": {
                                                                    "browseId": "UCkorn12345678",
                                                                    "browseEndpointContextSupportedConfigs": {
                                                                        "browseEndpointContextMusicConfig": {
                                                                            "pageType": "MUSIC_PAGE_TYPE_ARTIST"
                                                                        }
                                                                    }
                                                                }
                                                            }
                                                        }
                                                    },
                                                    {
                                                        "musicTwoRowItemRenderer": {
                                                            "title": { "runs": [{ "text": "Meteora" }] },
                                                            "navigationEndpoint": {
                                                                "browseEndpoint": {
                                                                    "browseId": "MPREb_album123",
                                                                    "browseEndpointContextSupportedConfigs": {
                                                                        "browseEndpointContextMusicConfig": {
                                                                            "pageType": "MUSIC_PAGE_TYPE_ALBUM"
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
                                }
                            }
                        }
                    }]
                }
            }
        });

        let page = parse_ytm_artist_page(&browse_json, "UCZU9T1ceaOgwfLRq7OKFU4Q", "Linkin Park")
            .expect("should parse artist page");
        assert_eq!(page.name, "Linkin Park");
        assert_eq!(page.top_songs.len(), 1);
        assert_eq!(page.top_songs[0].video_id, "eVTXPUF4Oz4");
        assert_eq!(page.top_songs[0].title, "In the End");
        assert_eq!(page.top_songs[0].view_count, Some(2_400_000_000));
        assert!(page.top_songs[0].is_audio_track);
        // Must ONLY collect MUSIC_PAGE_TYPE_ARTIST items, skipping albums like "Meteora"
        assert_eq!(page.related_artists.len(), 1);
        assert_eq!(page.related_artists[0].name, "Korn");
        assert_eq!(page.related_artists[0].browse_id, "UCkorn12345678");
        assert_eq!(page.related_artists[0].subscriber_count, Some(4_800_000));
    }

    #[test]
    fn evaluates_artist_style_hierarchy_and_rejects_clashes() {
        let active = vec![
            "nu metal".to_string(),
            "alternative rock".to_string(),
            "2000s".to_string(),
        ];
        assert_eq!(
            DiscoverRanker::evaluate_artist_style(&["nu metal".into(), "alternative metal".into()], &active, &[]),
            ArtistStyleFit::Primary
        );
        assert_eq!(
            DiscoverRanker::evaluate_artist_style(&["alternative rock".into(), "post-grunge".into()], &active, &[]),
            ArtistStyleFit::Secondary
        );
        assert_eq!(
            DiscoverRanker::evaluate_artist_style(&["hard rock".into(), "glam metal".into()], &active, &[]),
            ArtistStyleFit::Compatible
        );
        assert_eq!(
            DiscoverRanker::evaluate_artist_style(&["dancehall".into(), "reggae".into()], &active, &[]),
            ArtistStyleFit::Clash
        );

        // Metal stations keep hard-rock/metal peers while strictly rejecting 80s synthpop /
        // pop-rock / new-wave drift (Alphaville, Cutting Crew, Starship)!
        let metallica = vec![
            "heavy metal".to_string(),
            "thrash metal".to_string(),
            "80s".to_string(),
        ];
        assert_eq!(
            DiscoverRanker::evaluate_artist_style(&["hard rock".into(), "heavy metal".into()], &metallica, &[]),
            ArtistStyleFit::Primary
        );
        assert_eq!(
            DiscoverRanker::evaluate_artist_style(&["grunge".into(), "hard rock".into()], &metallica, &[]),
            ArtistStyleFit::Compatible
        );
        assert_eq!(
            DiscoverRanker::evaluate_artist_style(&["synthpop".into()], &metallica, &[]),
            ArtistStyleFit::Clash
        );
        assert_eq!(
            DiscoverRanker::evaluate_artist_style(&["pop rock".into()], &metallica, &[]),
            ArtistStyleFit::Clash
        );
        assert_eq!(
            DiscoverRanker::evaluate_artist_style(&["new wave".into(), "rock".into()], &metallica, &[]),
            ArtistStyleFit::Clash
        );

        // Anti-dilution on sprawling Wikidata lists (>= 5 genres): RHCP has `heavy metal` buried
        // at index 5 of 8 -> demoted to Secondary (and 0 core specific matches), while core
        // metal bands (<= 4 genres or match in top 3) stay Primary!
        let rhcp_genres: Vec<String> = vec![
            "alternative rock",
            "funk rock",
            "jazz fusion",
            "classic rock",
            "rock",
            "heavy metal",
            "funk metal",
            "hard rock",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert_eq!(
            DiscoverRanker::evaluate_artist_style(&rhcp_genres, &metallica, &[]),
            ArtistStyleFit::Secondary
        );
        assert_eq!(
            count_specific_station_tag_matches(&rhcp_genres, &metallica, &[]),
            0
        );
        let soad_genres: Vec<String> = vec!["alternative metal", "nu metal", "heavy metal", "hard rock"]
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(
            DiscoverRanker::evaluate_artist_style(&soad_genres, &metallica, &[]),
            ArtistStyleFit::Primary
        );
    }

    #[test]
    fn resolves_chaotic_youtube_handles_and_titles_with_coherence_gate() {
        let laura_search = json!({
            "contents": {
                "tabbedSearchResultsRenderer": {
                    "tabs": [{
                        "tabRenderer": {
                            "content": {
                                "sectionListRenderer": {
                                    "contents": [{
                                        "musicCardShelfRenderer": {
                                            "title": {
                                                "runs": [{
                                                    "text": "Emergencia de amor",
                                                    "navigationEndpoint": {
                                                        "watchEndpoint": { "videoId": "cMA52vFFnBk" }
                                                    }
                                                }]
                                            },
                                            "subtitle": {
                                                "runs": [
                                                    { "text": "Song" },
                                                    { "text": " • " },
                                                    {
                                                        "text": "Laura Pausini",
                                                        "navigationEndpoint": {
                                                            "browseEndpoint": {
                                                                "browseId": "UCntqFi4oxous_4tFoNWTfVQ",
                                                                "browseEndpointContextSupportedConfigs": {
                                                                    "browseEndpointContextMusicConfig": {
                                                                        "pageType": "MUSIC_PAGE_TYPE_ARTIST"
                                                                    }
                                                                }
                                                            }
                                                        }
                                                    }
                                                ]
                                            }
                                        }
                                    }]
                                }
                            }
                        }
                    }]
                }
            }
        });
        let id = parse_ytm_seed_identity(&laura_search, "Emergencia de amor", "laurapausinitv")
            .expect("should resolve laurapausinitv handle to Laura Pausini");
        assert_eq!(id.artist_name, "Laura Pausini");
        assert_eq!(id.browse_id, "UCntqFi4oxous_4tFoNWTfVQ");
        assert_eq!(id.song_title.as_deref(), Some("Emergencia de amor"));

        // Must reject unrelated pop result when testing an obscure anime OST
        assert!(
            parse_ytm_seed_identity(&laura_search, "Hunter x Hunter OST Kingdom of Predators", "AnimeOST")
                .is_none()
        );

        // Single-quoted K-pop lyrics title builds clean query without fan channel
        assert_eq!(
            build_ytm_seed_search_query(
                "Stray Kids '락 (樂) (LALALALA)' Lyrics (Color Coded Lyrics)",
                "ColorCodedFan"
            ),
            "Stray Kids 락 (樂) (LALALALA)"
        );
        // Official handle on bare song title keeps handle so YTM resolves the artist
        assert_eq!(
            build_ytm_seed_search_query("Emergencia de amor", "laurapausinitv"),
            "laurapausinitv Emergencia de amor"
        );
    }

    #[test]
    fn computes_peer_genre_consensus_without_single_band_noise() {
        // Laura Pausini real peer Wikidata genres: 5/7 say "pop latino", only 1 says "rock"/"flamenco"
        let laura_peers = vec![
            vec!["pop latino".to_string()],
            vec!["pop latino".to_string(), "pop".to_string(), "flamenco".to_string()],
            vec!["pop latino".to_string()],
            vec!["pop".to_string(), "pop latino".to_string(), "ballad".to_string()],
            vec!["pop latino".to_string()],
            vec!["pop".to_string()],
            vec!["rock".to_string()],
        ];
        let laura_cons = compute_peer_genre_consensus(&laura_peers);
        assert_eq!(laura_cons[0], ("pop latino".to_string(), 3));
        assert!(!laura_cons.iter().any(|(t, _)| t == "rock" || t == "flamenco"));

        // Brand-new artist with < 3 verified peer bands (Santos Bravos case): returns empty
        let noisy_peers: Vec<Vec<String>> = vec![vec![], vec![], vec!["pop".to_string()]];
        assert!(compute_peer_genre_consensus(&noisy_peers).is_empty());

        // YTM /next structured year parsing ("Laura Pausini • Mi Respuesta • 1998" -> "90s")
        let ytm_next = json!({
            "contents": {
                "singleColumnMusicWatchNextResultsRenderer": {
                    "playlistPanelVideoRenderer": {
                        "videoId": "cMA52vFFnBk",
                        "longBylineText": {
                            "runs": [
                                { "text": "Laura Pausini" },
                                { "text": " • " },
                                { "text": "Mi Respuesta" },
                                { "text": " • " },
                                { "text": "1998" }
                            ]
                        }
                    }
                }
            }
        });
        assert_eq!(parse_ytm_next_track_decade(&ytm_next).as_deref(), Some("90s"));

        // Regional ES U US union puts ES ∩ US intersection artists first and deduplicates cleanly
        let es_list = vec![
            YtmRelatedArtist {
                name: "Nek".into(),
                browse_id: "UCnek000000000001".into(),
                subscriber_count: Some(2_600_000),
            },
            YtmRelatedArtist {
                name: "Alejandro Sanz".into(),
                browse_id: "UCsanz00000000001".into(),
                subscriber_count: None,
            },
        ];
        let us_list = vec![
            YtmRelatedArtist {
                name: "Alejandro Sanz".into(),
                browse_id: "UCsanz00000000001".into(),
                subscriber_count: Some(15_200_000),
            },
            YtmRelatedArtist {
                name: "Sin Bandera".into(),
                browse_id: "UCsinband00000001".into(),
                subscriber_count: Some(8_200_000),
            },
        ];
        let merged = merge_regional_related_artists(&es_list, &us_list);
        assert_eq!(merged.len(), 3);
        assert_eq!(merged[0].0.name, "Alejandro Sanz");
        assert!(merged[0].1);
        assert_eq!(merged[0].0.subscriber_count, Some(15_200_000));
        assert_eq!(merged[1].0.name, "Nek");
        assert!(!merged[1].1);
        assert_eq!(merged[2].0.name, "Sin Bandera");
        assert!(!merged[2].1);
    }

    #[test]
    fn parses_spanish_monthly_users_header_audience_and_deep_songs_target() {
        let es_page = json!({
            "header": {
                "musicImmersiveHeaderRenderer": {
                    "title": { "runs": [{ "text": "System Of A Down" }] },
                    "monthlyListenerCount": { "runs": [{ "text": "24,5 mill. usuarios mensuales" }] }
                }
            },
            "contents": {
                "singleColumnBrowseResultsRenderer": {
                    "tabs": [{
                        "tabRenderer": {
                            "content": {
                                "sectionListRenderer": {
                                    "contents": [
                                        {
                                            "musicShelfRenderer": {
                                                "contents": [{
                                                    "musicResponsiveListItemRenderer": {
                                                        "playlistItemData": { "videoId": "CSvFpBOe8eY" },
                                                        "flexColumns": [{
                                                            "musicResponsiveListItemFlexColumnRenderer": {
                                                                "text": { "runs": [{ "text": "Chop Suey!" }] }
                                                            }
                                                        }]
                                                    }
                                                }],
                                                "bottomEndpoint": {
                                                    "browseEndpoint": {
                                                        "browseId": "VLOLAK5uy_n0123456789abcdef",
                                                        "params": "ggMCCAI%3D"
                                                    }
                                                }
                                            }
                                        },
                                        {
                                            "musicCarouselShelfRenderer": {
                                                "contents": [{
                                                    "musicTwoRowItemRenderer": {
                                                        "title": { "runs": [{ "text": "Static-X" }] },
                                                        "subtitle": { "runs": [{ "text": "2,8\u{a0}mill. usuarios mensuales" }] },
                                                        "navigationEndpoint": {
                                                            "browseEndpoint": {
                                                                "browseId": "UCstaticx123456",
                                                                "browseEndpointContextSupportedConfigs": {
                                                                    "browseEndpointContextMusicConfig": {
                                                                        "pageType": "MUSIC_PAGE_TYPE_ARTIST"
                                                                    }
                                                                }
                                                            }
                                                        }
                                                    }
                                                }]
                                            }
                                        }
                                    ]
                                }
                            }
                        }
                    }]
                }
            }
        });

        let mut page = parse_ytm_artist_page(&es_page, "UC7-YMmG0EwABLW019lith6Q", "SOAD")
            .expect("should parse Spanish YTM artist page");
        assert_eq!(page.audience, Some(24_500_000));
        assert_eq!(page.related_artists.len(), 1);
        assert_eq!(page.related_artists[0].name, "Static-X");
        assert_eq!(page.related_artists[0].subscriber_count, Some(2_800_000));
        assert!(!page.all_songs_loaded);
        assert_eq!(
            page.all_songs_target,
            Some((
                "VLOLAK5uy_n0123456789abcdef".to_string(),
                Some("ggMCCAI%3D".to_string())
            ))
        );

        // Merging deep songs deduplicates existing hits and caps at MAX_DEEP_TOP_SONGS (45)
        let extra: Vec<YtmTopSong> = (0..60)
            .map(|i| YtmTopSong {
                video_id: if i == 0 {
                    "CSvFpBOe8eY".to_string()
                } else {
                    format!("vidSong{:04}", i)
                },
                title: format!("Hit {}", i),
                duration: Some(210.0),
                view_count: Some(1_000_000),
                is_audio_track: true,
                co_artists: Vec::new(),
            })
            .collect();
        merge_deep_top_songs(&mut page, extra);
        assert!(page.all_songs_loaded);
        assert_eq!(page.top_songs.len(), MAX_DEEP_TOP_SONGS);
        assert_eq!(page.top_songs[0].video_id, "CSvFpBOe8eY");
    }

    #[test]
    fn smooth_audience_and_agnostic_ranker_are_honest_and_depth_free() {
        // Strictly monotonic smooth scale: higher audience never scores lower, megastars don't
        // crush multi-million genre pillars, and tiny acts stay well below established icons.
        let s20k = smooth_audience_score(Some(20_000));
        let s50k = smooth_audience_score(Some(50_000));
        let s3m = smooth_audience_score(Some(3_000_000));
        let s15m = smooth_audience_score(Some(15_000_000));
        let s50m = smooth_audience_score(Some(50_000_000));
        assert!(s50m > s15m && s15m > s3m && s3m > s50k && s50k > s20k);
        assert!(s3m - s50k > s50m - s3m);

        // Pending queue priority puts major icons (50M, w=0) far ahead of tiny acts (24K, w=1.0),
        // and elevates Top ListenBrainz candidates (rank 0) ahead of tiny YTM noise even before audience resolves.
        assert!(
            pending_candidate_priority(Some(50_000_000), 0.0, None, 0)
                > pending_candidate_priority(Some(24_000), 1.0, None, 0)
        );
        assert!(
            pending_candidate_priority(Some(15_000_000), 0.0, None, 0)
                > pending_candidate_priority(Some(50_000), 1.0, None, 0)
        );
        assert!(
            pending_candidate_priority(None, 0.0, Some(0), 25)
                > pending_candidate_priority(Some(50_000), 0.0, None, 0)
        );

        // Agnostic ranker puts genre pillars discovered anywhere above minor/unknown acts,
        // gives a +10 multi-subgenre bonus when matching 2+ specific station tags, and treats
        // Secondary matches on specific station subgenres (e.g. `nu metal` on SOAD) ahead of
        // generic umbrella (`alternative rock`) acts.
        let pool = vec![
            PoolArtist {
                norm: "unknownband".into(),
                name: "Unknown Band".into(),
                browse_id: "UCunk000000001".into(),
                mbid: None,
                audience: Some(200_000),
                discovery_count: 1,
                consensus_weight: 0.0,
                in_global_intersection: true,
                in_ytm_seed: true,
                lb_only: false,
                lb_rank: None,
                lb_total: 0,
                wd_genres: vec![],
                style_fit: ArtistStyleFit::Unknown,
                specific_tag_count: 0,
                is_tail_match: false,
                foreign_specific_ratio: 0.0,
                via_bridge_only: false,
                base_genre_pts: 16,
                viral_corrected: false,
                graph_meta: SeedGraphNodeMeta::default(),
                expanded: false,
            },
            PoolArtist {
                norm: "tinynumetal".into(),
                name: "Tiny Nu Metal".into(),
                browse_id: "UCtiny00000001".into(),
                mbid: None,
                audience: Some(50_000),
                discovery_count: 1,
                consensus_weight: 0.0,
                in_global_intersection: false,
                in_ytm_seed: false,
                lb_only: false,
                lb_rank: None,
                lb_total: 0,
                wd_genres: vec!["nu metal".into()],
                style_fit: ArtistStyleFit::Primary,
                specific_tag_count: 1,
                is_tail_match: false,
                foreign_specific_ratio: 0.0,
                via_bridge_only: false,
                base_genre_pts: 100,
                viral_corrected: false,
                graph_meta: SeedGraphNodeMeta::default(),
                expanded: false,
            },
            PoolArtist {
                norm: "rhcp".into(),
                name: "Red Hot Chili Peppers".into(),
                browse_id: "UCrhcp00000001".into(),
                mbid: None,
                audience: Some(52_000_000),
                discovery_count: 1,
                consensus_weight: 0.0,
                in_global_intersection: false,
                in_ytm_seed: false,
                lb_only: false,
                lb_rank: None,
                lb_total: 0,
                wd_genres: vec!["alternative rock".into()],
                style_fit: ArtistStyleFit::Secondary,
                specific_tag_count: 0,
                is_tail_match: false,
                foreign_specific_ratio: 0.0,
                via_bridge_only: false,
                base_genre_pts: 72,
                viral_corrected: false,
                graph_meta: SeedGraphNodeMeta::default(),
                expanded: false,
            },
            PoolArtist {
                norm: "staticx".into(),
                name: "Static-X".into(),
                browse_id: "UCstaticx00001".into(),
                mbid: None,
                audience: Some(2_000_000),
                discovery_count: 2,
                consensus_weight: 1.0,
                in_global_intersection: false,
                in_ytm_seed: false,
                lb_only: false,
                lb_rank: None,
                lb_total: 0,
                wd_genres: vec!["nu metal".into()],
                style_fit: ArtistStyleFit::Secondary,
                specific_tag_count: 1,
                is_tail_match: false,
                foreign_specific_ratio: 0.0,
                via_bridge_only: false,
                base_genre_pts: 96,
                viral_corrected: false,
                graph_meta: SeedGraphNodeMeta::default(),
                expanded: false,
            },
            PoolArtist {
                norm: "pod".into(),
                name: "P.O.D.".into(),
                browse_id: "UCpod000000001".into(),
                mbid: None,
                audience: Some(3_500_000),
                discovery_count: 4,
                consensus_weight: 3.0,
                in_global_intersection: false,
                in_ytm_seed: false,
                lb_only: false,
                lb_rank: None,
                lb_total: 0,
                wd_genres: vec!["nu metal".into()],
                style_fit: ArtistStyleFit::Primary,
                specific_tag_count: 1,
                is_tail_match: false,
                foreign_specific_ratio: 0.0,
                via_bridge_only: false,
                base_genre_pts: 100,
                viral_corrected: false,
                graph_meta: SeedGraphNodeMeta::default(),
                expanded: false,
            },
            PoolArtist {
                norm: "linkinpark".into(),
                name: "Linkin Park".into(),
                browse_id: "UClp0000000001".into(),
                mbid: None,
                audience: Some(50_000_000),
                discovery_count: 4,
                consensus_weight: 3.5,
                in_global_intersection: true,
                in_ytm_seed: true,
                lb_only: false,
                lb_rank: None,
                lb_total: 0,
                wd_genres: vec!["alternative metal".into(), "nu metal".into()],
                style_fit: ArtistStyleFit::Primary,
                specific_tag_count: 2,
                is_tail_match: false,
                foreign_specific_ratio: 0.0,
                via_bridge_only: false,
                base_genre_pts: 110,
                viral_corrected: false,
                graph_meta: SeedGraphNodeMeta::default(),
                expanded: false,
            },
            PoolArtist {
                norm: "clashedpop".into(),
                name: "Clashed Pop".into(),
                browse_id: "UCclash0000001".into(),
                mbid: None,
                audience: Some(90_000_000),
                discovery_count: 5,
                consensus_weight: 4.0,
                in_global_intersection: true,
                in_ytm_seed: true,
                lb_only: false,
                lb_rank: None,
                lb_total: 0,
                wd_genres: vec!["reggaeton".into()],
                style_fit: ArtistStyleFit::Clash,
                specific_tag_count: 0,
                is_tail_match: false,
                foreign_specific_ratio: 0.0,
                via_bridge_only: false,
                base_genre_pts: -999,
                viral_corrected: false,
                graph_meta: SeedGraphNodeMeta::default(),
                expanded: false,
            },
        ];

        let ranked = rank_artists_agnostically(&pool);
        assert_eq!(ranked.len(), 6);
        assert_eq!(ranked[0].name, "Linkin Park");
        assert_eq!(ranked[1].name, "P.O.D.");
        assert_eq!(ranked[2].name, "Static-X");
        assert_eq!(ranked[3].name, "Red Hot Chili Peppers");
        assert_eq!(ranked[4].name, "Tiny Nu Metal");
        assert_eq!(ranked[5].name, "Unknown Band");

        // ListenBrainz + YTM shared cap: never exceeds 30 pts, awards +4 for YTM∩LB cross-source,
        // and distinguishes ~A? (Pending, +5 neutral) from ~Ax (NoDirectEdge, 0).
        let mut megadeth = ranked[0].clone();
        megadeth.in_global_intersection = true; // +4
        megadeth.in_ytm_seed = true;
        megadeth.graph_meta = SeedGraphNodeMeta {
            status: NodeStatus::Accepted,
            direct_from_seed: true,
            back_links_to_seed: true,
            mutual_with_seed: true, // +18
            discovery_depth: 1,
        };
        megadeth.lb_rank = Some(0); // +12 +4 cross = raw 38 -> capped at 30
        megadeth.lb_total = 15;
        assert_eq!(agnostic_artist_breakdown(&megadeth).seed_link_pts, 30);
        assert_eq!(artist_link_badge(&megadeth), "A<->+LB");

        let mut lb_only = ranked[3].clone();
        lb_only.in_global_intersection = false;
        lb_only.in_ytm_seed = false;
        lb_only.graph_meta = SeedGraphNodeMeta::default(); // Pending (~A? = +5)
        lb_only.lb_rank = Some(0); // +12
        lb_only.lb_total = 15;
        assert_eq!(agnostic_artist_breakdown(&lb_only).seed_link_pts, 17);
        assert_eq!(artist_link_badge(&lb_only), "~A?+LB");

        lb_only.graph_meta.status = NodeStatus::NoDirectEdge; // Checked negative (~Ax = 0)
        assert_eq!(agnostic_artist_breakdown(&lb_only).seed_link_pts, 12);
        assert_eq!(artist_link_badge(&lb_only), "~Ax+LB");

        // Collector stopping conditions
        assert!(!should_stop_pool_collector(20, 12, 0, 10));
        assert!(should_stop_pool_collector(POOL_TARGET_ACCEPTED, 12, 0, 10));
        assert!(should_stop_pool_collector(20, POOL_MAX_PROBED, 0, 10));
        assert!(should_stop_pool_collector(20, 12, POOL_MAX_EMPTY_WAVES, 10));
        assert!(should_stop_pool_collector(20, 12, 0, 0));
    }

    #[test]
    fn weighted_tier_selector_balances_60_30_10_respects_cooldown_and_rotates_top5_hits() {
        // Weighted diminishing consensus check: Primary peer votes outweigh fringe Compatible
        // clusters, and cap cleanly at +12.
        assert_eq!(smooth_weighted_consensus_score(0.0), 0);
        let primary_peer_score = smooth_weighted_consensus_score(2.0);
        let three_fringe_peers_score = smooth_weighted_consensus_score(0.75);
        assert!(primary_peer_score > three_fringe_peers_score);
        assert_eq!(smooth_weighted_consensus_score(5.0), 12);
        assert_eq!(smooth_weighted_consensus_score(15.0), 12);

        let ranked: Vec<PoolArtist> = (0..50)
            .map(|i| PoolArtist {
                norm: format!("band{:02}", i),
                name: format!("Band {:02}", i),
                browse_id: format!("UCband{:010}", i),
                mbid: None,
                audience: Some((50 - i as u64) * 500_000),
                discovery_count: 2,
                consensus_weight: 1.0,
                in_global_intersection: i < 5,
                in_ytm_seed: i < 10,
                lb_only: false,
                lb_rank: None,
                lb_total: 0,
                wd_genres: vec!["nu metal".into()],
                style_fit: if i < 20 {
                    ArtistStyleFit::Primary
                } else if i < 42 {
                    ArtistStyleFit::Secondary
                } else {
                    ArtistStyleFit::Compatible
                },
                // Ranks 30..42 qualify as Tier C gems (specific subgenre); ranks 42..50 are fringe!
                specific_tag_count: if i < 42 { 1 } else { 0 },
                is_tail_match: false,
                foreign_specific_ratio: 0.0,
                via_bridge_only: false,
                base_genre_pts: if i < 20 {
                    100
                } else if i < 42 {
                    96
                } else {
                    42
                },
                viral_corrected: false,
                graph_meta: SeedGraphNodeMeta::default(),
                expanded: true,
            })
            .collect();

        let played: HashMap<String, usize> = HashMap::new();
        let mut recent: HashSet<String> = HashSet::new();
        recent.insert("band00".into());
        recent.insert("band01".into());
        recent.insert("band12".into());

        // 1. N = 50 (42 eligible + 8 unanchored fringe Compatible at #43..#50):
        //    - Unanchored Compatible tail bands MUST get 0% playback (intrinsic filter).
        //    - Cooldown artists MUST be skipped.
        //    - Top 12 / Mid 18 / Tail shares follow smooth monotonic exponential decay.
        let mut rng = 0x1234_5678_9abc_def0u64;
        let mut hits_by_rank = vec![0usize; 50];
        let mut count_a = 0usize;
        let mut count_b = 0usize;
        let mut count_c = 0usize;
        for _ in 0..2000 {
            let batch = select_weighted_tier_bands(&ranked, &played, &recent, false, &mut rng);
            assert_eq!(batch.len(), 6);
            let mut seen = HashSet::new();
            for (art, tier) in &batch {
                assert!(seen.insert(art.norm.clone()));
                assert!(!recent.contains(&art.norm));
                assert!(
                    is_radio_eligible_artist(art),
                    "ineligible fringe band {} must never be picked",
                    art.name
                );
                let idx: usize = art.norm.trim_start_matches("band").parse().unwrap();
                match tier {
                    RadioTier::A => {
                        count_a += 1;
                        hits_by_rank[idx] += 1;
                    }
                    RadioTier::B => {
                        count_b += 1;
                        hits_by_rank[idx] += 1;
                    }
                    RadioTier::C => {
                        count_c += 1;
                        hits_by_rank[idx] += 1;
                    }
                    RadioTier::Backup => {}
                }
            }
        }
        // Unanchored fringe bands (#42..#49) must have EXACTLY 0 hits
        assert!(
            hits_by_rank[42..50].iter().all(|&c| c == 0),
            "unanchored Compatible fringe tail must get 0 hits: {:?}",
            &hits_by_rank[42..50]
        );
        let total = (count_a + count_b + count_c) as f64;
        let pct_a = count_a as f64 / total;
        let pct_b = count_b as f64 / total;
        let pct_c = count_c as f64 / total;
        // With 42 eligible and 2 of Top 12 on cooldown, Top 12 ~48-60%, Mid ~30-40%, Tail ~6-15%
        assert!((0.46..=0.62).contains(&pct_a), "Top 12 share out of range: {:.3}", pct_a);
        assert!((0.28..=0.44).contains(&pct_b), "Mid share out of range: {:.3}", pct_b);
        assert!((0.05..=0.16).contains(&pct_c), "Tail share out of range: {:.3}", pct_c);
        // Strict monotonicity: #15 in mid MUST play MORE often than #35 in tail (no Tier C inflation!)
        assert!(
            hits_by_rank[15] > hits_by_rank[35],
            "rank #16 ({}) must strictly exceed tail #36 ({})",
            hits_by_rank[15],
            hits_by_rank[35]
        );

        // 2. N = 32 (Álex Ubago scale): zero boundary cliff between #8 (idx 7) and #9 (idx 8)!
        let ranked_32: Vec<PoolArtist> = ranked[..32].to_vec();
        let batch_32 = select_weighted_tier_bands(&ranked_32, &played, &HashSet::new(), false, &mut rng);
        assert_eq!(batch_32.len(), 6);
        let w7 = smooth_rank_weight(7, 32, 0);
        let w8 = smooth_rank_weight(8, 32, 0);
        let cliff_ratio = w7 / w8;
        assert!(
            cliff_ratio < 1.15 && cliff_ratio > 1.0,
            "#8/#9 ratio must be smooth (~1.11), got {:.3}",
            cliff_ratio
        );

        // 3. N = 15 (small pool): tau floor = 8.0 prevents 60% over-concentration in Top 4!
        let sum_15: f64 = (0..15).map(|i| smooth_rank_weight(i, 15, 0)).sum();
        let top4_15: f64 = (0..4).map(|i| smooth_rank_weight(i, 15, 0)).sum();
        let top4_share = top4_15 / sum_15;
        assert!(
            (0.42..=0.50).contains(&top4_share),
            "N=15 Top 4 share should be ~46% (not 60%), got {:.3}",
            top4_share
        );
        assert_eq!(adaptive_radio_cooldown(15), 5);
        assert_eq!(adaptive_radio_cooldown(12), 4);
        assert_eq!(adaptive_radio_cooldown(9), 3);

        // 4. Intrinsic eligibility keeps same-family umbrella S (e.g. Bisbal/Ubago/La Oreja) and
        //    anchored C (Pantera/Rammstein/Il Volo), while excluding foreign_demoted (Thalía/Melendi)
        //    and unanchored C (Kansas/ZZ Top/Malú).
        let mut umbrella_s = ranked[15].clone();
        umbrella_s.style_fit = ArtistStyleFit::Secondary;
        umbrella_s.specific_tag_count = 0;
        umbrella_s.base_genre_pts = 72;
        assert!(
            is_radio_eligible_artist(&umbrella_s),
            "same-family umbrella S (Bisbal/Ubago/La Oreja) must stay eligible"
        );

        let mut foreign_demoted_p = ranked[35].clone();
        foreign_demoted_p.style_fit = ArtistStyleFit::Primary;
        foreign_demoted_p.foreign_specific_ratio = 0.75; // > 0.5 with no edge/LB/c -> P->C(ajena)
        foreign_demoted_p.consensus_weight = 0.0;
        foreign_demoted_p.in_ytm_seed = false;
        foreign_demoted_p.graph_meta = SeedGraphNodeMeta::default();
        foreign_demoted_p.lb_rank = None;
        assert!(
            !is_radio_eligible_artist(&foreign_demoted_p),
            "foreign_demoted P->C(ajena) (e.g. Thalía) must be excluded (weight 0)"
        );

        let mut anchored_c = ranked[45].clone();
        anchored_c.style_fit = ArtistStyleFit::Compatible;
        anchored_c.graph_meta.back_links_to_seed = true;
        assert!(
            is_radio_eligible_artist(&anchored_c),
            "anchored C (e.g. Il Volo A<-> / Pantera) must stay eligible"
        );

        // 5. 100-song (3-hour) sliding-window stability: Top 12 share stays steady without flattening!
        let mut history: Vec<String> = Vec::with_capacity(120);
        let mut top12_early = 0usize;
        let mut top12_late = 0usize;
        let mut sim_rng = 0xfeed_face_cafe_beefu64;
        for step in 0..100 {
            let mut p30: HashMap<String, usize> = HashMap::new();
            for norm in history.iter().rev().take(30) {
                *p30.entry(norm.clone()).or_insert(0) += 1;
            }
            let rec: HashSet<String> = history.iter().rev().take(5).cloned().collect();
            let batch = select_weighted_tier_bands(&ranked, &p30, &rec, false, &mut sim_rng);
            let picked_art = &batch[0].0;
            let idx: usize = picked_art.norm.trim_start_matches("band").parse().unwrap();
            if step < 34 && idx < 12 {
                top12_early += 1;
            } else if step >= 66 && idx < 12 {
                top12_late += 1;
            }
            history.push(picked_art.norm.clone());
        }
        assert!(
            top12_late >= 10,
            "30-track sliding window must keep Top 12 strong in songs 67..100 (early={}/34, late={}/34)",
            top12_early,
            top12_late
        );

        // Small cold pool (11 artists) gracefully falls back without panicking or dropping slots
        let small = &ranked[..11];
        let small_batch =
            select_weighted_tier_bands(small, &played, &HashSet::new(), false, &mut rng);
        assert_eq!(small_batch.len(), 6);

        // Top 5 hit selector stays strictly within indices 0..5 and varies across rolls
        let songs: Vec<YtmTopSong> = (0..12)
            .map(|i| YtmTopSong {
                video_id: format!("vidHit{:05}", i),
                title: format!("Hit {}", i),
                duration: Some(210.0),
                view_count: Some(1_000_000),
                is_audio_track: true,
                co_artists: Vec::new(),
            })
            .collect();
        let song_refs: Vec<&YtmTopSong> = songs.iter().collect();
        let mut seen_positions = HashSet::new();
        for _ in 0..80 {
            let (pos, _) = pick_weighted_fresh_song(&song_refs, &mut rng).expect("should pick hit");
            assert!(pos < 5, "must stay within Top 5 remaining hits");
            seen_positions.insert(pos);
        }
        assert!(seen_positions.len() >= 3, "should rotate across Top 5 hits");
    }

    #[test]
    fn enforces_own_vs_neighborhood_lb_gate_graph_promotion_queue_tiers_and_deadlines() {
        // 1. Queen & The Beatles with `hard rock` as a neighborhood tag -> NEVER `S` (96g)
        let metallica_profile = DiscoverRanker::build_station_tag_profile(
            &["heavy metal".into(), "thrash metal".into()],
            &[("hard rock".into(), 0.60), ("heavy metal".into(), 0.50)],
            &[],
            &[],
        );
        assert_eq!(metallica_profile.own_tags, vec!["heavy metal", "thrash metal"]);
        assert_eq!(metallica_profile.neighborhood_tags.len(), 1);
        assert_eq!(metallica_profile.neighborhood_tags[0].0, "hard rock");
        assert!((metallica_profile.neighborhood_tags[0].1 - 1.0).abs() < 0.01);

        let beatles_eval = DiscoverRanker::evaluate_artist_style_with_profile(
            &[
                "rock".into(),
                "pop".into(),
                "hard rock".into(),
                "rock and roll".into(),
                "blues rock".into(),
                "beat".into(),
                "folk rock".into(),
                "psychedelic rock".into(),
            ],
            &metallica_profile,
        );
        assert_eq!(beatles_eval.style_fit, ArtistStyleFit::Compatible);
        assert!(beatles_eval.base_genre_pts <= 42);
        assert!(!beatles_eval.is_strong_own_match());

        let queen_hard_rock_only = DiscoverRanker::evaluate_artist_style_with_profile(
            &["progressive rock".into(), "glam rock".into(), "hard rock".into()],
            &metallica_profile,
        );
        assert_eq!(queen_hard_rock_only.style_fit, ArtistStyleFit::Compatible);
        assert_eq!(queen_hard_rock_only.base_genre_pts, 42);

        // Partial-weight neighborhood tag (`hard rock` at w=0.58) MUST NOT downgrade family-compatible
        // artists like Guns N' Roses (`["hard rock"]`) below 42g (`max(family=42, 42*w=24) == 42`)!
        let metallica_partial_nbr = DiscoverRanker::build_station_tag_profile(
            &["heavy metal".into(), "thrash metal".into()],
            &[("hard rock".into(), 0.416)], // w = 0.58 -> 42*w = 24
            &[],
            &[],
        );
        let gnr_eval = DiscoverRanker::evaluate_artist_style_with_profile(
            &["hard rock".into()],
            &metallica_partial_nbr,
        );
        assert_eq!(gnr_eval.style_fit, ArtistStyleFit::Compatible);
        assert_eq!(gnr_eval.base_genre_pts, 42);

        // Real Wikidata Queen has `heavy metal` buried at index 7 of 8 -> tail match (72g, NOT strong own!)
        let queen_full_eval = DiscoverRanker::evaluate_artist_style_with_profile(
            &[
                "progressive rock".into(),
                "glam rock".into(),
                "hard rock".into(),
                "rock".into(),
                "art rock".into(),
                "pop rock".into(),
                "traditional heavy metal".into(),
                "heavy metal".into(),
            ],
            &metallica_profile,
        );
        assert!(queen_full_eval.is_tail_match);
        assert_eq!(queen_full_eval.base_genre_pts, 72);
        assert!(!queen_full_eval.is_strong_own_match());

        // 2. RHCP with `heavy metal` at position #6 of 8 -> NOT Primary, capped at 72 (tail match)
        let rhcp_eval = DiscoverRanker::evaluate_artist_style_with_profile(
            &[
                "alternative rock".into(),
                "funk rock".into(),
                "jazz fusion".into(),
                "classic rock".into(),
                "rock".into(),
                "heavy metal".into(),
                "funk metal".into(),
                "hard rock".into(),
            ],
            &metallica_profile,
        );
        assert_ne!(rhcp_eval.style_fit, ArtistStyleFit::Primary);
        assert!(rhcp_eval.is_tail_match);
        assert_eq!(rhcp_eval.base_genre_pts, 72);
        assert_eq!(rhcp_eval.specific_own_count, 0);

        // 3. Strict LB-only filter: P/S_especifico admit directly, C & tail-match defer to T4,
        //    Clash/Unknown/hub outlier reject, and cut_final_pool enforces max 10 unvalidated LB-only.
        let megadeth_eval = DiscoverRanker::evaluate_artist_style_with_profile(
            &["thrash metal".into(), "heavy metal".into()],
            &metallica_profile,
        );
        assert_eq!(megadeth_eval.style_fit, ArtistStyleFit::Primary);
        assert_eq!(megadeth_eval.base_genre_pts, 110);
        assert_eq!(
            evaluate_lb_only_admission(megadeth_eval, Some(6_400_000), Some(30_000_000)),
            LbOnlyDecision::AdmitDirect
        );
        assert_eq!(
            evaluate_lb_only_admission(beatles_eval, Some(50_000_000), Some(30_000_000)),
            LbOnlyDecision::DeferValidateBackLink
        );
        assert_eq!(
            evaluate_lb_only_admission(rhcp_eval, Some(53_000_000), Some(30_000_000)),
            LbOnlyDecision::DeferValidateBackLink
        );
        // Hub outlier on Pausini (10M seed vs 158M Queen non-strong-own) -> immediate Reject!
        assert_eq!(
            evaluate_lb_only_admission(beatles_eval, Some(158_000_000), Some(10_000_000)),
            LbOnlyDecision::Reject
        );

        let mut lb_quota_pool: Vec<PoolArtist> = Vec::new();
        for i in 0..25 {
            lb_quota_pool.push(PoolArtist {
                norm: format!("lbonly{:02}", i),
                name: format!("LB Only {:02}", i),
                browse_id: format!("UClb{:010}", i),
                mbid: None,
                audience: Some(10_000_000),
                discovery_count: 1,
                consensus_weight: 0.0,
                in_global_intersection: false,
                in_ytm_seed: false,
                lb_only: true,
                lb_rank: Some(i.min(14)),
                lb_total: 15,
                wd_genres: vec!["heavy metal".into()],
                style_fit: ArtistStyleFit::Primary,
                specific_tag_count: 1,
                is_tail_match: false,
                foreign_specific_ratio: 0.0,
                via_bridge_only: false,
                base_genre_pts: 100,
                viral_corrected: false,
                graph_meta: SeedGraphNodeMeta::default(),
                expanded: false,
            });
        }
        let cut_lb = cut_final_pool(&lb_quota_pool, 50, POOL_MAX_UNVALIDATED_LB_ONLY);
        assert_eq!(cut_lb.len(), 10, "at most 10 unvalidated LB-only artists may remain");

        // 4. Graph promotion to 88g for `C` + `A<->` and tail `S` + `(->A && LB)`, NEVER on Unknown/Clash
        let make_art = |fit: ArtistStyleFit, base_g: i32, meta: SeedGraphNodeMeta, lb: Option<usize>| {
            PoolArtist {
                norm: "test".into(),
                name: "Test".into(),
                browse_id: "UCtest0000001".into(),
                mbid: None,
                audience: Some(10_000_000),
                discovery_count: 2,
                consensus_weight: 1.0,
                in_global_intersection: false,
                in_ytm_seed: meta.direct_from_seed,
                lb_only: false,
                lb_rank: lb,
                lb_total: if lb.is_some() { 15 } else { 0 },
                wd_genres: vec![],
                style_fit: fit,
                specific_tag_count: 0,
                is_tail_match: base_g == 72,
                foreign_specific_ratio: 0.0,
                via_bridge_only: false,
                base_genre_pts: base_g,
                viral_corrected: false,
                graph_meta: meta,
                expanded: false,
            }
        };
        let mutual_meta = SeedGraphNodeMeta {
            status: NodeStatus::Accepted,
            direct_from_seed: true,
            back_links_to_seed: true,
            mutual_with_seed: true,
            discovery_depth: 1,
        };
        let back_meta = SeedGraphNodeMeta {
            status: NodeStatus::Accepted,
            direct_from_seed: false,
            back_links_to_seed: true,
            mutual_with_seed: false,
            discovery_depth: 2,
        };
        let pantera = make_art(ArtistStyleFit::Compatible, 42, mutual_meta, Some(5));
        assert_eq!(agnostic_artist_breakdown(&pantera).genre_pts, 88);
        // Dual-source promotion (`A->` in YTM + ListenBrainz): immune to single-call carousel rotation!
        let direct_only_meta = SeedGraphNodeMeta {
            status: NodeStatus::Accepted,
            direct_from_seed: true,
            back_links_to_seed: false,
            mutual_with_seed: false,
            discovery_depth: 1,
        };
        let gnr_dual_source = make_art(ArtistStyleFit::Compatible, 42, direct_only_meta, Some(4));
        assert_eq!(agnostic_artist_breakdown(&gnr_dual_source).genre_pts, 88);
        // Single-source `A->` without LB stays at 42g
        let single_source_direct = make_art(ArtistStyleFit::Compatible, 42, direct_only_meta, None);
        assert_eq!(agnostic_artist_breakdown(&single_source_direct).genre_pts, 42);
        let tail_pillar = make_art(ArtistStyleFit::Secondary, 72, back_meta, Some(3));
        assert_eq!(agnostic_artist_breakdown(&tail_pillar).genre_pts, 88);
        // Direct seed-neighbor `Unknown` (missing Wikidata P136): A->=64g, A<->=72g, dual-source=88g;
        // unanchored `Unknown` stays 16g forever!
        let unk_direct = make_art(ArtistStyleFit::Unknown, 16, direct_only_meta, None);
        assert_eq!(agnostic_artist_breakdown(&unk_direct).genre_pts, 64);
        let unk_mutual_only = make_art(ArtistStyleFit::Unknown, 16, mutual_meta, None);
        assert_eq!(agnostic_artist_breakdown(&unk_mutual_only).genre_pts, 72);
        let unk_mutual_lb = make_art(ArtistStyleFit::Unknown, 16, mutual_meta, Some(1));
        assert_eq!(agnostic_artist_breakdown(&unk_mutual_lb).genre_pts, 88);
        let mut unk_direct_cons = make_art(ArtistStyleFit::Unknown, 16, direct_only_meta, None);
        unk_direct_cons.consensus_weight = 2.0; // c = 7 -> dual source with A-> -> 88g
        assert_eq!(agnostic_artist_breakdown(&unk_direct_cons).genre_pts, 88);
        let unk_unanchored = make_art(
            ArtistStyleFit::Unknown,
            16,
            SeedGraphNodeMeta {
                status: NodeStatus::NoDirectEdge,
                ..SeedGraphNodeMeta::default()
            },
            Some(1),
        );
        assert_eq!(agnostic_artist_breakdown(&unk_unanchored).genre_pts, 16);
        let clash_mutual = make_art(ArtistStyleFit::Clash, -999, mutual_meta, Some(1));
        assert_eq!(agnostic_artist_breakdown(&clash_mutual).genre_pts, -999);

        // 5. ~A? (+5 neutral) vs ~Ax (0) verified directly on breakdown
        let pending_art = make_art(ArtistStyleFit::Primary, 100, SeedGraphNodeMeta::default(), None);
        assert_eq!(agnostic_artist_breakdown(&pending_art).seed_link_pts, 5);
        let no_edge_art = make_art(
            ArtistStyleFit::Primary,
            100,
            SeedGraphNodeMeta {
                status: NodeStatus::NoDirectEdge,
                ..SeedGraphNodeMeta::default()
            },
            None,
        );
        assert_eq!(agnostic_artist_breakdown(&no_edge_art).seed_link_pts, 0);

        // 6. Deterministic T1..T5 queue ordering (T3 YTM consensus ALWAYS ahead of T4 LB doubtful)
        let mut q1 = vec![
            PendingSortKey {
                norm: "t5".into(),
                tier: CandidateTier::T5YtmSingle,
                intra_score: 50,
                audience: 50_000_000,
                name: "Single".into(),
            },
            PendingSortKey {
                norm: "t4".into(),
                tier: CandidateTier::T4LbDoubtful,
                intra_score: 60,
                audience: 150_000_000,
                name: "Queen".into(),
            },
            PendingSortKey {
                norm: "t3b".into(),
                tier: CandidateTier::T3YtmConsensus,
                intra_score: 35,
                audience: 8_000_000,
                name: "Slayer".into(),
            },
            PendingSortKey {
                norm: "t3a".into(),
                tier: CandidateTier::T3YtmConsensus,
                intra_score: 35,
                audience: 8_000_000,
                name: "Anthrax".into(),
            },
            PendingSortKey {
                norm: "t2".into(),
                tier: CandidateTier::T2LbTop15,
                intra_score: 20,
                audience: 0,
                name: "Megadeth".into(),
            },
            PendingSortKey {
                norm: "t1".into(),
                tier: CandidateTier::T1YtmSeed,
                intra_score: 10,
                audience: 100_000,
                name: "Direct".into(),
            },
        ];
        let mut q2 = q1.clone();
        q2.reverse();
        sort_pending_keys(&mut q1);
        sort_pending_keys(&mut q2);
        assert_eq!(q1, q2, "queue order must be 100% deterministic regardless of input order");
        let names: Vec<&str> = q1.iter().map(|x| x.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["Direct", "Megadeth", "Anthrax", "Slayer", "Queen", "Single"]
        );

        // 7. Collector deadline close with < 50 and > 50 + cutoff-first validation order (#35..#60 first)
        assert_eq!(
            decide_collector_close(35, 10, 0, 20, Duration::from_secs(26)),
            Some(CollectorCloseReason::Deadline)
        );
        assert_eq!(
            decide_collector_close(62, 10, 0, 20, Duration::from_secs(26)),
            Some(CollectorCloseReason::Deadline)
        );
        assert_eq!(
            decide_collector_close(POOL_COLLECT_TARGET, 10, 0, 20, Duration::from_secs(12)),
            Some(CollectorCloseReason::TargetReached)
        );
        assert_eq!(
            decide_collector_close(30, 10, 0, 0, Duration::from_secs(5)),
            Some(CollectorCloseReason::Exhausted)
        );
        let mk_pool = |n: usize| -> Vec<PoolArtist> {
            (0..n)
                .map(|i| {
                    let mut a = make_art(ArtistStyleFit::Primary, 100, SeedGraphNodeMeta::default(), None);
                    a.norm = format!("art{:02}", i);
                    a.name = format!("Artist {:02}", i);
                    a.audience = Some((100 - i as u64) * 100_000);
                    a
                })
                .collect()
        };
        assert_eq!(cut_final_pool(&mk_pool(35), 50, 10).len(), 35);
        assert_eq!(cut_final_pool(&mk_pool(68), 50, 10).len(), 50);
        let val_order = build_cutoff_first_validation_order(&mk_pool(68));
        assert_eq!(val_order[0], 34); // Rank #35 checked first!
        assert_eq!(val_order[25], 59); // Rank #60
        assert_eq!(val_order[26], 0); // Then Rank #1

        // 8. Sparse seed (< 2 specific own tags, e.g. Laura Pausini with Wikidata `pop, rock`):
        //    - Promotes EXACTLY ONE same-family neighborhood tag with frac > 0.50 (`pop latino` or `balada`)
        //    - Keeps same-family umbrella (`pop` at 72g), removes foreign umbrella (`rock`)!
        //    - Promoted tag NEVER bypasses solo-LB admission (Shakira must validate `->A` in T4!).
        let pausini_profile = DiscoverRanker::build_station_tag_profile(
            &["pop".into(), "rock".into()],
            &[
                ("pop latino".into(), 0.70),
                ("balada".into(), 0.65),
                ("rock".into(), 0.60),
            ],
            &[],
            &[],
        );
        assert_eq!(pausini_profile.own_tags, vec!["pop latino", "pop"]);
        assert_eq!(pausini_profile.promoted_tag.as_deref(), Some("pop latino"));
        assert!(!pausini_profile.own_tags.contains(&"rock".to_string()));
        assert!(pausini_profile
            .neighborhood_tags
            .iter()
            .any(|(t, _)| t == "balada"));

        // Shakira matching ONLY the promoted `pop latino` tag MUST defer to T4 (not AdmitDirect!)
        let shakira_eval = DiscoverRanker::evaluate_artist_style_with_profile(
            &["pop latino".into(), "pop".into()],
            &pausini_profile,
        );
        assert_eq!(shakira_eval.style_fit, ArtistStyleFit::Primary);
        assert!(!shakira_eval.matched_real_own_specific);
        assert_eq!(
            evaluate_lb_only_admission(shakira_eval, Some(20_000_000), Some(15_000_000)),
            LbOnlyDecision::DeferValidateBackLink
        );

        // Chayanne (`["pop"]`) keeps 72g and gets 0.0 foreign_specific_ratio (safe 0/0, never NaN!)
        let chayanne_eval =
            DiscoverRanker::evaluate_artist_style_with_profile(&["pop".into()], &pausini_profile);
        assert_eq!(chayanne_eval.style_fit, ArtistStyleFit::Secondary);
        assert_eq!(chayanne_eval.base_genre_pts, 72);
        assert_eq!(chayanne_eval.foreign_specific_ratio, 0.0);

        // KAROL G (`reggaeton, latin trap, pop latino`, c=0, ~Ax): foreign_specific_ratio > 0.5 -> drops to 42g!
        let karolg_eval = DiscoverRanker::evaluate_artist_style_with_profile(
            &["reggaeton".into(), "latin trap".into(), "pop latino".into()],
            &pausini_profile,
        );
        assert!(karolg_eval.foreign_specific_ratio > 0.5);
        let mut karolg = make_art(
            karolg_eval.style_fit,
            karolg_eval.base_genre_pts,
            SeedGraphNodeMeta {
                status: NodeStatus::NoDirectEdge,
                ..SeedGraphNodeMeta::default()
            },
            None,
        );
        karolg.consensus_weight = 0.0;
        karolg.foreign_specific_ratio = karolg_eval.foreign_specific_ratio;
        let karolg_bd = agnostic_artist_breakdown(&karolg);
        assert_eq!(karolg_bd.genre_pts, 42);
        assert!(karolg_bd.foreign_demoted);
        assert_eq!(format_style_fit_label(karolg.style_fit, karolg_bd), "P->C(ajena)");

        // Melendi-like peer (`foreign_specific_ratio > 0.5`, ~Ax, no LB, c=7): shielded from demotion!
        let mut melendi = karolg.clone();
        melendi.consensus_weight = 2.0; // smooth_weighted_consensus_score(2.0) == 7
        let melendi_bd = agnostic_artist_breakdown(&melendi);
        assert_eq!(melendi_bd.consensus_pts, 7);
        assert_eq!(melendi_bd.genre_pts, karolg.base_genre_pts);
        assert!(!melendi_bd.foreign_demoted);

        // Strict promotion bar stays at c >= 9: A-> + c=7 (no LB) does NOT promote 72g -> 88g!
        let mut weak_pair = make_art(ArtistStyleFit::Secondary, 72, direct_only_meta, None);
        weak_pair.consensus_weight = 2.0; // c = 7 < 9
        assert_eq!(agnostic_artist_breakdown(&weak_pair).genre_pts, 72);

        // Luis Fonsi (`pop latino, reggaeton`, A->): has YTM evidence -> stays 100g!
        let mut fonsi = make_art(
            ArtistStyleFit::Primary,
            100,
            direct_only_meta,
            None,
        );
        fonsi.foreign_specific_ratio = 0.5;
        assert_eq!(agnostic_artist_breakdown(&fonsi).genre_pts, 100);

        // 2-of-3 dual-source promotion: David Bisbal (72g, A->, c=12) -> 88g; Chayanne (72g, ~Ax, c=12) -> 72g!
        let mut bisbal = make_art(ArtistStyleFit::Secondary, 72, direct_only_meta, None);
        bisbal.consensus_weight = 5.0; // c = 12 >= 9 + A-> => 2 of 3!
        assert_eq!(agnostic_artist_breakdown(&bisbal).genre_pts, 88);
        let mut chayanne = make_art(
            ArtistStyleFit::Secondary,
            72,
            SeedGraphNodeMeta {
                status: NodeStatus::NoDirectEdge,
                ..SeedGraphNodeMeta::default()
            },
            None,
        );
        chayanne.consensus_weight = 5.0; // only 1 of 3
        assert_eq!(agnostic_artist_breakdown(&chayanne).genre_pts, 72);

        // Smooth viral-hit audience scaling (Luis Fonsi Despacito 8.5B vs ~300M -> ~35M, 43a; balanced untouched)
        let mk_song = |v: u64| YtmTopSong {
            video_id: "vid00000001".into(),
            title: "Song".into(),
            duration: Some(210.0),
            view_count: Some(v),
            is_audio_track: true,
            co_artists: Vec::new(),
        };
        let viral_songs = vec![
            mk_song(8_500_000_000),
            mk_song(400_000_000),
            mk_song(300_000_000),
            mk_song(250_000_000),
            mk_song(200_000_000),
        ];
        let (corr_fonsi, scaled_fonsi) =
            correct_viral_audience(Some(138_000_000), Some(17_000_000), &viral_songs);
        assert!(scaled_fonsi);
        let cf = corr_fonsi.unwrap();
        assert!((30_000_000..=40_000_000).contains(&cf), "expected ~35M, got {}", cf);

        // Mid-size peer below seed audience (e.g. Fonseca 9.8M vs Juanes 22M) is NEVER shrunk!
        assert_eq!(
            correct_viral_audience(Some(9_800_000), Some(22_000_000), &viral_songs),
            (Some(9_800_000), false)
        );

        let balanced_songs = vec![
            mk_song(500_000_000),
            mk_song(450_000_000),
            mk_song(400_000_000),
            mk_song(350_000_000),
            mk_song(300_000_000),
        ];
        let (corr_bal, scaled_bal) =
            correct_viral_audience(Some(50_000_000), Some(17_000_000), &balanced_songs);
        assert!(!scaled_bal);
        assert_eq!(corr_bal, Some(50_000_000));
        // < 5 songs -> untouched
        assert_eq!(
            correct_viral_audience(Some(138_000_000), Some(17_000_000), &viral_songs[..4]),
            (Some(138_000_000), false)
        );

        // Juanes implicit umbrella (`pop latino` -> `pop=imp` at 72g), Latin pop<->rock bridge
        // kept strictly outside `own_families`, and `~Ax && !LB && c == 0` ceiling (72g vs Iced Earth c=4)
        let juanes_profile =
            DiscoverRanker::build_station_tag_profile(&["pop latino".into()], &[], &[], &[]);
        assert_eq!(juanes_profile.implicit_umbrella.as_deref(), Some("pop"));
        assert_eq!(metallica_profile.implicit_umbrella.as_deref(), Some("metal"));
        let ubago_eval =
            DiscoverRanker::evaluate_artist_style_with_profile(&["pop".into()], &juanes_profile);
        assert_eq!(ubago_eval.style_fit, ArtistStyleFit::Secondary);
        assert_eq!(ubago_eval.base_genre_pts, 72);
        let mana_eval = DiscoverRanker::evaluate_artist_style_with_profile(
            &["latin alternative".into(), "rock en español".into()],
            &juanes_profile,
        );
        assert_eq!(mana_eval.style_fit, ArtistStyleFit::Compatible);
        assert_eq!(mana_eval.base_genre_pts, 42);
        assert!(mana_eval.via_bridge_only);
        assert!(mana_eval.foreign_specific_ratio > 0.99);

        let mut unlinked_ballad = make_art(
            ArtistStyleFit::Primary,
            100,
            SeedGraphNodeMeta {
                status: NodeStatus::NoDirectEdge,
                ..SeedGraphNodeMeta::default()
            },
            None,
        );
        unlinked_ballad.consensus_weight = 0.0;
        let unlinked_bd = agnostic_artist_breakdown(&unlinked_ballad);
        assert_eq!(unlinked_bd.genre_pts, 72);
        assert!(unlinked_bd.unlinked_capped);
        assert_eq!(format_style_fit_label(unlinked_ballad.style_fit, unlinked_bd), "P->72(~Ax)");

        // Iced Earth (`~Ax`, no LB, c=4) keeps 100g (only c==0 is capped!)
        let mut iced_earth = unlinked_ballad.clone();
        iced_earth.consensus_weight = 1.0; // c = 4 > 0
        let iced_bd = agnostic_artist_breakdown(&iced_earth);
        assert_eq!(iced_bd.genre_pts, 100);
        assert!(!iced_bd.unlinked_capped);

        // Profile coverage diagnostic helper
        let (cov_h, cov_t, cov_r) = compute_profile_coverage(&[fonsi, unk_direct, iced_earth]);
        assert_eq!((cov_h, cov_t), (1, 2));
        assert!((cov_r - 0.5).abs() < 0.01);

        // Proportional 60/30/10 tier boundaries
        assert_eq!(proportional_tier_bounds(50), (12, 30));
        assert_eq!(proportional_tier_bounds(35), (8, 21));
    }

    #[test]
    fn parses_co_artists_and_demotes_external_collabs_and_alt_versions() {
        // 1. Structured co-artist extraction from YTM flexColumns (0 extra HTTP calls)
        let fonsi_item = json!({
            "playlistItemData": { "videoId": "kJQP7kiw5Fk" },
            "flexColumns": [
                {
                    "musicResponsiveListItemFlexColumnRenderer": {
                        "text": { "runs": [{ "text": "Despacito" }] }
                    }
                },
                {
                    "musicResponsiveListItemFlexColumnRenderer": {
                        "text": {
                            "runs": [
                                {
                                    "text": "Luis Fonsi",
                                    "navigationEndpoint": {
                                        "browseEndpoint": { "browseId": "UCLuisFonsi123" }
                                    }
                                },
                                { "text": " & " },
                                {
                                    "text": "Daddy Yankee",
                                    "navigationEndpoint": {
                                        "browseEndpoint": { "browseId": "UCDaddyYankee99" }
                                    }
                                }
                            ]
                        }
                    }
                },
                {
                    "musicResponsiveListItemFlexColumnRenderer": {
                        "text": { "runs": [{ "text": "8.5B plays" }] }
                    }
                }
            ]
        });
        let parsed = parse_top_song_row(fonsi_item.as_object().unwrap()).expect("must parse song");
        assert_eq!(parsed.title, "Despacito");
        assert_eq!(parsed.co_artists, vec!["Luis Fonsi", "Daddy Yankee"]);

        // 2. External collaboration vs in-pool duet vs solo anthem
        let mut allowed: HashSet<String> = HashSet::new();
        allowed.insert(normalize_artist_cmp("Álex Ubago"));
        allowed.insert(normalize_artist_cmp("Luis Fonsi"));
        allowed.insert(normalize_artist_cmp("Alejandro Sanz"));
        allowed.insert(normalize_artist_cmp("Pablo Alborán"));
        allowed.insert(normalize_artist_cmp("Hoobastank"));

        assert!(is_external_collaboration(&parsed, "Luis Fonsi", &allowed));

        let in_pool_duet = YtmTopSong {
            video_id: "vidDuet00001".into(),
            title: "Mi Persona Favorita (feat. Pablo Alborán)".into(),
            duration: Some(230.0),
            view_count: Some(120_000_000),
            is_audio_track: true,
            co_artists: vec!["Alejandro Sanz".into(), "Pablo Alborán".into()],
        };
        assert!(!is_external_collaboration(
            &in_pool_duet,
            "Alejandro Sanz",
            &allowed
        ));

        let solo_anthem = YtmTopSong {
            video_id: "vidReason001".into(),
            title: "The Reason".into(),
            duration: Some(232.0),
            view_count: Some(900_000_000),
            is_audio_track: true,
            co_artists: vec!["Hoobastank".into()],
        };
        assert!(!is_external_collaboration(
            &solo_anthem,
            "Hoobastank",
            &allowed
        ));

        // 3. Fonsi catalog: Despacito (feat. Daddy Yankee) is demoted behind >= 3 clean ballads
        let fonsi_songs = vec![
            parsed.clone(),
            YtmTopSong {
                video_id: "vidFonsi0002".into(),
                title: "No Me Doy Por Vencido".into(),
                duration: Some(238.0),
                view_count: Some(450_000_000),
                is_audio_track: true,
                co_artists: vec!["Luis Fonsi".into()],
            },
            YtmTopSong {
                video_id: "vidFonsi0003".into(),
                title: "Aquí Estoy Yo".into(),
                duration: Some(245.0),
                view_count: Some(300_000_000),
                is_audio_track: true,
                co_artists: vec!["Luis Fonsi".into()],
            },
            YtmTopSong {
                video_id: "vidFonsi0004".into(),
                title: "Quién Te Dijo Eso".into(),
                duration: Some(260.0),
                view_count: Some(200_000_000),
                is_audio_track: true,
                co_artists: vec!["Luis Fonsi".into()],
            },
        ];
        let fonsi_refs: Vec<&YtmTopSong> = fonsi_songs.iter().collect();
        let mut rng = 42u64;
        for _ in 0..40 {
            let (_, picked) = pick_weighted_fresh_song_filtered(
                &fonsi_refs,
                "Luis Fonsi",
                &allowed,
                false,
                &mut rng,
            )
            .expect("must pick clean Fonsi ballad");
            assert_ne!(
                picked.video_id, "kJQP7kiw5Fk",
                "Despacito (external collab) must be demoted behind clean ballads"
            );
        }

        // 4. Deep scan past Top 5 when Top 5 is full of acoustic/live/solo alt versions
        let alboran_songs = vec![
            YtmTopSong {
                video_id: "vidAlb000001".into(),
                title: "El mismo aire (Acústico 2022)".into(),
                duration: Some(191.0),
                view_count: Some(50_000_000),
                is_audio_track: true,
                co_artists: vec!["Pablo Alborán".into()],
            },
            YtmTopSong {
                video_id: "vidAlb000002".into(),
                title: "Solamente Tú (En Vivo)".into(),
                duration: Some(240.0),
                view_count: Some(40_000_000),
                is_audio_track: true,
                co_artists: vec!["Pablo Alborán".into()],
            },
            YtmTopSong {
                video_id: "vidAlb000003".into(),
                title: "Sin miedo a nada (sólo Alex)".into(),
                duration: Some(311.0),
                view_count: Some(35_000_000),
                is_audio_track: true,
                co_artists: vec!["Pablo Alborán".into()],
            },
            YtmTopSong {
                video_id: "vidAlb000004".into(),
                title: "Saturno (Live Session)".into(),
                duration: Some(250.0),
                view_count: Some(30_000_000),
                is_audio_track: true,
                co_artists: vec!["Pablo Alborán".into()],
            },
            YtmTopSong {
                video_id: "vidAlb000005".into(),
                title: "Te He Echado de Menos (Unplugged)".into(),
                duration: Some(240.0),
                view_count: Some(25_000_000),
                is_audio_track: true,
                co_artists: vec!["Pablo Alborán".into()],
            },
            YtmTopSong {
                video_id: "vidAlb000006".into(),
                title: "Solamente Tú".into(),
                duration: Some(245.0),
                view_count: Some(200_000_000),
                is_audio_track: true,
                co_artists: vec!["Pablo Alborán".into()],
            },
        ];
        let alb_refs: Vec<&YtmTopSong> = alboran_songs.iter().collect();
        for _ in 0..20 {
            let (orig_pos, picked) = pick_weighted_fresh_song_filtered(
                &alb_refs,
                "Pablo Alborán",
                &allowed,
                false,
                &mut rng,
            )
            .expect("must find studio track past Top 5");
            assert_eq!(picked.video_id, "vidAlb000006");
            assert_eq!(orig_pos, 5);
        }

        // If seed itself is an alt version (`seed_wants_alt == true`), alt versions are eligible
        let (_, picked_alt_ok) = pick_weighted_fresh_song_filtered(
            &alb_refs,
            "Pablo Alborán",
            &allowed,
            true,
            &mut rng,
        )
        .expect("should pick when seed wants alt");
        assert!(alboran_songs.iter().any(|s| s.video_id == picked_alt_ok.video_id));

        // 5. Fast-start safe quick band selector excludes uncorrected viral giants & non-direct C
        let mk_band = |name: &str, aud: u64, direct: bool, base_g: i32| PoolArtist {
            norm: normalize_artist_cmp(name),
            name: name.to_string(),
            browse_id: format!("UC{}", normalize_artist_cmp(name)),
            mbid: None,
            audience: Some(aud),
            discovery_count: 1,
            consensus_weight: 0.0,
            in_global_intersection: direct,
            in_ytm_seed: direct,
            lb_only: false,
            lb_rank: None,
            lb_total: 0,
            wd_genres: vec!["latin pop".into()],
            style_fit: if base_g >= 96 {
                ArtistStyleFit::Primary
            } else {
                ArtistStyleFit::Compatible
            },
            base_genre_pts: base_g,
            specific_tag_count: if base_g >= 96 { 1 } else { 0 },
            is_tail_match: false,
            foreign_specific_ratio: 0.0,
            via_bridge_only: false,
            graph_meta: SeedGraphNodeMeta {
                direct_from_seed: direct,
                status: NodeStatus::Pending,
                ..SeedGraphNodeMeta::default()
            },
            viral_corrected: false,
            expanded: false,
        };
        let ranked = vec![
            mk_band("Luis Fonsi", 137_000_000, true, 100), // giant > seed 7M -> excluded!
            mk_band("Reik", 6_500_000, true, 100),         // direct + P + <= 7M -> safe!
            mk_band("Random Level2", 3_000_000, false, 42), // non-direct C -> excluded!
        ];
        let quick = select_safe_quick_bands(
            &ranked,
            Some(7_000_000),
            &HashMap::new(),
            &HashSet::new(),
            &mut rng,
        );
        assert_eq!(quick.len(), 1);
        assert_eq!(quick[0].0.name, "Reik");
        assert_eq!(quick[0].1, RadioTier::A);
    }

    #[test]
    fn persisted_discover_pool_round_trip_preserves_artist_metadata() {
        let art = PoolArtist {
            norm: "the offspring".into(),
            name: "The Offspring".into(),
            browse_id: "UCoffspring".into(),
            mbid: None,
            audience: Some(20_000_000),
            discovery_count: 2,
            consensus_weight: 5.5,
            in_global_intersection: true,
            in_ytm_seed: true,
            lb_only: false,
            lb_rank: Some(1),
            lb_total: 15,
            wd_genres: vec!["pop punk".into(), "punk rock".into()],
            style_fit: ArtistStyleFit::Primary,
            specific_tag_count: 2,
            is_tail_match: false,
            foreign_specific_ratio: 0.0,
            via_bridge_only: false,
            base_genre_pts: 100,
            viral_corrected: true,
            graph_meta: SeedGraphNodeMeta {
                status: NodeStatus::Accepted,
                direct_from_seed: true,
                back_links_to_seed: true,
                mutual_with_seed: true,
                discovery_depth: 1,
            },
            expanded: true,
        };
        let payload = PersistedDiscoverPool {
            algo_version: ALGO_VERSION.to_string(),
            pool_key: make_pool_key("UCgreenday", &[], &[]),
            seed_browse_id: "UCgreenday".into(),
            seed_name: "Green Day".into(),
            seed_norm: "green day".into(),
            seed_audience: Some(32_000_000),
            tag_profile: StationTagProfile {
                own_tags: vec!["pop punk".into(), "punk".into()],
                manual_tags: vec![],
                neighborhood_tags: vec![("alternative rock".into(), 0.72)],
                promoted_tag: None,
                implicit_umbrella: Some("rock".into()),
            },
            artists: vec![art],
            rejected_count: 7,
            saved_at_unix: now_unix_secs(),
        };
        let raw = serde_json::to_string(&payload).expect("serialize PersistedDiscoverPool");
        let back: PersistedDiscoverPool =
            serde_json::from_str(&raw).expect("deserialize PersistedDiscoverPool");
        assert_eq!(back.algo_version, ALGO_VERSION);
        assert_eq!(back.seed_browse_id, "UCgreenday");
        assert_eq!(back.artists.len(), 1);
        assert!(back.artists[0].graph_meta.mutual_with_seed);
        assert_eq!(back.artists[0].style_fit, ArtistStyleFit::Primary);
        assert_eq!(back.tag_profile.own_tags, vec!["pop punk", "punk"]);
    }
}
