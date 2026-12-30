use crate::discover_ranker::{DiscoverRanker, TagSource, TagVote};
use crate::musicbrainz::{
    extract_deep_artist_candidates, extract_quick_artist_candidate, primary_artist_from_structured,
};
use crate::perflog::PerfLogger;
use crate::proxy::ProxyState;
use crate::youtube::{clean_music_title, strip_topic_suffix};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant};
use url::Url;

const WIKIDATA_HOST: &str = "www.wikidata.org";
const WIKIDATA_API_URL: &str = "https://www.wikidata.org/w/api.php";
const ITUNES_HOST: &str = "itunes.apple.com";
const ITUNES_SEARCH_URL: &str = "https://itunes.apple.com/search";

const PROVIDER_HTTP_TIMEOUT: Duration = Duration::from_secs(4);
const MAX_PROVIDER_RESPONSE_BYTES: usize = 128 * 1024;
const PROVIDER_CACHE_TTL: Duration = Duration::from_secs(30 * 60);
/// Shorter TTL for negative Wikidata misses so a transient/ambiguous miss never sticks for 30m.
const PROVIDER_NEGATIVE_CACHE_TTL: Duration = Duration::from_secs(10 * 60);
const PROVIDER_CACHE_MAX_ENTRIES: usize = 256;
pub const STATION_AUTO_TAG_LIMIT: usize = 4;

#[derive(Debug, Clone)]
pub struct ItunesTrackInfo {
    pub artist_name: Option<String>,
    pub genre: Option<String>,
    pub decade: Option<String>,
}

#[derive(Debug, Clone)]
pub struct StationTagResult {
    pub tags: Vec<String>,
    pub source: String,
    pub rate_limited: bool,
}

// ---------------------------------------------------------------------------
// Shared hardened HTTP client & in-memory caches (zero accounts, zero cookies)
// ---------------------------------------------------------------------------

fn shared_provider_client() -> Option<&'static reqwest::Client> {
    static CLIENT: OnceLock<Option<reqwest::Client>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(PROVIDER_HTTP_TIMEOUT)
                .build()
                .ok()
        })
        .as_ref()
}

fn provider_user_agent() -> String {
    format!(
        "AmpEar/{} (https://github.com/Josewcab/AmpEar)",
        env!("CARGO_PKG_VERSION")
    )
}

fn wikidata_cache() -> &'static StdMutex<HashMap<String, (Instant, Vec<String>)>> {
    static CACHE: OnceLock<StdMutex<HashMap<String, (Instant, Vec<String>)>>> = OnceLock::new();
    CACHE.get_or_init(|| StdMutex::new(HashMap::new()))
}

/// Maps normalized artist name -> resolved Wikidata QID (e.g. "metallica" -> "Q15920")
/// so follow-up `P434` (MusicBrainz artist ID) lookups skip `wbsearchentities` at 0ms.
fn wikidata_qid_cache() -> &'static StdMutex<HashMap<String, (Instant, String)>> {
    static CACHE: OnceLock<StdMutex<HashMap<String, (Instant, String)>>> = OnceLock::new();
    CACHE.get_or_init(|| StdMutex::new(HashMap::new()))
}

/// Maps normalized artist name -> resolved MusicBrainz artist UUID (`P434` from Wikidata).
fn wikidata_mbid_cache() -> &'static StdMutex<HashMap<String, (Instant, Option<String>)>> {
    static CACHE: OnceLock<StdMutex<HashMap<String, (Instant, Option<String>)>>> = OnceLock::new();
    CACHE.get_or_init(|| StdMutex::new(HashMap::new()))
}

/// Global cache for Wikidata genre QID -> canonical English/Spanish label.
/// Almost all artists share the same ~50 genre QIDs (`nu metal`, `pop latino`, `ballad`, etc.),
/// eliminating ~95% of `wbgetentities` HTTP calls after the first few lookups.
fn wikidata_genre_label_cache() -> &'static StdMutex<HashMap<String, Option<String>>> {
    static CACHE: OnceLock<StdMutex<HashMap<String, Option<String>>>> = OnceLock::new();
    CACHE.get_or_init(|| StdMutex::new(HashMap::new()))
}

/// Limits concurrent Wikidata API calls so background artist pool waves never trigger HTTP 429.
fn wikidata_http_semaphore() -> &'static tokio::sync::Semaphore {
    static SEM: OnceLock<tokio::sync::Semaphore> = OnceLock::new();
    SEM.get_or_init(|| tokio::sync::Semaphore::new(3))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WikidataGenreLookup {
    Found(Vec<String>),
    NotFound,
    TransientError,
}

fn itunes_cache() -> &'static StdMutex<HashMap<String, (Instant, Option<ItunesTrackInfo>)>> {
    static CACHE: OnceLock<StdMutex<HashMap<String, (Instant, Option<ItunesTrackInfo>)>>> =
        OnceLock::new();
    CACHE.get_or_init(|| StdMutex::new(HashMap::new()))
}

fn cache_get_vec(key: &str) -> Option<Vec<String>> {
    let mut guard = wikidata_cache().lock().ok()?;
    let now = Instant::now();
    if let Some((ts, val)) = guard.get(key) {
        let ttl = if val.is_empty() {
            PROVIDER_NEGATIVE_CACHE_TTL
        } else {
            PROVIDER_CACHE_TTL
        };
        if now.duration_since(*ts) <= ttl {
            return Some(val.clone());
        }
        guard.remove(key);
    }
    None
}

fn cache_get_qid(key: &str) -> Option<String> {
    let mut guard = wikidata_qid_cache().lock().ok()?;
    let now = Instant::now();
    if let Some((ts, val)) = guard.get(key) {
        if now.duration_since(*ts) <= PROVIDER_CACHE_TTL {
            return Some(val.clone());
        }
        guard.remove(key);
    }
    None
}

fn cache_put_qid(key: String, qid: String) {
    if key.is_empty() || !is_valid_qid(&qid) {
        return;
    }
    if let Ok(mut guard) = wikidata_qid_cache().lock() {
        if guard.len() >= PROVIDER_CACHE_MAX_ENTRIES && !guard.contains_key(&key) {
            if let Some(oldest) = guard
                .iter()
                .min_by_key(|(_, (ts, _))| *ts)
                .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest);
            }
        }
        guard.insert(key, (Instant::now(), qid));
    }
}

fn cache_get_mbid(key: &str) -> Option<Option<String>> {
    let mut guard = wikidata_mbid_cache().lock().ok()?;
    let now = Instant::now();
    if let Some((ts, val)) = guard.get(key) {
        let ttl = if val.is_none() {
            PROVIDER_NEGATIVE_CACHE_TTL
        } else {
            PROVIDER_CACHE_TTL
        };
        if now.duration_since(*ts) <= ttl {
            return Some(val.clone());
        }
        guard.remove(key);
    }
    None
}

fn cache_put_mbid(key: String, mbid: Option<String>) {
    if key.is_empty() {
        return;
    }
    if let Ok(mut guard) = wikidata_mbid_cache().lock() {
        if guard.len() >= PROVIDER_CACHE_MAX_ENTRIES && !guard.contains_key(&key) {
            if let Some(oldest) = guard
                .iter()
                .min_by_key(|(_, (ts, _))| *ts)
                .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest);
            }
        }
        guard.insert(key, (Instant::now(), mbid));
    }
}

fn cache_put_vec(key: String, val: Vec<String>) {
    if key.is_empty() {
        return;
    }
    if let Ok(mut guard) = wikidata_cache().lock() {
        if guard.len() >= PROVIDER_CACHE_MAX_ENTRIES && !guard.contains_key(&key) {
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

fn itunes_cache_get(key: &str) -> Option<Option<ItunesTrackInfo>> {
    let mut guard = itunes_cache().lock().ok()?;
    let now = Instant::now();
    if let Some((ts, val)) = guard.get(key) {
        if now.duration_since(*ts) <= PROVIDER_CACHE_TTL {
            return Some(val.clone());
        }
        guard.remove(key);
    }
    None
}

fn itunes_cache_put(key: String, val: Option<ItunesTrackInfo>) {
    if key.is_empty() {
        return;
    }
    if let Ok(mut guard) = itunes_cache().lock() {
        if guard.len() >= PROVIDER_CACHE_MAX_ENTRIES && !guard.contains_key(&key) {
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

/// Zero-latency lookup of previously cached Wikidata genres for an artist name.
pub fn get_cached_artist_genres(artist: &str) -> Option<Vec<String>> {
    let key = normalize_cmp(strip_topic_suffix(artist));
    if key.len() < 2 {
        return None;
    }
    cache_get_vec(&key).filter(|v| !v.is_empty())
}

/// Zero-latency lookup of previously cached iTunes official catalog artist name for a seed track.
pub fn get_cached_itunes_artist(seed_title: &str, seed_artist: &str) -> Option<String> {
    let query = build_itunes_search_query(seed_title, seed_artist);
    let key = normalize_cmp(query.trim());
    if key.len() < 2 {
        return None;
    }
    itunes_cache_get(&key)
        .flatten()
        .and_then(|info| info.artist_name)
}

// ---------------------------------------------------------------------------
// Validation & text helpers
// ---------------------------------------------------------------------------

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

fn normalize_cmp(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .map(fold_latin_char)
        .collect()
}

fn significant_words(s: &str) -> HashSet<String> {
    const STOP: &[&str] = &[
        "de", "la", "el", "en", "del", "los", "las", "un", "una", "of", "the", "and", "in", "on",
        "to", "le", "les", "du", "da", "do", "di", "con", "feat", "ft", "vs", "by", "y",
    ];
    let folded: String = s
        .chars()
        .flat_map(|c| c.to_lowercase())
        .map(fold_latin_char)
        .collect();
    let all: HashSet<String> = folded
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() >= 2)
        .map(|w| w.to_string())
        .collect();
    let filtered: HashSet<String> = all
        .iter()
        .filter(|w| !STOP.contains(&w.as_str()))
        .cloned()
        .collect();
    if filtered.is_empty() {
        all
    } else {
        filtered
    }
}

pub fn is_valid_qid(id: &str) -> bool {
    let bytes = id.as_bytes();
    bytes.len() >= 2
        && bytes.len() <= 13
        && bytes[0] == b'Q'
        && bytes[1..].iter().all(|b| b.is_ascii_digit())
}

pub fn year_to_decade_tag(year: u32) -> Option<&'static str> {
    match year {
        1950..=1959 => Some("50s"),
        1960..=1969 => Some("60s"),
        1970..=1979 => Some("70s"),
        1980..=1989 => Some("80s"),
        1990..=1999 => Some("90s"),
        2000..=2009 => Some("2000s"),
        2010..=2019 => Some("2010s"),
        2020..=2029 => Some("2020s"),
        _ => None,
    }
}

fn is_allowed_json_content_type(ct: Option<&str>, allow_js: bool) -> bool {
    let Some(val) = ct else {
        return false;
    };
    let mime = val.split(';').next().unwrap_or("").trim();
    mime.eq_ignore_ascii_case("application/json")
        || (allow_js
            && (mime.eq_ignore_ascii_case("text/javascript")
                || mime.eq_ignore_ascii_case("application/javascript")))
}

async fn safe_get_json_status(
    url: &Url,
    expected_host: &str,
    allow_js_ct: bool,
    proxy: &ProxyState,
) -> Result<Vec<u8>, u16> {
    if url.scheme() != "https" || url.host_str() != Some(expected_host) {
        return Err(0);
    }
    if proxy.verify_host_public(url).await.is_err() {
        return Err(0);
    }
    let Some(client) = shared_provider_client() else {
        return Err(0);
    };
    let mut resp = tokio::time::timeout(
        PROVIDER_HTTP_TIMEOUT,
        client
            .get(url.clone())
            .header("User-Agent", provider_user_agent())
            .header("Accept", "application/json")
            .send(),
    )
    .await
    .map_err(|_| 408u16)?
    .map_err(|_| 0u16)?;

    if !resp.status().is_success() {
        return Err(resp.status().as_u16());
    }
    let ct = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok());
    if !is_allowed_json_content_type(ct, allow_js_ct) {
        return Err(415);
    }
    if resp
        .content_length()
        .is_some_and(|len| len as usize > MAX_PROVIDER_RESPONSE_BYTES)
    {
        return Err(413);
    }

    let mut buf = Vec::with_capacity(8192);
    while let Some(chunk) = tokio::time::timeout(PROVIDER_HTTP_TIMEOUT, resp.chunk())
        .await
        .map_err(|_| 408u16)?
        .map_err(|_| 0u16)?
    {
        if buf.len().saturating_add(chunk.len()) > MAX_PROVIDER_RESPONSE_BYTES {
            return Err(413);
        }
        buf.extend_from_slice(&chunk);
    }
    if buf.is_empty() {
        Err(204)
    } else {
        Ok(buf)
    }
}

async fn safe_get_json(
    url: &Url,
    expected_host: &str,
    allow_js_ct: bool,
    proxy: &ProxyState,
) -> Option<Vec<u8>> {
    safe_get_json_status(url, expected_host, allow_js_ct, proxy)
        .await
        .ok()
}

/// Concurrency-bounded Wikidata HTTP GET with gentle pacing to stay well under Wikimedia limits.
async fn wikidata_get_json(url: &Url, proxy: &ProxyState) -> Result<Vec<u8>, u16> {
    let _permit = wikidata_http_semaphore()
        .acquire()
        .await
        .map_err(|_| 0u16)?;
    let res = safe_get_json_status(url, WIKIDATA_HOST, false, proxy).await;
    tokio::time::sleep(Duration::from_millis(80)).await;
    res
}

// ---------------------------------------------------------------------------
// Provider 1: Wikidata (structured P136 genres, multilingual, high reliability)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct WdSearchHit {
    #[serde(default)]
    id: String,
    #[serde(default)]
    label: String,
    #[serde(default)]
    description: String,
}

#[derive(Debug, Deserialize)]
struct WdSearchPayload {
    #[serde(default)]
    search: Vec<WdSearchHit>,
}

fn is_music_entity_description(desc_lower: &str) -> bool {
    const MUSIC_DESC: &[&str] = &[
        "singer",
        "musician",
        "band",
        "musical group",
        "music group",
        "duo",
        "trio",
        "quartet",
        "guitarist",
        "rapper",
        "songwriter",
        "composer",
        "vocalist",
        "record producer",
        "music producer",
        "recording artist",
        "music artist",
        "musical artist",
        "musical duo",
        "disc jockey",
        "dj",
        "pianist",
        "drummer",
        "bassist",
        "orchestra",
        "choir",
        "rock ",
        "pop ",
        "flamenco",
        "jazz",
        "hip hop",
        "metal",
        "folk ",
        "reggae",
        "punk",
        "cantante",
        "cantautor",
        "compositor",
        "musico",
        "banda",
        "grupo musical",
        "cantaor",
        "guitarrista",
    ];
    let folded: String = desc_lower
        .chars()
        .flat_map(|c| c.to_lowercase())
        .map(fold_latin_char)
        .collect();
    MUSIC_DESC.iter().any(|k| folded.contains(k))
}

fn is_non_artist_entity_description(desc_lower: &str) -> bool {
    const NON_ARTIST: &[&str] = &[
        "studio album",
        "compilation album",
        "live album",
        "debut album",
        "song by",
        "single by",
        "concert film",
        "documentary film",
        "musical film",
        "biographical film",
        "animated film",
        "feature film",
        "film soundtrack",
        "movie soundtrack",
        "television series",
        "television show",
        "television program",
        "television special",
        "television film",
        "tv series",
        "video game",
        "municipality",
        "city in",
        "town in",
        "commune",
        "river",
        "genus of",
        "species of",
        "crustacean",
        "footballer",
        "politician",
        "novel",
        "book by",
        "record label",
        "wikimedia disambiguation",
        "disambiguation page",
    ];
    NON_ARTIST.iter().any(|k| desc_lower.contains(k))
}

pub fn pick_wikidata_artist_qid(bytes: &[u8], expected_artist: &str) -> Option<String> {
    let payload: WdSearchPayload = serde_json::from_slice(bytes).ok()?;
    let exp_norm = normalize_cmp(expected_artist);
    if exp_norm.len() < 2 {
        return None;
    }

    // Pass 1: exact/close label match AND explicit musical artist/band description (scan top 10
    // so homonym bands like Pantera / Europe / Kansas / Filter never drop off at slot #6!)
    for hit in payload.search.iter().take(10) {
        if !is_valid_qid(&hit.id) {
            continue;
        }
        let desc_low = hit.description.to_lowercase();
        if is_non_artist_entity_description(&desc_low) {
            continue;
        }
        if is_music_entity_description(&desc_low) {
            let lbl_norm = normalize_cmp(&hit.label);
            if lbl_norm == exp_norm
                || lbl_norm.contains(&exp_norm)
                || exp_norm.contains(&lbl_norm)
            {
                return Some(hit.id.clone());
            }
        }
    }
    // Pass 2: any musical artist/band in top 10 (handles localized aliases like 山下達郎 vs Tatsuro Yamashita)
    for hit in payload.search.iter().take(10) {
        if !is_valid_qid(&hit.id) {
            continue;
        }
        let desc_low = hit.description.to_lowercase();
        if !is_non_artist_entity_description(&desc_low) && is_music_entity_description(&desc_low) {
            return Some(hit.id.clone());
        }
    }
    None
}

fn describe_wikidata_search_miss(bytes: &[u8]) -> String {
    let Ok(payload) = serde_json::from_slice::<WdSearchPayload>(bytes) else {
        return "-".to_string();
    };
    let items: Vec<String> = payload
        .search
        .iter()
        .take(3)
        .map(|h| {
            let desc = if h.description.trim().is_empty() {
                "-"
            } else {
                h.description.trim()
            };
            format!("{}:{}", h.label.trim(), desc)
        })
        .collect();
    if items.is_empty() {
        "empty".to_string()
    } else {
        items.join(" | ")
    }
}

pub fn extract_wikidata_genre_qids(bytes: &[u8], artist_qid: &str) -> Vec<String> {
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        return Vec::new();
    };
    let Some(p136) = val
        .pointer("/claims/P136")
        .or_else(|| val.pointer(&format!("/entities/{}/claims/P136", artist_qid)))
        .and_then(|v| v.as_array())
    else {
        return Vec::new();
    };
    let mut preferred: Vec<String> = Vec::new();
    let mut normal: Vec<String> = Vec::new();
    for claim in p136.iter().take(16) {
        let rank = claim
            .get("rank")
            .and_then(|v| v.as_str())
            .unwrap_or("normal");
        if rank.eq_ignore_ascii_case("deprecated") {
            continue;
        }
        if let Some(qid) = claim
            .pointer("/mainsnak/datavalue/value/id")
            .and_then(|v| v.as_str())
        {
            if !is_valid_qid(qid) {
                continue;
            }
            if rank.eq_ignore_ascii_case("preferred") {
                if !preferred.iter().any(|x| x == qid) && preferred.len() < 8 {
                    preferred.push(qid.to_string());
                }
            } else if !normal.iter().any(|x| x == qid) && normal.len() < 8 {
                normal.push(qid.to_string());
            }
        }
    }
    if !preferred.is_empty() {
        preferred
    } else {
        normal
    }
}

#[cfg(test)]
pub fn parse_wikidata_genre_labels(bytes: &[u8], ordered_qids: &[String]) -> Vec<String> {
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        return Vec::new();
    };
    let Some(entities) = val.get("entities").and_then(|v| v.as_object()) else {
        return Vec::new();
    };
    let mut out: Vec<String> = Vec::new();
    for qid in ordered_qids {
        let Some(ent) = entities.get(qid) else {
            continue;
        };
        let label = ent
            .pointer("/labels/en/value")
            .or_else(|| ent.pointer("/labels/es/value"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if let Some(clean) = DiscoverRanker::normalize_trusted_genre_tag(label) {
            if !out.iter().any(|t| t == &clean) {
                out.push(clean);
            }
        }
    }
    out
}

fn cache_get_genre_labels(qids: &[String]) -> (HashMap<String, Option<String>>, Vec<String>) {
    let mut hits = HashMap::new();
    let mut missing = Vec::new();
    if let Ok(guard) = wikidata_genre_label_cache().lock() {
        for qid in qids {
            if let Some(val) = guard.get(qid) {
                hits.insert(qid.clone(), val.clone());
            } else {
                missing.push(qid.clone());
            }
        }
    } else {
        missing.extend(qids.iter().cloned());
    }
    (hits, missing)
}

fn cache_put_genre_labels_from_payload(bytes: &[u8], requested_qids: &[String]) {
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        return;
    };
    let Some(entities) = val.get("entities").and_then(|v| v.as_object()) else {
        return;
    };
    let Ok(mut guard) = wikidata_genre_label_cache().lock() else {
        return;
    };
    if guard.len() > 1024 {
        guard.clear();
    }
    for qid in requested_qids {
        let label = entities
            .get(qid)
            .and_then(|ent| {
                ent.pointer("/labels/en/value")
                    .or_else(|| ent.pointer("/labels/es/value"))
                    .and_then(|v| v.as_str())
            })
            .and_then(DiscoverRanker::normalize_trusted_genre_tag);
        guard.insert(qid.clone(), label);
    }
}

fn is_latin_letter(c: char) -> bool {
    c.is_ascii_alphabetic()
        || ('\u{00C0}'..='\u{024F}').contains(&c)
        || ('\u{1E00}'..='\u{1EFF}').contains(&c)
}

fn has_non_latin_script(s: &str) -> bool {
    s.chars().any(|c| c.is_alphabetic() && !is_latin_letter(c))
}

fn is_clean_latin_alias(seg: &str) -> bool {
    let trimmed = seg.trim();
    if trimmed.chars().count() < 2 || has_non_latin_script(trimmed) {
        return false;
    }
    let latin_letters = trimmed.chars().filter(|&c| is_latin_letter(c)).count();
    if latin_letters < 2 {
        return false;
    }
    let low = trimmed.to_lowercase();
    const NOISE_PREFIXES: &[&str] = &[
        "feat", "ft.", "ft ", "with ", "official", "lyrics", "lyric", "audio", "video", "live",
        "remix", "topic", "vevo", "band", "singer", "musician", "group", "channel", "music",
        "eng sub", "pt sub", "sub ", "color coded",
    ];
    !NOISE_PREFIXES.iter().any(|p| low == p.trim() || low.starts_with(p))
}

/// Cleans an artist string before querying Wikidata `wbsearchentities` (0ms, zero HTTP calls):
/// - Safely parses nested/double/truncated parentheses via depth tracking (never confused by `((...))`).
/// - For bilingual non-Latin + Latin alias strings (`"정국 (Jung Kook)"`, `"정국 (Jung Kook"`,
///   `"방탄소년단 (BTS) (Official)"`, `"山下達郎 (Tatsuro Yamashita)"`), extracts the clean Latin alias.
/// - For Latin names with trailing noise parens (`"Artist (Official)"`, `"Artist (Feat. X)"`), keeps
///   the clean outside artist name while leaving normal names untouched.
pub fn clean_wikidata_artist_query(raw: &str) -> String {
    let base = strip_topic_suffix(raw).trim();
    if !base.contains('(') && !base.contains(')') {
        return base.to_string();
    }

    let mut outside = String::new();
    let mut top_parens: Vec<String> = Vec::new();
    let mut cur_paren = String::new();
    let mut depth: usize = 0;

    for ch in base.chars() {
        match ch {
            '(' => {
                if depth == 0 {
                    cur_paren.clear();
                } else {
                    cur_paren.push(ch);
                }
                depth += 1;
            }
            ')' => {
                if depth > 0 {
                    depth -= 1;
                    if depth == 0 {
                        let seg = cur_paren.trim();
                        if !seg.is_empty() {
                            top_parens.push(seg.to_string());
                        }
                        cur_paren.clear();
                    } else {
                        cur_paren.push(ch);
                    }
                }
            }
            _ => {
                if depth == 0 {
                    outside.push(ch);
                } else {
                    cur_paren.push(ch);
                }
            }
        }
    }
    // Handle a truncated/unclosed trailing parenthesis (e.g. `"정국 (Jung Kook"`)
    if depth > 0 {
        let seg = cur_paren
            .trim()
            .trim_matches(|c| c == '(' || c == ')')
            .trim();
        if !seg.is_empty() {
            top_parens.push(seg.to_string());
        }
    }

    let outside_clean = outside.split_whitespace().collect::<Vec<_>>().join(" ");
    let outside_alnum = outside_clean.chars().filter(|c| c.is_alphanumeric()).count();

    // Case 1: Non-Latin primary script + clean Latin alias inside a top-level parenthesis
    if has_non_latin_script(&outside_clean) {
        for seg in &top_parens {
            // Strip any inner nested parens inside the segment safely (e.g. `"Jung Kook (BTS)"` -> `"Jung Kook"`)
            let seg_outer = seg.split('(').next().unwrap_or(seg).trim();
            if is_clean_latin_alias(seg_outer) {
                return seg_outer.to_string();
            }
        }
        if outside_alnum >= 2 {
            return outside_clean;
        }
        return base.to_string();
    }

    // Case 2: Latin name with trailing parenthetical noise (e.g. `(Official)`, `(Feat. X)`, broken `(`)
    if outside_alnum >= 2 {
        return outside_clean;
    }

    base.to_string()
}

pub async fn fetch_wikidata_artist_genres_checked(
    artist: &str,
    proxy: &ProxyState,
    perf: &PerfLogger,
) -> WikidataGenreLookup {
    let cleaned_owned = clean_wikidata_artist_query(artist);
    let clean = cleaned_owned.trim();
    if clean.chars().count() < 2 {
        return WikidataGenreLookup::NotFound;
    }
    let cache_key = normalize_cmp(clean);
    if let Some(cached) = cache_get_vec(&cache_key) {
        return if cached.is_empty() {
            WikidataGenreLookup::NotFound
        } else {
            WikidataGenreLookup::Found(cached)
        };
    }

    let t0 = Instant::now();
    let Ok(mut search_url) = Url::parse(WIKIDATA_API_URL) else {
        return WikidataGenreLookup::TransientError;
    };
    search_url
        .query_pairs_mut()
        .append_pair("action", "wbsearchentities")
        .append_pair("search", clean)
        .append_pair("language", "en")
        .append_pair("uselang", "en")
        .append_pair("type", "item")
        .append_pair("limit", "10")
        .append_pair("format", "json");

    let search_bytes = match wikidata_get_json(&search_url, proxy).await {
        Ok(b) => b,
        Err(code) => {
            perf.log_dev(
                "wd.artist",
                &format!("err=http_{} q={} ms={}", code, clean, t0.elapsed().as_millis()),
            );
            return WikidataGenreLookup::TransientError;
        }
    };

    let Some(artist_qid) = pick_wikidata_artist_qid(&search_bytes, clean) else {
        cache_put_vec(cache_key, Vec::new());
        perf.log_dev(
            "wd.artist",
            &format!(
                "miss=no_qid q={} top=[{}] ms={}",
                clean,
                describe_wikidata_search_miss(&search_bytes),
                t0.elapsed().as_millis()
            ),
        );
        return WikidataGenreLookup::NotFound;
    };
    cache_put_qid(cache_key.clone(), artist_qid.clone());

    fetch_wikidata_genres_for_qid(&artist_qid, &cache_key, clean, t0, proxy, perf).await
}

async fn fetch_wikidata_genres_for_qid(
    artist_qid: &str,
    cache_key: &str,
    clean: &str,
    t0: Instant,
    proxy: &ProxyState,
    perf: &PerfLogger,
) -> WikidataGenreLookup {
    // Use `wbgetclaims` filtered strictly to `P136` (genre): ~2 KB even for mega-bands like
    // Linkin Park / Queen / The Beatles (whereas full `wbgetentities&props=claims` exceeds 128 KB).
    let Ok(mut claims_url) = Url::parse(WIKIDATA_API_URL) else {
        return WikidataGenreLookup::TransientError;
    };
    claims_url
        .query_pairs_mut()
        .append_pair("action", "wbgetclaims")
        .append_pair("entity", artist_qid)
        .append_pair("property", "P136")
        .append_pair("format", "json");

    let claims_bytes = match wikidata_get_json(&claims_url, proxy).await {
        Ok(b) => b,
        Err(code) => {
            perf.log_dev(
                "wd.artist",
                &format!(
                    "err=claims_http_{} qid={} q={} ms={}",
                    code,
                    artist_qid,
                    clean,
                    t0.elapsed().as_millis()
                ),
            );
            return WikidataGenreLookup::TransientError;
        }
    };
    let genre_qids = extract_wikidata_genre_qids(&claims_bytes, artist_qid);
    if genre_qids.is_empty() {
        cache_put_vec(cache_key.to_string(), Vec::new());
        perf.log_dev(
            "wd.artist",
            &format!(
                "miss=no_p136 qid={} q={} ms={}",
                artist_qid,
                clean,
                t0.elapsed().as_millis()
            ),
        );
        return WikidataGenreLookup::NotFound;
    }

    // Resolve genre labels from the global QID cache first, fetching only uncached QIDs!
    let (mut resolved_labels, missing_qids) = cache_get_genre_labels(&genre_qids);
    if !missing_qids.is_empty() {
        let Ok(mut labels_url) = Url::parse(WIKIDATA_API_URL) else {
            return WikidataGenreLookup::TransientError;
        };
        labels_url
            .query_pairs_mut()
            .append_pair("action", "wbgetentities")
            .append_pair("ids", &missing_qids.join("|"))
            .append_pair("props", "labels")
            .append_pair("languages", "en|es")
            .append_pair("format", "json");

        let labels_bytes = match wikidata_get_json(&labels_url, proxy).await {
            Ok(b) => b,
            Err(code) => {
                perf.log_dev(
                    "wd.artist",
                    &format!(
                        "err=labels_http_{} qid={} q={} ms={}",
                        code,
                        artist_qid,
                        clean,
                        t0.elapsed().as_millis()
                    ),
                );
                return WikidataGenreLookup::TransientError;
            }
        };
        cache_put_genre_labels_from_payload(&labels_bytes, &missing_qids);
        let (fresh_hits, _) = cache_get_genre_labels(&missing_qids);
        resolved_labels.extend(fresh_hits);
    }

    let mut genres = Vec::new();
    for qid in &genre_qids {
        if let Some(Some(clean_tag)) = resolved_labels.get(qid) {
            if !genres.iter().any(|t| t == clean_tag) {
                genres.push(clean_tag.clone());
            }
        }
    }
    cache_put_vec(cache_key.to_string(), genres.clone());
    perf.log_dev(
        "wd.artist",
        &format!(
            "hit={} qid={} q={} tags={} ms={}",
            !genres.is_empty(),
            artist_qid,
            clean,
            genres.join(","),
            t0.elapsed().as_millis()
        ),
    );
    if genres.is_empty() {
        WikidataGenreLookup::NotFound
    } else {
        WikidataGenreLookup::Found(genres)
    }
}

/// Pure parser for Wikidata `wbgetclaims&property=P434` (MusicBrainz Artist ID).
pub fn extract_wikidata_artist_mbid(bytes: &[u8]) -> Option<String> {
    let val: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    let arr = val.pointer("/claims/P434").and_then(|v| v.as_array())?;
    for claim in arr.iter().take(4) {
        if let Some(mbid) = claim
            .pointer("/mainsnak/datavalue/value")
            .and_then(|v| v.as_str())
        {
            let clean = mbid.trim().to_ascii_lowercase();
            if crate::listenbrainz::is_valid_mbid(&clean) {
                return Some(clean);
            }
        }
    }
    None
}

/// Pure parser for `action=query&list=search&srsearch=haswbstatement:P434=<mbid>` returning QID.
pub fn extract_wikidata_qid_from_p434_search(bytes: &[u8]) -> Option<String> {
    let val: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    let title = val
        .pointer("/query/search/0/title")
        .and_then(|v| v.as_str())?
        .trim();
    if is_valid_qid(title) {
        Some(title.to_string())
    } else {
        None
    }
}

/// Resolves an artist's MusicBrainz UUID (`P434`) directly from Wikidata (~500 bytes, 0 calls
/// to `musicbrainz.org`, bypassing MusicBrainz 503 rate limits!).
pub async fn fetch_wikidata_artist_mbid(
    artist: &str,
    proxy: &ProxyState,
    perf: &PerfLogger,
) -> Option<String> {
    let cleaned_owned = clean_wikidata_artist_query(artist);
    let clean = cleaned_owned.trim();
    if clean.chars().count() < 2 {
        return None;
    }
    let cache_key = normalize_cmp(clean);
    if let Some(cached) = cache_get_mbid(&cache_key) {
        return cached;
    }

    let t0 = Instant::now();
    let qid = if let Some(cached_qid) = cache_get_qid(&cache_key) {
        cached_qid
    } else {
        let mut search_url = Url::parse(WIKIDATA_API_URL).ok()?;
        search_url
            .query_pairs_mut()
            .append_pair("action", "wbsearchentities")
            .append_pair("search", clean)
            .append_pair("language", "en")
            .append_pair("uselang", "en")
            .append_pair("type", "item")
            .append_pair("limit", "10")
            .append_pair("format", "json");
        let search_bytes = wikidata_get_json(&search_url, proxy).await.ok()?;
        let found = pick_wikidata_artist_qid(&search_bytes, clean)?;
        cache_put_qid(cache_key.clone(), found.clone());
        found
    };

    let mut claims_url = Url::parse(WIKIDATA_API_URL).ok()?;
    claims_url
        .query_pairs_mut()
        .append_pair("action", "wbgetclaims")
        .append_pair("entity", &qid)
        .append_pair("property", "P434")
        .append_pair("format", "json");
    let claims_bytes = wikidata_get_json(&claims_url, proxy).await.ok()?;
    let mbid = extract_wikidata_artist_mbid(&claims_bytes);
    cache_put_mbid(cache_key, mbid.clone());
    perf.log_dev(
        "wd.mbid",
        &format!(
            "q={} qid={} mbid={} ms={}",
            clean,
            qid,
            mbid.as_deref().unwrap_or("-"),
            t0.elapsed().as_millis()
        ),
    );
    mbid
}

/// Unambiguous Wikidata genre lookup by MusicBrainz Artist UUID (`P434`), eliminating homonym
/// collisions for names like "Pantera", "Europe", "Kansas", "Camila", or "Body Count".
/// Falls back cleanly to name-based lookup if Wikidata lacks the `P434` statement.
pub async fn fetch_wikidata_artist_genres_by_mbid(
    mbid: &str,
    artist_name: &str,
    proxy: &ProxyState,
    perf: &PerfLogger,
) -> WikidataGenreLookup {
    let cleaned_owned = clean_wikidata_artist_query(artist_name);
    let clean_name = cleaned_owned.trim();
    if clean_name.chars().count() < 2 {
        return WikidataGenreLookup::NotFound;
    }
    let cache_key = normalize_cmp(clean_name);
    if let Some(cached) = cache_get_vec(&cache_key) {
        return if cached.is_empty() {
            WikidataGenreLookup::NotFound
        } else {
            WikidataGenreLookup::Found(cached)
        };
    }

    let clean_mbid = mbid.trim().to_ascii_lowercase();
    if !crate::listenbrainz::is_valid_mbid(&clean_mbid) {
        return fetch_wikidata_artist_genres_checked(clean_name, proxy, perf).await;
    }

    let t0 = Instant::now();
    let Ok(mut search_url) = Url::parse(WIKIDATA_API_URL) else {
        return WikidataGenreLookup::TransientError;
    };
    search_url
        .query_pairs_mut()
        .append_pair("action", "query")
        .append_pair("list", "search")
        .append_pair("srsearch", &format!("haswbstatement:P434={}", clean_mbid))
        .append_pair("srlimit", "1")
        .append_pair("format", "json");

    match wikidata_get_json(&search_url, proxy).await {
        Ok(bytes) => {
            if let Some(qid) = extract_wikidata_qid_from_p434_search(&bytes) {
                cache_put_qid(cache_key.clone(), qid.clone());
                return fetch_wikidata_genres_for_qid(
                    &qid, &cache_key, clean_name, t0, proxy, perf,
                )
                .await;
            }
            // Fallback to name-based search if Wikidata item doesn't store P434 yet
            fetch_wikidata_artist_genres_checked(clean_name, proxy, perf).await
        }
        Err(_) => WikidataGenreLookup::TransientError,
    }
}

pub async fn fetch_wikidata_artist_genres(
    artist: &str,
    proxy: &ProxyState,
    perf: &PerfLogger,
) -> Vec<String> {
    match fetch_wikidata_artist_genres_checked(artist, proxy, perf).await {
        WikidataGenreLookup::Found(genres) => genres,
        WikidataGenreLookup::NotFound | WikidataGenreLookup::TransientError => Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// Provider 2: iTunes Search (song release decade + official artist disambiguation)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct ItunesResultItem {
    #[serde(default, rename = "artistName")]
    artist_name: String,
    #[serde(default, rename = "trackName")]
    track_name: String,
    #[serde(default, rename = "primaryGenreName")]
    primary_genre_name: String,
    #[serde(default, rename = "releaseDate")]
    release_date: String,
}

#[derive(Debug, Deserialize)]
struct ItunesSearchPayload {
    #[serde(default)]
    results: Vec<ItunesResultItem>,
}

fn canonicalize_itunes_genre(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Reject Apple Store catch-all shelves that are not real musical genres
    let low = trimmed.to_lowercase();
    if matches!(
        low.as_str(),
        "worldwide" | "world" | "international" | "music" | "musica" | "música" | "spoken word"
    ) {
        return None;
    }
    if let Some(c) = DiscoverRanker::canonicalize_musical_tag(trimmed) {
        return Some(c.to_string());
    }
    // Map compound iTunes genres like "Hip-Hop/Rap", "R&B/Soul", "Música tropical"
    for part in low.split(['/', ',', '&']) {
        let p = part.trim();
        if matches!(p, "worldwide" | "world" | "international" | "music") {
            continue;
        }
        if let Some(c) = DiscoverRanker::canonicalize_musical_tag(p) {
            return Some(c.to_string());
        }
    }
    DiscoverRanker::normalize_trusted_genre_tag(trimmed)
}

pub fn parse_itunes_track_info(
    bytes: &[u8],
    seed_title: &str,
    seed_artist: &str,
) -> Option<ItunesTrackInfo> {
    let payload: ItunesSearchPayload = serde_json::from_slice(bytes).ok()?;
    let clean_artist = strip_topic_suffix(seed_artist);
    let seed_words = significant_words(&format!("{} {}", clean_music_title(seed_title), clean_artist));
    if seed_words.is_empty() {
        return None;
    }

    struct MatchedItunesItem {
        score: usize,
        artist_name: String,
        genre: Option<String>,
        year: Option<u32>,
    }

    let mut matched: Vec<MatchedItunesItem> = Vec::new();
    for item in payload.results.iter().take(6) {
        let track_words = significant_words(&item.track_name);
        let artist_words = significant_words(&item.artist_name);
        if track_words.is_empty() || artist_words.is_empty() {
            continue;
        }
        let track_hits = track_words.iter().filter(|w| seed_words.contains(*w)).count();
        let artist_hits = artist_words.iter().filter(|w| seed_words.contains(*w)).count();
        let track_needed = if track_words.len() >= 2 {
            (track_words.len() + 1) / 2
        } else {
            1
        };
        // Require full artist match for 1-2 word names (so "Laura Flores" never matches
        // "Laura Pausini" on just "Laura"), and majority for longer names.
        let artist_needed = if artist_words.len() <= 2 {
            artist_words.len()
        } else {
            (artist_words.len() + 1) / 2
        };
        if track_hits < track_needed || artist_hits < artist_needed {
            continue;
        }

        let year = item
            .release_date
            .get(0..4)
            .and_then(|s| s.parse::<u32>().ok())
            .filter(|yr| (1950..=2029).contains(yr));

        matched.push(MatchedItunesItem {
            score: track_hits * 2 + artist_hits * 3,
            artist_name: item.artist_name.trim().to_string(),
            genre: canonicalize_itunes_genre(&item.primary_genre_name),
            year,
        });
    }

    let best = matched.iter().max_by_key(|m| m.score)?;
    let best_primary_norm = primary_artist_from_structured(&best.artist_name)
        .map(|p| normalize_cmp(&p))
        .unwrap_or_else(|| normalize_cmp(&best.artist_name));
    let same_primary_artist = |name: &str| -> bool {
        let norm = primary_artist_from_structured(name)
            .map(|p| normalize_cmp(&p))
            .unwrap_or_else(|| normalize_cmp(name));
        !norm.is_empty() && norm == best_primary_norm
    };
    let best_genre = best.genre.clone().or_else(|| {
        matched
            .iter()
            .filter(|m| same_primary_artist(&m.artist_name))
            .find_map(|m| m.genre.clone())
    });

    // Only aggregate release years from the winning primary artist's matching editions.
    // Use decade MODE when >= 2 editions agree on a decade (so 1 bogus Apple date like 198x
    // never overrides multiple 1998 editions), falling back to earliest on 1-vs-1 ties
    // (like Camarón 1981 original vs 2012 remaster).
    let mut decade_counts: HashMap<&'static str, (usize, u32)> = HashMap::new();
    for yr in matched
        .iter()
        .filter(|m| same_primary_artist(&m.artist_name))
        .filter_map(|m| m.year)
    {
        if let Some(dec) = year_to_decade_tag(yr) {
            decade_counts
                .entry(dec)
                .and_modify(|(cnt, min_yr)| {
                    *cnt += 1;
                    *min_yr = (*min_yr).min(yr);
                })
                .or_insert((1, yr));
        }
    }
    let has_multi_edition_decade = decade_counts.values().any(|(cnt, _)| *cnt >= 2);
    let chosen_decade = decade_counts
        .into_iter()
        .filter(|(_, (cnt, _))| !has_multi_edition_decade || *cnt >= 2)
        .min_by_key(|(_, (_, min_yr))| *min_yr)
        .map(|(dec, _)| dec.to_string());

    Some(ItunesTrackInfo {
        artist_name: if best.artist_name.is_empty() {
            None
        } else {
            Some(best.artist_name.clone())
        },
        genre: best_genre,
        decade: chosen_decade,
    })
}

pub fn build_itunes_search_query(seed_title: &str, seed_artist: &str) -> String {
    // Strip trailing YouTube pipe noise like "|| Vídeo con..." or "| Official Video"
    let without_pipe = seed_title
        .split_once("||")
        .or_else(|| seed_title.split_once(" | "))
        .map(|(left, _)| left)
        .unwrap_or(seed_title);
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
    let clean_artist = strip_topic_suffix(seed_artist).trim().to_string();
    let is_topic = crate::youtube::is_topic_channel_name(seed_artist);
    let title_low = clean_title.to_lowercase();
    let title_has_artist_clue = title_has_quoted_song
        || title_low.contains(" - ")
        || title_low.contains(" — ")
        || title_low.contains(" – ")
        || title_low.contains(" by ")
        || title_low.contains(" y ")
        || title_low.contains(" & ")
        || title_low.contains(" feat")
        || title_low.contains(" ft.");
    let word_count = clean_title.split_whitespace().count();

    // Never prepend an unrelated fan uploader channel name (e.g. "Djoulou Ram") when the title
    // already carries artist + track info (4+ words or separator/collab clue).
    let should_prepend_artist = !clean_artist.is_empty()
        && clean_artist.to_lowercase() != "youtube"
        && !normalize_cmp(&clean_title).contains(&normalize_cmp(&clean_artist))
        && (is_topic || (!title_has_artist_clue && word_count <= 4));

    if should_prepend_artist {
        format!("{} {}", clean_artist, clean_title)
    } else {
        clean_title
    }
}

pub async fn fetch_itunes_track_info(
    seed_title: &str,
    seed_artist: &str,
    proxy: &ProxyState,
    perf: &PerfLogger,
) -> Option<ItunesTrackInfo> {
    let query = build_itunes_search_query(seed_title, seed_artist);
    let trimmed = query.trim();
    if trimmed.chars().count() < 3 {
        return None;
    }
    let cache_key = normalize_cmp(trimmed);
    if let Some(cached) = itunes_cache_get(&cache_key) {
        return cached;
    }

    let t0 = Instant::now();
    let Ok(mut url) = Url::parse(ITUNES_SEARCH_URL) else {
        return None;
    };
    url.query_pairs_mut()
        .append_pair("term", trimmed)
        .append_pair("media", "music")
        .append_pair("entity", "song")
        .append_pair("limit", "5");

    let bytes = safe_get_json(&url, ITUNES_HOST, true, proxy).await;
    let parsed = bytes
        .as_deref()
        .and_then(|b| parse_itunes_track_info(b, seed_title, seed_artist));
    itunes_cache_put(cache_key, parsed.clone());
    perf.log_dev(
        "itunes.track",
        &format!(
            "hit={} artist={} genre={} decade={} ms={}",
            parsed.is_some(),
            parsed
                .as_ref()
                .and_then(|p| p.artist_name.as_deref())
                .unwrap_or("-"),
            parsed
                .as_ref()
                .and_then(|p| p.genre.as_deref())
                .unwrap_or("-"),
            parsed
                .as_ref()
                .and_then(|p| p.decade.as_deref())
                .unwrap_or("-"),
            t0.elapsed().as_millis()
        ),
    );
    parsed
}

// ---------------------------------------------------------------------------
// Unified Complete Seed Station Tag Engine (4-Source Consensus on Seed #1)
// ---------------------------------------------------------------------------

/// Runs the complete 4-source consensus resolution strictly on the **seed track (#1)** —
/// iTunes (deterministic catalog artist + song genre & decade) + Wikidata (structured artist
/// genres) + MusicBrainz (community-voted genre priority) + YouTube `/player` (with same-song
/// sibling fallback only if needed). Produces the final station tags in a single complete pass
/// so Discover never flashes incomplete preliminary tags or relies on `/next` recommendations.
pub async fn nourish_station_tags(
    seed_video_id: &str,
    seed_title: &str,
    seed_artist: &str,
    mb_retry_only: bool,
    proxy: &ProxyState,
    perf: &PerfLogger,
) -> StationTagResult {
    let t0 = Instant::now();

    // 0. Disentangle chaotic YouTube titles & channel handles (e.g. `laurapausinitv`,
    //    `Stray Kids '락 (樂) (LALALALA)' Lyrics`, `SANTOS BRAVOS "Kawasaki" | Color Coded`)
    //    using YouTube Music's structured catalog (~250ms, 30-min cached & reused by artist_radio).
    let ytm_seed =
        crate::artist_radio::resolve_ytm_seed_identity(seed_title, seed_artist, proxy, perf).await;
    let ytm_artist_primary = ytm_seed
        .as_ref()
        .and_then(|y| primary_artist_from_structured(&y.artist_name));

    let effective_artist: String = ytm_seed
        .as_ref()
        .map(|y| y.artist_name.clone())
        .unwrap_or_else(|| seed_artist.to_string());
    let effective_title: String = match ytm_seed.as_ref() {
        Some(y) if y.song_title.is_some() => {
            format!("{} - {}", y.artist_name, y.song_title.as_deref().unwrap_or(""))
        }
        Some(y) if !normalize_cmp(seed_title).contains(&normalize_cmp(&y.artist_name)) => {
            format!("{} - {}", y.artist_name, seed_title)
        }
        _ => seed_title.to_string(),
    };

    let quick_seed = ytm_artist_primary
        .clone()
        .or_else(|| extract_quick_artist_candidate(&effective_title, &effective_artist));

    // 1. Run iTunes + Wikidata (canonical/quick artist) + YouTube `/player` of seed #1 in parallel
    let (itunes_seed, mut seed_wd_genres, yt_seed_tags) = tokio::join!(
        fetch_itunes_track_info(&effective_title, &effective_artist, proxy, perf),
        async {
            if let Some(ref q) = quick_seed {
                fetch_wikidata_artist_genres(q, proxy, perf).await
            } else {
                Vec::new()
            }
        },
        crate::youtube::fetch_video_canonical_tags(seed_video_id, proxy)
    );

    let itunes_artist_primary = itunes_seed
        .as_ref()
        .and_then(|i| i.artist_name.as_deref())
        .and_then(primary_artist_from_structured);
    let preferred_catalog_artist = itunes_artist_primary.clone().or(ytm_artist_primary);

    // If iTunes resolved a different official catalog artist (e.g. inverted/fan title),
    // prefer Wikidata for that deterministic catalog artist; otherwise try deep fallbacks only on miss.
    if let Some(ref it_art) = itunes_artist_primary {
        let same_as_quick = quick_seed
            .as_deref()
            .map(|q| normalize_cmp(q) == normalize_cmp(it_art))
            .unwrap_or(false);
        if seed_wd_genres.is_empty() || !same_as_quick {
            let catalog_genres = fetch_wikidata_artist_genres(it_art, proxy, perf).await;
            if !catalog_genres.is_empty() {
                seed_wd_genres = catalog_genres;
            }
        }
    }
    // Only probe title-derived fallback artist guesses when NO catalog artist (iTunes/YTM)
    // was confirmed — otherwise a brand-new artist absent from Wikidata would query its song title.
    if seed_wd_genres.is_empty() && preferred_catalog_artist.is_none() {
        for alt in
            extract_deep_artist_candidates(&effective_title, &effective_artist, quick_seed.as_deref())
                .into_iter()
                .take(2)
        {
            let g = fetch_wikidata_artist_genres(&alt, proxy, perf).await;
            if !g.is_empty() {
                seed_wd_genres = g;
                break;
            }
        }
    }

    let specific_wd_seed = seed_wd_genres
        .iter()
        .filter(|g| !DiscoverRanker::is_umbrella_genre(g))
        .count();

    // 2. Run in parallel strictly on the seed track (#1):
    //    - MusicBrainz deep lookup using catalog artist first (community-voted genre order
    //      refines unordered Wikidata P136 lists like Linkin Park AND surfaces subgenres like "ballad")
    //    - Direct YTM peer-artist Wikidata consensus (fixed snapshot of seed artist's own peers;
    //      resolves poor seed fichas like Laura Pausini and MB 503s while warming artist_radio cache!)
    //    - YouTube Music `/next` structured song release decade (accurate catalog year so we don't
    //      rely solely on iTunes dates!)
    //    - YouTube same-song sibling consensus at most ONCE during the initial pass (never on MB retry)
    let ran_yt_siblings = !mb_retry_only && specific_wd_seed < 2 && !seed_video_id.is_empty();
    let ytm_peer_target = ytm_seed
        .as_ref()
        .map(|y| (y.browse_id.clone(), y.artist_name.clone()));
    let ytm_decade_vid: Option<String> = ytm_seed
        .as_ref()
        .and_then(|y| y.song_video_id.clone())
        .or_else(|| {
            if seed_video_id.is_empty() {
                None
            } else {
                Some(seed_video_id.to_string())
            }
        });
    let have_fast_genre = !seed_wd_genres.is_empty()
        || itunes_seed
            .as_ref()
            .and_then(|i| i.genre.as_ref())
            .is_some();
    let (mb_res, peer_genres, ytm_track_decade, mut yt_sibling_tags) = tokio::join!(
        async {
            let fut = crate::musicbrainz::fetch_deep_genre_tags(
                &effective_title,
                &effective_artist,
                preferred_catalog_artist.as_deref(),
                true,
                4,
                proxy,
                perf,
            );
            // When Wikidata or iTunes already resolved a genre, cap MusicBrainz at 2s so slow/503
            // MusicBrainz responses never stall startup for 9+ seconds.
            if have_fast_genre && !mb_retry_only {
                tokio::time::timeout(Duration::from_secs(2), fut)
                    .await
                    .unwrap_or(crate::musicbrainz::DeepTagResult {
                        tags: Vec::new(),
                        rate_limited: true,
                    })
            } else {
                fut.await
            }
        },
        async {
            if let Some((ref bid, ref name)) = ytm_peer_target {
                crate::artist_radio::fetch_seed_peer_genre_consensus(bid, name, proxy, perf).await
            } else {
                Vec::new()
            }
        },
        async {
            if let Some(ref vid) = ytm_decade_vid {
                crate::artist_radio::fetch_ytm_track_decade(vid, proxy, perf).await
            } else {
                None
            }
        },
        async {
            if ran_yt_siblings {
                crate::youtube::extract_seed_consensus_tags(
                    seed_video_id,
                    &effective_title,
                    &effective_artist,
                    proxy,
                    perf,
                )
                .await
            } else {
                Vec::new()
            }
        }
    );

    // On the 16s background MusicBrainz retry, if MusicBrainz still failed/returned nothing,
    // stop immediately without re-querying YouTube or overwriting the tags already displayed.
    if mb_retry_only && mb_res.tags.is_empty() {
        perf.log_dev(
            "tags.nourish",
            &format!(
                "retry_noop mb=0 rate_limited={} ms={}",
                mb_res.rate_limited,
                t0.elapsed().as_millis()
            ),
        );
        return StationTagResult {
            tags: Vec::new(),
            source: "mb_retry_noop".to_string(),
            rate_limited: mb_res.rate_limited,
        };
    }

    // If MusicBrainz missed or returned 503 while Wikidata had >= 2 unordered genres,
    // use YouTube same-song sibling consensus ONCE as a real-data tiebreaker (never twice).
    if !mb_retry_only && !ran_yt_siblings && mb_res.tags.is_empty() && !seed_video_id.is_empty() {
        yt_sibling_tags = crate::youtube::extract_seed_consensus_tags(
            seed_video_id,
            &effective_title,
            &effective_artist,
            proxy,
            perf,
        )
        .await;
    }

    // 3. Assemble the 4-source consensus vote matrix for seed #1
    let mut votes: Vec<TagVote> = Vec::new();
    let mut wd_hits = 0usize;
    let mut it_hits = 0usize;
    let mut yt_hits = 0usize;
    let mut mb_hits = 0usize;

    if !seed_wd_genres.is_empty() {
        wd_hits += 1;
        for g in &seed_wd_genres {
            votes.push(TagVote {
                tag: g.clone(),
                source: TagSource::Wikidata,
                track_idx: 0,
                base_weight: 3,
            });
        }
    }
    // iTunes acts strictly as confirmation / tie-breaker / fallback (weight 1) rather than
    // overpowering Wikidata, MusicBrainz, or YouTube Music's catalog release year.
    if let Some(ref info) = itunes_seed {
        it_hits += 1;
        if let Some(ref g) = info.genre {
            votes.push(TagVote {
                tag: g.clone(),
                source: TagSource::Itunes,
                track_idx: 0,
                base_weight: 1,
            });
        }
        if let Some(ref dec) = info.decade {
            votes.push(TagVote {
                tag: dec.clone(),
                source: TagSource::Itunes,
                track_idx: 0,
                base_weight: 1,
            });
        }
    }
    if let Some(ref dec) = ytm_track_decade {
        votes.push(TagVote {
            tag: dec.clone(),
            source: TagSource::YtmTrack,
            track_idx: 0,
            base_weight: 3,
        });
    }
    if !yt_seed_tags.is_empty() {
        yt_hits += 1;
        for tg in &yt_seed_tags {
            votes.push(TagVote {
                tag: tg.clone(),
                source: TagSource::Youtube,
                track_idx: 0,
                base_weight: 1,
            });
        }
    }
    // Same-song YouTube sibling consensus (>= 2 independent uploaders of the SAME song).
    // Register across slots 0 & 9 so multi-video same-song consensus passes the >= 2 video gate.
    if !yt_sibling_tags.is_empty() {
        yt_hits += 1;
        for tg in yt_sibling_tags.iter().take(3) {
            votes.push(TagVote {
                tag: tg.clone(),
                source: TagSource::Youtube,
                track_idx: 0,
                base_weight: 1,
            });
            votes.push(TagVote {
                tag: tg.clone(),
                source: TagSource::Youtube,
                track_idx: 9,
                base_weight: 1,
            });
        }
    }

    let rate_limited = mb_res.rate_limited;
    if !mb_res.tags.is_empty() {
        mb_hits += 1;
        for (idx, tg) in mb_res.tags.into_iter().enumerate() {
            let w = match idx {
                0 | 1 => 3,
                2 => 2,
                _ => 1,
            };
            votes.push(TagVote {
                tag: tg,
                source: TagSource::MusicBrainz,
                track_idx: 0,
                base_weight: w,
            });
        }
    }
    let peer_hits = usize::from(!peer_genres.is_empty());
    for (tg, w) in peer_genres {
        votes.push(TagVote {
            tag: tg,
            source: TagSource::YtmPeers,
            track_idx: 0,
            base_weight: w,
        });
    }

    let composed = DiscoverRanker::compose_consensus_station_tags(&votes, STATION_AUTO_TAG_LIMIT);
    perf.log_dev(
        "tags.nourish",
        &format!(
            "wd={} it={} yt={} mb={} peers={} votes={} tags={} ms={}",
            wd_hits,
            it_hits,
            yt_hits,
            mb_hits,
            peer_hits,
            votes.len(),
            composed.join(","),
            t0.elapsed().as_millis()
        ),
    );
    StationTagResult {
        tags: composed,
        source: "seed_consensus".to_string(),
        rate_limited,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_music_entity_over_homonyms_in_wikidata() {
        // "Camarón" shrimp vs Camarón de la Isla flamenco singer
        let search_json = r#"{
            "search": [
                { "id": "Q12345", "label": "Camarón", "description": "crustacean species" },
                { "id": "Q312093", "label": "Camarón de la Isla", "description": "Spanish flamenco singer (1950–1992)" }
            ]
        }"#
        .as_bytes();
        assert_eq!(
            pick_wikidata_artist_qid(search_json, "Camaron de la isla").as_deref(),
            Some("Q312093")
        );

        // "Oasis" desert vs Oasis English rock band
        let oasis_json = br#"{
            "search": [
                { "id": "Q43742", "label": "oasis", "description": "isolated area of vegetation in a desert" },
                { "id": "Q38903", "label": "Oasis", "description": "English rock band" }
            ]
        }"#;
        assert_eq!(
            pick_wikidata_artist_qid(oasis_json, "Oasis").as_deref(),
            Some("Q38903")
        );

        // Musicians whose Wikidata bio mentions "television personality" or "film actor"
        // (e.g. Ozzy Osbourne) must NOT be rejected as TV shows or movies!
        let ozzy_json = br#"{
            "search": [
                { "id": "Q111111", "label": "Ozzy Osbourne", "description": "2011 American rock documentary film" },
                { "id": "Q222222", "label": "Ozzy Osbourne", "description": "American rock television series" },
                { "id": "Q133151", "label": "Ozzy Osbourne", "description": "English singer, songwriter and television personality (1948-2025)" }
            ]
        }"#;
        assert_eq!(
            pick_wikidata_artist_qid(ozzy_json, "Ozzy Osbourne").as_deref(),
            Some("Q133151")
        );
    }

    #[test]
    fn extracts_and_canonicalizes_wikidata_p136_genres() {
        let claims_json = br#"{
            "entities": {
                "Q312093": {
                    "claims": {
                        "P136": [
                            { "mainsnak": { "datavalue": { "value": { "id": "Q9764" } } } },
                            { "mainsnak": { "datavalue": { "value": { "id": "Q19999" } } } },
                            { "mainsnak": { "datavalue": { "value": { "id": "../bad" } } } }
                        ]
                    }
                }
            }
        }"#;
        let qids = extract_wikidata_genre_qids(claims_json, "Q312093");
        assert_eq!(qids, vec!["Q9764".to_string(), "Q19999".to_string()]);

        let labels_json = br#"{
            "entities": {
                "Q9764": { "labels": { "en": { "value": "flamenco" } } },
                "Q19999": { "labels": { "en": { "value": "New Flamenco" } } }
            }
        }"#;
        let tags = parse_wikidata_genre_labels(labels_json, &qids);
        assert_eq!(tags, vec!["flamenco".to_string(), "nuevo flamenco".to_string()]);

        // Trusted Wikidata genres strip trailing " music" and preserve valid subgenres even if
        // not listed in the closed YouTube whitelist (e.g. Laura Pausini's ballad/pop rock genres).
        let pausini_qids = vec![
            "Q37073".to_string(),
            "Q484641".to_string(),
            "Q850412".to_string(),
            "Q378988".to_string(),
            "Q999999".to_string(),
        ];
        let pausini_labels = br#"{
            "entities": {
                "Q37073": { "labels": { "en": { "value": "pop music" } } },
                "Q484641": { "labels": { "en": { "value": "pop rock" } } },
                "Q850412": { "labels": { "en": { "value": "Latin ballad" } } },
                "Q378988": { "labels": { "en": { "value": "adult contemporary music" } } },
                "Q999999": { "labels": { "en": { "value": "andalusian rock" } } }
            }
        }"#;
        let p_tags = parse_wikidata_genre_labels(pausini_labels, &pausini_qids);
        assert_eq!(
            p_tags,
            vec![
                "pop".to_string(),
                "pop rock".to_string(),
                "balada".to_string(),
                "adult contemporary".to_string(),
                "andalusian rock".to_string(),
            ]
        );
    }

    #[test]
    fn parses_itunes_track_earliest_decade_and_official_artist() {
        let itunes_json = r#"{
            "results": [
                {
                    "artistName": "Camarón de la Isla & Paco de Lucía",
                    "trackName": "Como El Agua (Remastered)",
                    "primaryGenreName": "Flamenco",
                    "releaseDate": "2012-05-01T12:00:00Z"
                },
                {
                    "artistName": "Camarón de la Isla",
                    "trackName": "Como El Agua",
                    "primaryGenreName": "Flamenco",
                    "releaseDate": "1981-01-01T12:00:00Z"
                },
                {
                    "artistName": "Unrelated Artist",
                    "trackName": "Agua",
                    "primaryGenreName": "Pop",
                    "releaseDate": "2023-01-01T12:00:00Z"
                }
            ]
        }"#
        .as_bytes();
        let info = parse_itunes_track_info(
            itunes_json,
            "Camaron de la isla y Paco de Lucia   Como El Agua",
            "Djoulou Ram",
        )
        .expect("should resolve coherent track");
        assert!(info.artist_name.unwrap().contains("Camarón"));
        assert_eq!(info.genre.as_deref(), Some("flamenco"));
        // Must pick earliest coherent release year (1981 -> 80s), not 2012 remaster!
        assert_eq!(info.decade.as_deref(), Some("80s"));

        // Must NOT prepend random fan channel "Djoulou Ram" to a full collab title!
        assert_eq!(
            build_itunes_search_query(
                "Camaron de la isla y Paco de Lucia   Como El Agua",
                "Djoulou Ram"
            ),
            "Camaron de la isla y Paco de Lucia Como El Agua"
        );
        // Topic short song title SHOULD prepend artist
        assert_eq!(
            build_itunes_search_query("Sparkle", "Tatsuro Yamashita - Topic"),
            "Tatsuro Yamashita Sparkle"
        );
        // Must strip trailing YouTube pipe noise ("|| Vídeo con") so iTunes matches cleanly
        assert_eq!(
            build_itunes_search_query("Cristian Castro - Por Amarte Así || Vídeo con", "Hot Gravity"),
            "Cristian Castro - Por Amarte Así"
        );
        // Must recognize quoted song titles (`Artist "Song"`) without prepending fan channels
        assert_eq!(
            build_itunes_search_query(
                r#"SANTOS BRAVOS "Kawasaki" | Color Coded Lyrics"#,
                "Yeontani"
            ),
            "SANTOS BRAVOS Kawasaki"
        );
        assert_eq!(
            extract_quick_artist_candidate(
                r#"SANTOS BRAVOS "Kawasaki" | Color Coded Lyrics"#,
                "Yeontani"
            )
            .as_deref(),
            Some("SANTOS BRAVOS")
        );

        // Also supports `wbgetclaims` response format (`/claims/P136`)
        let wbgetclaims_json = br#"{
            "claims": {
                "P136": [
                    { "mainsnak": { "datavalue": { "value": { "id": "Q183504" } } } }
                ]
            }
        }"#;
        assert_eq!(
            extract_wikidata_genre_qids(wbgetclaims_json, "Q261"),
            vec!["Q183504".to_string()]
        );

        // Must ignore Apple Store catch-all "Worldwide" genre AND never let a homonym artist
        // ("Laura Flores", 1985) contaminate the decade of "Laura Pausini - Emergencia de amor" (1998)
        let laura_json = br#"{
            "results": [
                {
                    "artistName": "Laura Pausini",
                    "trackName": "Emergencia de amor",
                    "primaryGenreName": "Worldwide",
                    "releaseDate": "1998-10-16T12:00:00Z"
                },
                {
                    "artistName": "Laura Flores",
                    "trackName": "Amor",
                    "primaryGenreName": "Latin",
                    "releaseDate": "1985-05-01T07:00:00Z"
                }
            ]
        }"#;
        let laura_info = parse_itunes_track_info(
            laura_json,
            "Laura Pausini - Emergencia de amor",
            "Laura Pausini",
        )
        .expect("should resolve Laura Pausini");
        assert_eq!(laura_info.artist_name.as_deref(), Some("Laura Pausini"));
        assert_eq!(laura_info.genre, None);
        assert_eq!(laura_info.decade.as_deref(), Some("90s"));

        // Mode beats a lone bogus Apple 1980s entry when >= 2 editions confirm 1998
        let laura_outlier_json = br#"{
            "results": [
                {
                    "artistName": "Laura Pausini",
                    "trackName": "Emergencia de amor",
                    "primaryGenreName": "Pop",
                    "releaseDate": "1985-01-01T00:00:00Z"
                },
                {
                    "artistName": "Laura Pausini",
                    "trackName": "Emergencia de amor",
                    "primaryGenreName": "Pop",
                    "releaseDate": "1998-10-16T12:00:00Z"
                },
                {
                    "artistName": "Laura Pausini",
                    "trackName": "Emergencia de amor (Album Version)",
                    "primaryGenreName": "Pop",
                    "releaseDate": "1998-10-20T12:00:00Z"
                }
            ]
        }"#;
        let laura_mode = parse_itunes_track_info(
            laura_outlier_json,
            "Laura Pausini - Emergencia de amor",
            "Laura Pausini",
        )
        .expect("should resolve Laura Pausini with mode");
        assert_eq!(laura_mode.decade.as_deref(), Some("90s"));
    }

    #[test]
    fn parses_wikidata_p434_mbid_claims_and_reverse_qid_search() {
        let p434_claims = br#"{
            "claims": {
                "P434": [
                    {
                        "mainsnak": {
                            "datavalue": {
                                "value": "65F4F0C5-EF9E-490C-AEE3-909E7AE6B2AB"
                            }
                        }
                    }
                ]
            }
        }"#;
        assert_eq!(
            extract_wikidata_artist_mbid(p434_claims).as_deref(),
            Some("65f4f0c5-ef9e-490c-aee3-909e7ae6b2ab")
        );

        let invalid_p434 = br#"{
            "claims": {
                "P434": [
                    { "mainsnak": { "datavalue": { "value": "not-a-uuid" } } }
                ]
            }
        }"#;
        assert_eq!(extract_wikidata_artist_mbid(invalid_p434), None);

        let reverse_search = br#"{
            "query": {
                "search": [
                    { "ns": 0, "title": "Q15920" }
                ]
            }
        }"#;
        assert_eq!(
            extract_wikidata_qid_from_p434_search(reverse_search).as_deref(),
            Some("Q15920")
        );

        // P136 preferred rank: if any claim is marked `preferred`, ONLY preferred genres count
        // (ignoring `normal` and `deprecated` claims).
        let p136_preferred = br#"{
            "claims": {
                "P136": [
                    { "rank": "normal", "mainsnak": { "datavalue": { "value": { "id": "Q11399" } } } },
                    { "rank": "preferred", "mainsnak": { "datavalue": { "value": { "id": "Q38848" } } } },
                    { "rank": "deprecated", "mainsnak": { "datavalue": { "value": { "id": "Q37073" } } } }
                ]
            }
        }"#;
        assert_eq!(
            extract_wikidata_genre_qids(p136_preferred, "Q15920"),
            vec!["Q38848".to_string()]
        );

        // Bilingual & nested/double/truncated parenthesis cleaning for Wikidata queries
        assert_eq!(clean_wikidata_artist_query("정국 (Jung Kook)"), "Jung Kook");
        assert_eq!(clean_wikidata_artist_query("정국 (Jung Kook"), "Jung Kook");
        assert_eq!(
            clean_wikidata_artist_query("방탄소년단 (BTS) (Official)"),
            "BTS"
        );
        assert_eq!(
            clean_wikidata_artist_query("정국 (Jung Kook (BTS))"),
            "Jung Kook"
        );
        assert_eq!(
            clean_wikidata_artist_query("山下達郎 (Tatsuro Yamashita) - Topic"),
            "Tatsuro Yamashita"
        );
        assert_eq!(
            clean_wikidata_artist_query("Artist (Feat. Guest) (Official Video)"),
            "Artist"
        );
        assert_eq!(
            clean_wikidata_artist_query("P.O.D. (Band)"),
            "P.O.D."
        );
        assert_eq!(
            clean_wikidata_artist_query("Sunn O)))"),
            "Sunn O"
        );
        // Pure parenthesized weird name falls back safely without returning empty
        assert_eq!(clean_wikidata_artist_query("(((O)))"), "(((O)))");
    }
}
