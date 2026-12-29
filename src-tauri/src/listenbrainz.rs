//! Decoupled **ListenBrainz Similar Artists** provider (`labs.api.listenbrainz.org`).
//!
//! Fetches deterministic collaborative-filtering artist neighbors from real community listening
//! sessions (zero accounts, zero cookies, zero API keys). Completely optional: if ListenBrainz
//! times out (>3s), errors, changes schema, or returns fewer than `MIN_LB_NEIGHBORS` (8) artists,
//! returns an empty `Vec` silently so the YTM + Wikidata engine runs identically as fallback.

use crate::perflog::PerfLogger;
use crate::proxy::ProxyState;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant};
use url::Url;

const LB_LABS_HOST: &str = "labs.api.listenbrainz.org";
const LB_SIMILAR_ARTISTS_URL: &str = "https://labs.api.listenbrainz.org/similar-artists/json";
const LB_HTTP_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_LB_RESPONSE_BYTES: usize = 128 * 1024;
const LB_CACHE_TTL: Duration = Duration::from_secs(30 * 60);
const LB_CACHE_MAX: usize = 64;

/// Minimum number of valid similar artists required to trust a ListenBrainz result;
/// below this threshold (e.g. niche regional acts), ignore silently and rely on YTM.
pub const MIN_LB_NEIGHBORS: usize = 8;
/// Maximum Top N similar artists injected from ListenBrainz for a seed artist
/// (beyond Top 15, session co-listening drifts heavily toward generic global rock/pop hubs).
pub const LB_TOP_INJECT_LIMIT: usize = 15;

/// Active ListenBrainz Labs collaborative-filtering algorithms tried in order.
const LB_ALGORITHMS: &[&str] = &[
    "session_based_days_7500_session_300_contribution_5_threshold_10_limit_100_filter_True_skip_30",
    "session_based_days_9000_session_300_contribution_5_threshold_15_limit_50_skip_30",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LbSimilarArtist {
    pub mbid: String,
    pub name: String,
    pub score: u64,
    /// 0-indexed position after sorting by descending ListenBrainz score.
    pub rank: usize,
}

fn shared_lb_client() -> Option<&'static reqwest::Client> {
    static CLIENT: OnceLock<Option<reqwest::Client>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(LB_HTTP_TIMEOUT)
                .build()
                .ok()
        })
        .as_ref()
}

fn lb_user_agent() -> String {
    format!(
        "AmpEar/{} (https://github.com/Josewcab/AmpEar)",
        env!("CARGO_PKG_VERSION")
    )
}

fn lb_cache() -> &'static StdMutex<HashMap<String, (Instant, Vec<LbSimilarArtist>)>> {
    static CACHE: OnceLock<StdMutex<HashMap<String, (Instant, Vec<LbSimilarArtist>)>>> =
        OnceLock::new();
    CACHE.get_or_init(|| StdMutex::new(HashMap::new()))
}

fn cache_get(mbid: &str) -> Option<Vec<LbSimilarArtist>> {
    let mut guard = lb_cache().lock().ok()?;
    let now = Instant::now();
    if let Some((ts, val)) = guard.get(mbid) {
        if now.duration_since(*ts) <= LB_CACHE_TTL {
            return Some(val.clone());
        }
        guard.remove(mbid);
    }
    None
}

fn cache_put(mbid: String, val: Vec<LbSimilarArtist>) {
    if let Ok(mut guard) = lb_cache().lock() {
        if guard.len() >= LB_CACHE_MAX && !guard.contains_key(&mbid) {
            if let Some(oldest) = guard
                .iter()
                .min_by_key(|(_, (ts, _))| *ts)
                .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest);
            }
        }
        guard.insert(mbid, (Instant::now(), val));
    }
}

/// Validates a canonical 36-char UUID (`8-4-4-4-12` ASCII hex + hyphens).
pub fn is_valid_mbid(id: &str) -> bool {
    let bytes = id.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (i, &b) in bytes.iter().enumerate() {
        if matches!(i, 8 | 13 | 18 | 23) {
            if b != b'-' {
                return false;
            }
        } else if !b.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

fn sanitize_lb_artist_name(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .filter(|&c| {
            !c.is_control()
                && !matches!(
                    c,
                    '\u{202A}'..='\u{202E}'
                        | '\u{2066}'..='\u{2069}'
                        | '\u{200E}'
                        | '\u{200F}'
                        | '\u{FEFF}'
                )
        })
        .take(120)
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.chars().count() < 2 {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Additive ListenBrainz signal (`1..=12`) decaying smoothly by rank within the returned list:
/// rank 0 -> `+12`, middle -> `+6`, tail -> `+1`. Returns `0` if `total == 0` or `rank >= total`.
pub fn listenbrainz_signal_points(rank: usize, total: usize) -> i32 {
    if total == 0 || rank >= total {
        return 0;
    }
    let ratio = 1.0 - (rank as f64 / total as f64);
    (12.0 * ratio).round().clamp(1.0, 12.0) as i32
}

#[derive(Debug, Deserialize)]
struct RawLbSimilarItem {
    #[serde(default)]
    artist_mbid: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    score: f64,
}

/// Pure parser for `labs.api.listenbrainz.org/similar-artists/json` array payloads.
/// Rejects malformed MBIDs, self-references, non-positive scores, and control/bidi characters.
pub fn parse_similar_artists_json(
    bytes: &[u8],
    seed_mbid: &str,
    max_items: usize,
) -> Vec<LbSimilarArtist> {
    let Ok(raw_items) = serde_json::from_slice::<Vec<RawLbSimilarItem>>(bytes) else {
        return Vec::new();
    };
    let seed_low = seed_mbid.trim().to_ascii_lowercase();
    let mut seen_mbids: HashSet<String> = HashSet::new();
    let mut cleaned: Vec<(String, String, u64)> = Vec::new();

    for item in raw_items.into_iter().take(120) {
        let mbid = item.artist_mbid.trim().to_ascii_lowercase();
        if !is_valid_mbid(&mbid) || mbid == seed_low || !seen_mbids.insert(mbid.clone()) {
            continue;
        }
        let Some(name) = sanitize_lb_artist_name(&item.name) else {
            continue;
        };
        if !item.score.is_finite() || item.score <= 0.0 {
            continue;
        }
        let score_u64 = item.score.round().max(1.0) as u64;
        cleaned.push((mbid, name, score_u64));
    }

    cleaned.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.1.cmp(&b.1)));
    cleaned
        .into_iter()
        .take(max_items)
        .enumerate()
        .map(|(rank, (mbid, name, score))| LbSimilarArtist {
            mbid,
            name,
            score,
            rank,
        })
        .collect()
}

fn is_json_content_type(ct: Option<&str>) -> bool {
    let Some(val) = ct else {
        return false;
    };
    let mime = val.split(';').next().unwrap_or("").trim();
    mime.eq_ignore_ascii_case("application/json")
}

async fn fetch_lb_once(
    seed_mbid: &str,
    algorithm: &str,
    proxy: &ProxyState,
) -> Result<Vec<u8>, u16> {
    let Ok(mut url) = Url::parse(LB_SIMILAR_ARTISTS_URL) else {
        return Err(0);
    };
    url.query_pairs_mut()
        .append_pair("artist_mbids", seed_mbid)
        .append_pair("algorithm", algorithm);

    if url.scheme() != "https" || url.host_str() != Some(LB_LABS_HOST) {
        return Err(0);
    }
    if proxy.verify_host_public(&url).await.is_err() {
        return Err(0);
    }
    let Some(client) = shared_lb_client() else {
        return Err(0);
    };
    let mut resp = tokio::time::timeout(
        LB_HTTP_TIMEOUT,
        client
            .get(url)
            .header("User-Agent", lb_user_agent())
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
    if !is_json_content_type(ct) {
        return Err(415);
    }
    if resp
        .content_length()
        .is_some_and(|len| len as usize > MAX_LB_RESPONSE_BYTES)
    {
        return Err(413);
    }

    let mut buf = Vec::with_capacity(8192);
    while let Some(chunk) = tokio::time::timeout(LB_HTTP_TIMEOUT, resp.chunk())
        .await
        .map_err(|_| 408u16)?
        .map_err(|_| 0u16)?
    {
        if buf.len().saturating_add(chunk.len()) > MAX_LB_RESPONSE_BYTES {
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

/// Fetches up to `LB_TOP_INJECT_LIMIT` (25) similar artists from ListenBrainz Labs for a seed
/// MusicBrainz artist UUID (`mbid`). Returns an empty `Vec` silently on timeout, error, or when
/// fewer than `MIN_LB_NEIGHBORS` (8) similar artists exist.
pub async fn fetch_similar_artists_by_mbid(
    seed_mbid: &str,
    seed_name: &str,
    proxy: &ProxyState,
    perf: &PerfLogger,
) -> Vec<LbSimilarArtist> {
    let clean_mbid = seed_mbid.trim().to_ascii_lowercase();
    if !is_valid_mbid(&clean_mbid) {
        return Vec::new();
    }
    if let Some(cached) = cache_get(&clean_mbid) {
        return cached;
    }

    let t0 = Instant::now();
    let mut last_err: u16 = 0;
    for &algo in LB_ALGORITHMS {
        match fetch_lb_once(&clean_mbid, algo, proxy).await {
            Ok(bytes) => {
                let parsed = parse_similar_artists_json(&bytes, &clean_mbid, LB_TOP_INJECT_LIMIT);
                if parsed.len() >= MIN_LB_NEIGHBORS {
                    let preview: Vec<&str> =
                        parsed.iter().take(6).map(|a| a.name.as_str()).collect();
                    perf.log_dev(
                        "lb.similar",
                        &format!(
                            "hit=true seed={} mbid={} count={} top=[{}] ms={}",
                            seed_name,
                            clean_mbid,
                            parsed.len(),
                            preview.join(","),
                            t0.elapsed().as_millis()
                        ),
                    );
                    cache_put(clean_mbid, parsed.clone());
                    return parsed;
                }
                // Sparse ListenBrainz coverage (< 8 neighbors): try fallback algo or return empty
                last_err = 200;
            }
            Err(code) => {
                last_err = code;
                if code == 0 || code == 408 || code == 429 || code == 503 {
                    break;
                }
            }
        }
    }

    perf.log_dev(
        "lb.similar",
        &format!(
            "hit=false seed={} mbid={} code={} ms={}",
            seed_name,
            clean_mbid,
            last_err,
            t0.elapsed().as_millis()
        ),
    );
    // Cache sparse `200` results for 30 min so we don't re-hit LB; don't cache transient failures.
    if last_err == 200 {
        cache_put(clean_mbid, Vec::new());
    }
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_mbids_sanitizes_payload_and_scores_ranks() {
        assert!(is_valid_mbid("65f4f0c5-ef9e-490c-aee3-909e7ae6b2ab"));
        assert!(!is_valid_mbid("not-a-uuid"));
        assert!(!is_valid_mbid("65f4f0c5-ef9e-490c-aee3-909e7ae6b2a"));

        let raw = br#"[
            { "artist_mbid": "65f4f0c5-ef9e-490c-aee3-909e7ae6b2ab", "name": "Metallica", "score": 9999 },
            { "artist_mbid": "a9044915-8be3-4c7e-b11f-9e2d2ea0a91e", "name": "Megadeth", "score": 4520 },
            { "artist_mbid": "bdacc37b-8633-4bf8-9dd7-469c9ee7c547", "name": "Slayer\u0007", "score": 3890 },
            { "artist_mbid": "invalid-id", "name": "Bad Actor", "score": 9000 },
            { "artist_mbid": "ca891d65-d9b0-4258-89f7-e6ba29d83767", "name": "Iron Maiden", "score": 5100 },
            { "artist_mbid": "a9044915-8be3-4c7e-b11f-9e2d2ea0a91e", "name": "Megadeth Dup", "score": 100 }
        ]"#;

        let parsed = parse_similar_artists_json(
            raw,
            "65f4f0c5-ef9e-490c-aee3-909e7ae6b2ab",
            LB_TOP_INJECT_LIMIT,
        );
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0].name, "Iron Maiden");
        assert_eq!(parsed[0].rank, 0);
        assert_eq!(parsed[1].name, "Megadeth");
        assert_eq!(parsed[1].rank, 1);
        assert_eq!(parsed[2].name, "Slayer");
        assert_eq!(parsed[2].rank, 2);

        // Rank signal decays smoothly from 12 down to 1
        assert_eq!(listenbrainz_signal_points(0, 25), 12);
        assert_eq!(listenbrainz_signal_points(12, 25), 6);
        assert_eq!(listenbrainz_signal_points(24, 25), 1);
        assert_eq!(listenbrainz_signal_points(0, 0), 0);
    }
}
