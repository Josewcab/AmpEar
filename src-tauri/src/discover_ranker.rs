use crate::youtube::{
    clean_music_title, is_official_audio_title, strip_topic_suffix, SearchResultItem,
};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone)]
pub struct RelatedRawHit {
    pub id: String,
    pub title: String,
    pub channel: String,
    pub duration: Option<f64>,
    pub is_live: bool,
    pub is_topic_channel: bool,
    pub is_verified_artist: bool,
    /// True when `channel` comes from a structured artist field (YouTube Music `WEB_REMIX`,
    /// `- Topic`, or verified artist channel) rather than an untrusted/free-form uploader name.
    pub has_structured_artist: bool,
    pub view_count: Option<u64>,
    pub from_mix: bool,
    pub from_sidebar: bool,
    pub from_anchor_mix: bool,
    pub from_peer_mix: bool,
    pub mix_source_count: u8,
    pub from_tag_search: bool,
    pub mix_rank: usize,
    pub detected_tags: Vec<String>,
    pub category: Option<String>,
}

#[derive(Debug, Clone)]
pub struct TagSample {
    pub channel: String,
    pub keywords: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TagSource {
    Wikidata,
    Itunes,
    MusicBrainz,
    Youtube,
    YtmPeers,
    YtmTrack,
}

#[derive(Debug, Clone)]
pub struct TagVote {
    pub tag: String,
    pub source: TagSource,
    /// Station track slot (`0` = seed, `1` = track #2, `2` = track #3)
    pub track_idx: u8,
    pub base_weight: u32,
}

#[derive(Debug, Clone, Default)]
pub struct DiscoverOptions<'a> {
    pub strict_mode: bool,
    pub tags: &'a [String],
    pub manual_tags: &'a [String],
    pub avoid_artists: &'a [String],
    pub seed_title: Option<&'a str>,
    pub seed_artist: Option<&'a str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub enum ArtistStyleFit {
    Clash = 0,
    Unknown = 1,
    Compatible = 2,
    Secondary = 3,
    Primary = 4,
}

/// Structured station tag profile separating immutable seed-own genres (`own_tags`) from
/// gradual-weight peer neighborhood genres (`neighborhood_tags`).
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct StationTagProfile {
    pub own_tags: Vec<String>,
    pub manual_tags: Vec<String>,
    pub neighborhood_tags: Vec<(String, f32)>,
    /// Optional single neighborhood tag promoted into `own_tags` when the seed had `< 2` specific own tags.
    pub promoted_tag: Option<String>,
    /// Optional direct same-family umbrella implied by tag #1 (e.g. `pop latino` -> `pop`,
    /// `thrash metal` -> `metal`, NEVER crossing `Metal` -> `rock`) awarded at `72g` (`Secondary`).
    pub implicit_umbrella: Option<String>,
}

impl StationTagProfile {
    /// Formats a compact diagnostic summary for `[PERF]` logs, e.g.:
    /// `heavy metal=own,thrash metal=own,metal=imp,hard rock=nbr(w=1.00)`
    pub fn format_log_summary(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        for t in &self.own_tags {
            if self.promoted_tag.as_deref() == Some(t.as_str()) {
                parts.push(format!("{}=own(promo)", t));
            } else {
                parts.push(format!("{}=own", t));
            }
        }
        if let Some(ref imp) = self.implicit_umbrella {
            parts.push(format!("{}=imp", imp));
        }
        for (t, w) in &self.neighborhood_tags {
            parts.push(format!("{}=nbr(w={:.2})", t, w));
        }
        parts.join(",")
    }
}

/// Result of evaluating an artist's Wikidata genres against a `StationTagProfile`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ArtistGenreEval {
    pub style_fit: ArtistStyleFit,
    /// Distinct specific (non-umbrella) OWN station tags matched in the artist's core genres.
    pub specific_own_count: u8,
    /// True ONLY when the artist matches a REAL (non-promoted) specific own tag in its core genres
    /// (required for unvalidated ListenBrainz-only direct admission).
    pub matched_real_own_specific: bool,
    /// True if an own tag was matched only in position >= 3 of a sprawling (>=5) Wikidata list.
    pub is_tail_match: bool,
    /// Fraction (`0.0..=1.0`) of the artist's SPECIFIC (non-umbrella) genres whose musical family
    /// does NOT belong to the seed's own families (`0.0` when artist has 0 specific genres).
    pub foreign_specific_ratio: f32,
    /// True when `Compatible` (`42g`) was granted ONLY via an explicit cross-family bridge
    /// (e.g. `pop latino <-> rock en español`), outside `own_families`; such nodes must NOT
    /// expand without a direct YTM edge to the seed.
    pub via_bridge_only: bool,
    /// Base genre points before graph-evidence promotion or foreign-genre demotion
    /// (`100..110` P, `96..106` S spec, `72` S generic/tail, `1..=42` C, `16` U, `-999` Clash).
    pub base_genre_pts: i32,
}

impl ArtistGenreEval {
    /// True when the artist matches a specific OWN genre of the seed cleanly (never tail/generic/C).
    pub fn is_strong_own_match(self) -> bool {
        !self.is_tail_match
            && (self.style_fit == ArtistStyleFit::Primary
                || (self.style_fit == ArtistStyleFit::Secondary && self.specific_own_count >= 1))
    }

    /// True when the artist matches a REAL (non-`promo`) specific OWN genre cleanly.
    pub fn is_strong_real_own_match(self) -> bool {
        self.matched_real_own_specific && self.is_strong_own_match()
    }
}

#[derive(Debug, Clone, Default)]
pub struct CurateTrace {
    pub clash_dropped: Vec<String>,
    pub category_dropped: usize,
    pub top_picked: Vec<String>,
}

/// Dedicated ranking, deduplication & diversity engine for Discover (`Descubrir`) radio playlists.
/// Completely decoupled from HTTP transport (`youtube.rs`) and regular search ranking (`search_ranker.rs`).
pub struct DiscoverRanker;

impl DiscoverRanker {
    /// Single source of truth (shared by `DiscoverRanker::curate` and `artist_radio`) that detects
    /// alternative/non-studio song versions (acoustic, live, unplugged, remix, instrumental, solo
    /// cuts like `(sólo Alex)`) using diacritic-folded text scoped to `(...)`, `[...]`, or edition
    /// suffixes after ` - `. Clean studio labels (`Remastered`, `Official Audio/Video`, `Lyric`,
    /// `Radio Edit`, `Album Version`) and regular song titles like `Live Forever` or `(Solo tú)`
    /// are never flagged.
    pub fn has_alt_version_marker(title: &str) -> bool {
        let folded = fold_latin_str(&title.to_lowercase());
        if folded.trim().is_empty() {
            return false;
        }

        // Unambiguous non-studio phrases even outside parentheses
        const GLOBAL_ALT_PHRASES: &[&str] = &[
            "live at ",
            "live in ",
            "live from ",
            "live on ",
            "en vivo",
            "en directo",
            "en concierto",
            "mtv unplugged",
            "unplugged",
            "acoustic session",
            "radio session",
            "tiny desk",
            "live session",
            "live sessions",
        ];
        if GLOBAL_ALT_PHRASES.iter().any(|p| folded.contains(p)) {
            return true;
        }

        // Helper: tokenize an alphanumeric-only word list from a qualifier segment
        fn seg_words(seg: &str) -> Vec<&str> {
            seg.split(|c: char| !c.is_ascii_alphanumeric())
                .filter(|w| !w.is_empty())
                .collect()
        }

        // 1. Inspect every `(...)` and `[...]` qualifier segment
        const BRACKET_ALT_WORDS: &[&str] = &[
            "live",
            "directo",
            "concierto",
            "unplugged",
            "acoustic",
            "acustico",
            "acustica",
            "stripped",
            "orquestal",
            "orchestral",
            "symphonic",
            "sinfonico",
            "sinfonica",
            "remix",
            "rmx",
            "rework",
            "bootleg",
            "mashup",
            "megamix",
            "nightcore",
            "instrumental",
            "karaoke",
            "acapella",
            "demo",
            "cover",
            "session",
            "sessions",
            "sesion",
            "sesiones",
            "festival",
            "tour",
        ];
        const BRACKET_ALT_PHRASES: &[&str] = &[
            "en vivo",
            "en directo",
            "en concierto",
            "club mix",
            "dub mix",
            "extended mix",
            "extended version",
            "dj mix",
            "vip mix",
            "sped up",
            "speed up",
            "slowed",
            "backing track",
            "a cappella",
            "piano version",
            "version piano",
            "string version",
            "solo version",
            "version solo",
            "solo acoustic",
            "solo piano",
            "bbc radio",
            "tiny desk",
            "lo-fi",
            "lofi",
        ];
        // Common Spanish/English lyric words after "solo " that indicate a song subtitle like
        // `(Solo tú)` rather than a stripped single-vocalist edition like `(sólo Alex)`.
        const SOLO_LYRIC_STOPWORDS: &[&str] = &[
            "tu", "ti", "yo", "por", "para", "un", "una", "el", "la", "los", "las", "si", "con",
            "sin", "de", "del", "en", "a", "al", "me", "te", "se", "nos", "lo", "le", "mi", "mis",
            "que", "quiero", "contigo", "esta", "este", "noche", "vez", "unidos", "juntos", "my",
            "you", "for", "with", "in", "on", "the", "and", "to", "one", "more", "time", "tonight",
        ];

        let mut bracket_segments: Vec<&str> = Vec::new();
        let bytes = folded.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            let close_ch = match bytes[i] {
                b'(' => b')',
                b'[' => b']',
                _ => {
                    i += 1;
                    continue;
                }
            };
            let start = i + 1;
            let mut j = start;
            while j < bytes.len() && bytes[j] != close_ch {
                j += 1;
            }
            if j > start {
                bracket_segments.push(folded[start..j].trim());
            }
            i = if j < bytes.len() { j + 1 } else { j };
        }

        for seg in bracket_segments {
            if seg.is_empty() {
                continue;
            }
            if BRACKET_ALT_PHRASES.iter().any(|p| seg.contains(p)) {
                return true;
            }
            let words = seg_words(seg);
            if words.iter().any(|w| BRACKET_ALT_WORDS.contains(w)) {
                return true;
            }
            // Catch `(sólo Alex)` / `(solo Pablo)` stripped single-vocalist cuts without false
            // positives on lyrical subtitles like `(Solo tú)` or `(Solo por hoy)`.
            if words.len() >= 2
                && words.len() <= 3
                && words[0] == "solo"
                && !SOLO_LYRIC_STOPWORDS.contains(&words[1])
            {
                return true;
            }
        }

        // 2. Inspect trailing edition suffixes after ` - ` (carefully avoiding `"Artist - Live Forever"`)
        for sep in [" - ", " – ", " — "] {
            if let Some((_, rhs)) = folded.rsplit_once(sep) {
                let suffix = rhs.trim();
                if suffix.is_empty() {
                    continue;
                }
                const CLEAN_SUFFIX_ALLOWLIST: &[&str] = &[
                    "remaster",
                    "remastered",
                    "remasterizado",
                    "remasterizada",
                    "official",
                    "official audio",
                    "official video",
                    "official music video",
                    "official lyric video",
                    "audio",
                    "video",
                    "lyric video",
                    "lyrics",
                    "letra",
                    "radio edit",
                    "album version",
                    "single version",
                    "studio version",
                    "original version",
                    "explicit",
                    "clean",
                ];
                if CLEAN_SUFFIX_ALLOWLIST.iter().any(|w| suffix == *w) {
                    continue;
                }
                const EXACT_SUFFIX_ALTS: &[&str] = &[
                    "live",
                    "acoustic",
                    "acustico",
                    "acustica",
                    "unplugged",
                    "remix",
                    "rmx",
                    "instrumental",
                    "karaoke",
                    "demo",
                    "stripped",
                    "en vivo",
                    "en directo",
                    "directo",
                    "en concierto",
                    "version acustica",
                    "acoustic version",
                    "solo version",
                    "version solo",
                    "piano version",
                    "version piano",
                    "orchestral version",
                    "version orquestal",
                    "radio session",
                    "acoustic session",
                ];
                if EXACT_SUFFIX_ALTS.iter().any(|a| suffix == *a) {
                    return true;
                }
                const PREFIX_SUFFIX_ALTS: &[&str] = &[
                    "live at ",
                    "live in ",
                    "live from ",
                    "live on ",
                    "live version",
                    "live session",
                    "live 19",
                    "live 20",
                    "en vivo",
                    "en directo",
                    "en concierto",
                    "acoustic ",
                    "acustico ",
                    "acustica ",
                    "version acustica",
                    "unplugged",
                    "remix",
                    "instrumental",
                    "karaoke",
                    "stripped",
                    "demo ",
                    "radio session",
                    "tiny desk",
                    "mtv unplugged",
                    "bbc radio",
                ];
                if PREFIX_SUFFIX_ALTS.iter().any(|p| suffix.starts_with(p)) {
                    return true;
                }
                const ENDING_SUFFIX_ALTS: &[&str] = &[
                    " live",
                    " remix",
                    " rmx",
                    " acoustic",
                    " acustico",
                    " acustica",
                    " unplugged",
                    " instrumental",
                    " karaoke",
                    " demo",
                    " en vivo",
                    " en directo",
                    " session",
                    " sessions",
                    " solo version",
                    " version solo",
                ];
                if ENDING_SUFFIX_ALTS.iter().any(|e| suffix.ends_with(e)) {
                    return true;
                }
            }
        }

        false
    }

    /// Rejects typical non-music / low-quality upload noise from Discover recommendations.
    pub fn is_non_music_junk_title(title: &str, allow_long_form: bool) -> bool {
        let lower = title.to_lowercase();
        const JUNK_PHRASES: &[&str] = &[
            "reaction",
            "reacción",
            "reaccion",
            "tutorial",
            "karaoke",
            "instrumental",
            "backing track",
            "no vocals",
            "no vocal",
            "minus one",
            "sing along",
            "off vocal",
            "how to play",
            "guitar lesson",
            "piano lesson",
            "drum lesson",
            "vocal coach",
            "behind the scenes",
            "making of",
            "interview",
            "entrevista",
            "howard stern",
            "stern show",
            "tonight show",
            "late show",
            "late night with",
            "jimmy fallon",
            "jimmy kimmel",
            "ellen show",
            "live on the",
            "live lounge",
            "medley",
            "mashup",
            "megamix",
            "songs in ",
            "album review",
            "track review",
            "top 10",
            "top 20",
            "full album",
            "álbum completo",
            "album completo",
            "1 hour",
            "1 hora",
            "2 hours",
            "3 hours",
            "10 hours",
            "sped up",
            "speed up",
            "slowed + reverb",
            "slowed and reverb",
            "nightcore",
            "8d audio",
            "8d music",
            "megamix",
            "nonstop mix",
            "non-stop mix",
            "playlist mix",
        ];
        if JUNK_PHRASES.iter().any(|p| lower.contains(p)) {
            return true;
        }
        if !allow_long_form && (lower.contains("podcast") || lower.contains("audiobook")) {
            return true;
        }
        false
    }

    /// Filters out channels dedicated to karaoke backing tracks or spoken TV/radio talk shows.
    pub fn is_non_music_junk_channel(channel: &str) -> bool {
        let lower = channel.to_lowercase();
        const JUNK_CHANNELS: &[&str] = &[
            "karaoke",
            "karafun",
            "sing king",
            "howard stern",
            "tonight show",
            "late show",
            "jimmy fallon",
            "jimmy kimmel",
            "ellen show",
        ];
        JUNK_CHANNELS.iter().any(|p| lower.contains(p))
    }

    /// Detects duplicate alternate versions of the same song
    /// (e.g. `SANTOS BRAVOS "0%" DEBUT VISUALIZER` vs `SANTOS BRAVOS “0%” Official MV`,
    /// `Stand By Me (Lirik) - Oasis` vs `Oasis - Stand By Me`).
    pub fn are_duplicate_titles(title_a: &str, title_b: &str) -> bool {
        let ta = canonical_song_tokens(title_a);
        let tb = canonical_song_tokens(title_b);
        if ta.is_empty() || tb.is_empty() {
            return false;
        }
        // Exact canonical word-set equality (order-independent, whole-word so "amor" != "roma")
        if ta == tb {
            return true;
        }
        // Whole-word set containment: if all tokens of the shorter title (len >= 3) appear inside
        // the longer title, it is the same song with extra edition/show/language words.
        let all_inter = ta.intersection(&tb).count();
        let all_min = ta.len().min(tb.len());
        if all_min >= 3 && all_inter == all_min {
            return true;
        }
        // Core song part match + shared artist/context token
        let core_a = canonical_song_tokens(&core_title_part(title_a));
        let core_b = canonical_song_tokens(&core_title_part(title_b));
        if !core_a.is_empty() && core_a == core_b {
            if all_inter > core_a.len() || core_a.len() >= 2 {
                return true;
            }
        }
        // Strong subset match only when both share the core song part (prevents matching two different songs by the same artist)
        if !core_a.is_empty() && !core_b.is_empty() {
            let core_inter = core_a.intersection(&core_b).count();
            let core_min = core_a.len().min(core_b.len());
            if core_inter == core_min && all_min >= 2 && all_inter * 4 >= all_min * 3 {
                return true;
            }
        }
        false
    }

    /// Fast static dictionary + structural corporate/label filter for YouTube SEO spam & non-genre metadata.
    pub fn is_seo_junk_tag(tag: &str) -> bool {
        let lower = tag.trim().to_lowercase();
        let folded = fold_latin_str(&lower);
        // Structural corporate / record-label / distributor / platform / user-meta rejection
        const JUNK_SUBSTRINGS: &[&str] = &[
            "sony music",
            "universal music",
            "warner music",
            "columbia records",
            "atlantic records",
            "virgin records",
            "capitol records",
            "island records",
            "republic records",
            "interscope",
            "parlophone",
            "polydor",
            "def jam",
            "rca records",
            "epic records",
            "elektra records",
            "geffen records",
            "bmg ",
            " bmg",
            "emi ",
            " emi",
            "music group",
            "music europe",
            "music spain",
            "music latin",
            "music mexico",
            "music france",
            "music germany",
            "music uk",
            "music japan",
            "music italy",
            "music brasil",
            "music brazil",
            "music entertainment",
            "recordings",
            "publishing",
            "distribution",
            "productions",
            "entertainment",
            "vevo",
            "distrokid",
            "tunecore",
            "cd baby",
            "the orchard",
            "believe music",
            "seen live",
            "under 2000 listeners",
            "albums i own",
            "favorite",
            "favourite",
            "official video",
            "official audio",
            "lyric video",
            "music video",
            " s.l",
            " s.a",
            " gmbh",
            " llc",
            " ltd",
            " inc",
            " corp",
            "records",
            "channel",
            "official",
            "oficial",
            "youtube",
            "spotify",
            "tiktok",
            "instagram",
        ];
        if JUNK_SUBSTRINGS.iter().any(|sub| folded.contains(sub)) {
            return true;
        }
        matches!(
            lower.as_str(),
            "music"
                | "musica"
                | "música"
                | "song"
                | "songs"
                | "cancion"
                | "canción"
                | "canciones"
                | "track"
                | "tracks"
                | "audio"
                | "video"
                | "videos"
                | "official"
                | "oficial"
                | "official video"
                | "official audio"
                | "official music video"
                | "official lyric video"
                | "official visualizer"
                | "music video"
                | "videoclip"
                | "video oficial"
                | "audio oficial"
                | "mv"
                | "lyric"
                | "lyrics"
                | "letra"
                | "letras"
                | "lyric video"
                | "lyrics video"
                | "hd"
                | "hq"
                | "4k"
                | "uhd"
                | "1080p"
                | "720p"
                | "full"
                | "full song"
                | "full audio"
                | "full album"
                | "album"
                | "álbum"
                | "single"
                | "ep"
                | "new"
                | "new music"
                | "new song"
                | "nuevo"
                | "nueva"
                | "best"
                | "best songs"
                | "top"
                | "top hits"
                | "hits"
                | "hit"
                | "popular"
                | "trending"
                | "viral"
                | "tiktok"
                | "tiktok song"
                | "tiktok music"
                | "shorts"
                | "reel"
                | "reels"
                | "playlist"
                | "mix"
                | "radio"
                | "live"
                | "en vivo"
                | "en directo"
                | "directo"
                | "concert"
                | "concierto"
                | "cover"
                | "remix"
                | "version"
                | "versión"
                | "remaster"
                | "remastered"
                | "topic"
                | "tema"
                | "vevo"
                | "records"
                | "entertainment"
                | "sme"
                | "umg"
                | "wmg"
                | "pias"
                | "awal"
                | "vydia"
                | "s.l"
                | "s.l."
                | "s.a"
                | "s.a."
                | "s.r.l"
                | "llc"
                | "inc"
                | "ltd"
                | "gmbh"
                | "corp"
                | "universal music"
                | "universal music spain"
                | "sony music"
                | "warner music"
                | "columbia records"
                | "atlantic records"
                | "emi"
                | "bmg"
                | "polygram"
                | "youtube"
                | "youtube music"
                | "spotify"
                | "soundcloud"
                | "apple music"
                | "download"
                | "free"
                | "sub"
                | "subs"
                | "subtitulado"
                | "sub español"
                | "sub espanol"
                | "traducida"
                | "traduccion"
                | "traducción"
                | "feat"
                | "ft"
                | "prod"
                | "by"
                | "the"
                | "and"
                | "with"
                | "from"
                | "for"
                | "you"
                | "me"
                | "my"
                | "love"
                | "life"
                | "de"
                | "la"
                | "el"
                | "los"
                | "las"
                | "del"
                | "con"
                | "para"
                | "por"
                | "que"
                | "una"
                | "uno"
                | "suscribete"
                | "subscribe"
                | "channel"
                | "canal"
                | "performance"
                | "visualizer"
                | "choreography"
                | "dance practice"
                | "fancam"
                | "karaoke"
                | "reaction"
                | "review"
                | "tutorial"
                | "sped up"
                | "slowed"
                | "nightcore"
                | "8d"
                | "8d audio"
                | "high quality"
                | "good music"
                | "great music"
                | "listen"
                | "streaming"
                | "band"
                | "drums"
                | "guitar"
                | "bass"
                | "piano"
                | "vocals"
                | "singer"
                | "artist"
                | "musician"
                | "group"
                | "gibson"
                | "fender"
                | "acoustic guitar"
                | "electric guitar"
                | "europe"
                | "spain"
                | "usa"
                | "uk"
                | "id"
                | "air"
                | "fnp"
                // Portuguese (PT / BR)
                | "clipe"
                | "clipe oficial"
                | "video clipe"
                | "vídeo clipe"
                | "videoclipe"
                | "ao vivo"
                | "legenda"
                | "legendado"
                | "traducao"
                | "tradução"
                | "musicas"
                | "músicas"
                | "lancamento"
                | "lançamento"
                | "sucesso"
                | "sucessos"
                | "inscreva-se"
                | "ouvir"
                // French (FR)
                | "musique"
                | "chansons"
                | "officiel"
                | "officielle"
                | "clip"
                | "clip officiel"
                | "clip video"
                | "clip vidéo"
                | "vidéo"
                | "vidéo officielle"
                | "audio officiel"
                | "paroles"
                | "parole"
                | "nouveau"
                | "nouvelle"
                | "nouveauté"
                | "nouveaute"
                | "meilleur"
                | "meilleure"
                | "meilleures"
                | "album complet"
                | "en direct"
                | "reprise"
                | "sous-titres"
                | "abonnez-vous"
                | "ecouter"
                | "écouter"
                // German (DE)
                | "musik"
                | "lied"
                | "lieder"
                | "offiziell"
                | "offizielles"
                | "offizielles video"
                | "offizielles musikvideo"
                | "musikvideo"
                | "songtext"
                | "songtexte"
                | "text"
                | "neu"
                | "neue"
                | "neues"
                | "vollversion"
                | "komplett"
                | "auftritt"
                | "konzert"
                | "abonnieren"
                | "anhören"
                | "anhoren"
                | "beste"
                // Italian (IT)
                | "canzone"
                | "canzoni"
                | "ufficiale"
                | "video ufficiale"
                | "audio ufficiale"
                | "testo"
                | "testi"
                | "nuovo"
                | "nuova"
                | "nuove"
                | "dal vivo"
                | "concerto"
                | "migliore"
                | "migliori"
                | "raccolta"
                | "iscriviti"
                | "ascolta"
                | "brano"
                // Japanese (JA)
                | "音楽"
                | "楽曲"
                | "名曲"
                | "神曲"
                | "公式"
                | "歌詞"
                | "歌詞付き"
                | "高音質"
                | "高画質"
                | "フル"
                | "フルバージョン"
                | "作業用"
                | "作業用bgm"
                | "メドレー"
                | "プレイリスト"
                | "ライブ"
                | "コンサート"
                | "カバー"
                | "歌ってみた"
                | "弾いてみた"
                | "カラオケ"
                | "ミュージックビデオ"
                | "音楽動画"
                | "新曲"
                | "人気曲"
                | "おすすめ"
                | "チャンネル登録"
                // Korean (KO)
                | "음악"
                | "노래"
                | "가사"
                | "가사영상"
                | "공식"
                | "뮤직비디오"
                | "뮤비"
                | "라이브"
                | "콘서트"
                | "커버"
                | "노래방"
                | "플레이리스트"
                | "플리"
                | "모음"
                | "듣기"
                | "연속듣기"
                | "고음질"
                | "신곡"
                | "인기곡"
                | "명곡"
                | "추천곡"
                | "구독"
                // Chinese (ZH - Simplified & Traditional)
                | "音乐"
                | "音樂"
                | "歌曲"
                | "歌词"
                | "歌詞版"
                | "动态歌词"
                | "動態歌詞"
                | "官方"
                | "官方mv"
                | "完整版"
                | "纯享版"
                | "純享版"
                | "高清"
                | "无损"
                | "無損"
                | "高音质"
                | "翻唱"
                | "现场"
                | "現場"
                | "演唱会"
                | "演唱會"
                | "歌单"
                | "歌單"
                | "串烧"
                | "串燒"
                | "合集"
                | "新歌"
                | "热门"
                | "熱門"
                | "抖音"
                | "订阅"
                | "訂閱"
                // Hindi (HI - Devanagari & common Romanized SEO)
                | "संगीत"
                | "गाना"
                | "गाने"
                | "गीत"
                | "आधिकारिक"
                | "लिरिक्स"
                | "वीडियो"
                | "ऑडियो"
                | "नया"
                | "नया गाना"
                | "नए गाने"
                | "हिट"
                | "हिट गाने"
                | "सुपरहिट"
                | "एल्बम"
                | "प्लेलिस्ट"
                | "कवर"
                | "कराओके"
                | "gaana"
                | "gane"
                | "geet"
                // Arabic (AR - with and without hamza)
                | "موسيقى"
                | "أغنية"
                | "اغنية"
                | "أغاني"
                | "اغاني"
                | "كلمات"
                | "بالكلمات"
                | "رسمي"
                | "الرسمي"
                | "فيديو كليب"
                | "كليب"
                | "جديد"
                | "جديدة"
                | "حصري"
                | "حصريا"
                | "حصرياً"
                | "حفلة"
                | "مباشر"
                | "ألبوم"
                | "البوم"
                | "اشترك"
                | "اشتراك"
                | "استماع"
        )
    }

    /// Maps an arbitrary raw YouTube keyword/tag into a canonical musical genre, subgenre, era,
    /// or scene tag (strict closed taxonomy for noisy YouTube SEO keywords).
    pub fn canonicalize_musical_tag(raw: &str) -> Option<&'static str> {
        let norm = normalize_tag_text(raw);
        if norm.is_empty() || Self::is_seo_junk_tag(&norm) {
            return None;
        }
        let folded = fold_latin_str(&norm);
        let spaced_full = folded
            .chars()
            .map(|c| {
                if c.is_alphanumeric() || c == '&' {
                    c
                } else {
                    ' '
                }
            })
            .collect::<String>()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let compact_full: String = spaced_full.chars().filter(|c| !c.is_whitespace()).collect();
        if let Some(hit) = lookup_canonical_musical_tag(&spaced_full, &compact_full) {
            return Some(hit);
        }
        // Retry after stripping trailing " music" / " musica" (common in Wikidata & YouTube labels,
        // e.g. "pop music" -> "pop", "soul music" -> "soul", "heavy metal music" -> "heavy metal")
        let trimmed = strip_trailing_music_word(&spaced_full);
        if trimmed != spaced_full && trimmed.chars().count() >= 2 {
            let compact_trim: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
            return lookup_canonical_musical_tag(trimmed, &compact_trim);
        }
        None
    }

    /// Normalizes a genre label coming from a trusted structured source (Wikidata `P136`,
    /// MusicBrainz, iTunes): strips trailing `" music"` / `" música"`, maps known synonyms to
    /// canonical forms, AND accepts valid encyclopedia subgenres not listed in the closed YouTube
    /// whitelist (e.g. `latin ballad`, `pop rock`, `adult contemporary`, `andalusian rock`)
    /// while still rejecting URLs, HTML, corporate labels, and SEO spam.
    pub fn normalize_trusted_genre_tag(raw: &str) -> Option<String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.len() > 64 {
            return None;
        }
        if !trimmed.chars().all(|c| {
            !c.is_control()
                && (c.is_alphabetic()
                    || c.is_ascii_digit()
                    || matches!(c, ' ' | '-' | '\'' | '&' | '/'))
        }) {
            return None;
        }
        let norm = normalize_tag_text(trimmed);
        if norm.is_empty()
            || norm.contains("http")
            || norm.contains("www")
            || Self::is_seo_junk_tag(&norm)
        {
            return None;
        }
        if let Some(canon) = Self::canonicalize_musical_tag(&norm) {
            return Some(canon.to_string());
        }
        let stripped = strip_trailing_music_word(&norm).trim().to_string();
        if stripped.is_empty() || Self::is_seo_junk_tag(&stripped) {
            return None;
        }
        let char_len = stripped.chars().count();
        if !(2..=32).contains(&char_len) || stripped.split_whitespace().count() > 3 {
            return None;
        }
        let alnum_count = stripped.chars().filter(|c| c.is_alphanumeric()).count();
        if stripped.is_ascii() && alnum_count <= 2 && !stripped.contains('&') {
            return None;
        }
        Some(stripped)
    }

    /// Evaluates how well an artist's verified genres fit the station's active/manual tags
    /// (single source of truth shared between `DiscoverRanker::curate` and `artist_radio`).
    #[cfg(test)]
    pub fn evaluate_artist_style(
        artist_tags: &[String],
        active_tags: &[String],
        manual_tags: &[String],
    ) -> ArtistStyleFit {
        if active_tags.is_empty() && manual_tags.is_empty() {
            return ArtistStyleFit::Compatible;
        }
        let norm_active: Vec<String> = active_tags
            .iter()
            .map(|t| {
                Self::normalize_trusted_genre_tag(t)
                    .unwrap_or_else(|| normalize_tag_text(t))
            })
            .filter(|t| t.chars().count() >= 2 && decade_of(t).is_none())
            .collect();
        let norm_manual: Vec<String> = manual_tags
            .iter()
            .map(|t| {
                Self::normalize_trusted_genre_tag(t)
                    .unwrap_or_else(|| normalize_tag_text(t))
            })
            .filter(|t| t.chars().count() >= 2 && decade_of(t).is_none())
            .collect();
        if norm_active.is_empty() && norm_manual.is_empty() {
            return ArtistStyleFit::Compatible;
        }

        let norm_artist: Vec<String> = artist_tags
            .iter()
            .map(|t| {
                Self::normalize_trusted_genre_tag(t)
                    .unwrap_or_else(|| normalize_tag_text(t))
            })
            .filter(|t| t.chars().count() >= 2 && decade_of(t).is_none())
            .collect();
        if norm_artist.is_empty() {
            return ArtistStyleFit::Unknown;
        }

        if norm_manual
            .iter()
            .any(|m| norm_artist.iter().any(|a| a == m))
        {
            return ArtistStyleFit::Primary;
        }
        if let Some(primary) = norm_active.first() {
            if let Some(match_pos) = norm_artist.iter().position(|a| a == primary) {
                // Anti-dilution on sprawling Wikidata genre lists (5+ tags, e.g. RHCP listing
                // `heavy metal` at position #6 of 8): only a core top-3 match counts as Primary;
                // tail matches count as Secondary so crossover acts don't tie pure genre pillars.
                if norm_artist.len() < 5 || match_pos < 3 {
                    return ArtistStyleFit::Primary;
                } else {
                    return ArtistStyleFit::Secondary;
                }
            }
        }
        if norm_active
            .iter()
            .skip(1)
            .any(|sec| norm_artist.iter().any(|a| a == sec))
        {
            return ArtistStyleFit::Secondary;
        }

        let mut active_families: HashSet<GenreFamily> = HashSet::new();
        for tg in norm_active.iter().chain(norm_manual.iter()) {
            for &fam in genre_families(tg) {
                active_families.insert(fam);
            }
        }
        let mut artist_families: HashSet<GenreFamily> = HashSet::new();
        for tg in &norm_artist {
            for &fam in genre_families(tg) {
                artist_families.insert(fam);
            }
        }
        if active_families.is_empty() || artist_families.is_empty() {
            return ArtistStyleFit::Unknown;
        }
        if artist_families.iter().any(|f| active_families.contains(f)) {
            ArtistStyleFit::Compatible
        } else {
            ArtistStyleFit::Clash
        }
    }

    /// Returns true if a canonical tag is a broad umbrella genre (`pop`, `rock`, `latin`, etc.)
    /// that should be enriched with more specific subgenres when available.
    pub fn is_umbrella_genre(tag: &str) -> bool {
        is_umbrella_genre_tag(tag)
    }

    /// Returns true if two genre tags share at least one musical `GenreFamily`.
    pub fn tags_share_genre_family(a: &str, b: &str) -> bool {
        let na = Self::normalize_trusted_genre_tag(a).unwrap_or_else(|| normalize_tag_text(a));
        let nb = Self::normalize_trusted_genre_tag(b).unwrap_or_else(|| normalize_tag_text(b));
        let fa = genre_families(&na);
        let fb = genre_families(&nb);
        fa.iter().any(|f| fb.contains(f))
    }

    /// Builds a structured `StationTagProfile` that strictly separates:
    /// - `own_tags`: genres belonging directly to the seed artist (`P136` + manual tags), with
    ///   specific non-umbrella subgenres always placed ahead of umbrellas so tag #1 (`Primary`)
    ///   never drifts to a peer-voted umbrella.
    /// - `neighborhood_tags`: peer-consensus genres NOT present on the seed itself, each carrying
    ///   a smooth gradual weight `w = clamp((frac - 0.30) / 0.20, 0, 1)`.
    ///
    /// Exception for seeds with sparse Wikidata (`< 2` specific own tags, e.g. Laura Pausini):
    /// promotes **at most 1** neighborhood tag with `frac > 0.50` that shares a `GenreFamily` with
    /// an own tag (e.g. `balada`) into `own_tags`.
    pub fn build_station_tag_profile(
        seed_own_genres: &[String],
        peer_fractions: &[(String, f32)],
        fallback_active_tags: &[String],
        manual_tags: &[String],
    ) -> StationTagProfile {
        let is_specific_genre = |t: &str| -> bool {
            t.chars().count() >= 2
                && decade_of(t).is_none()
                && !is_umbrella_genre_tag(t)
                && !matches!(t, "alternative rock" | "indie rock")
        };

        let norm_list = |raw: &[String]| -> Vec<String> {
            let mut out = Vec::new();
            for t in raw {
                let n = Self::normalize_trusted_genre_tag(t)
                    .unwrap_or_else(|| normalize_tag_text(t));
                if n.chars().count() >= 2 && decade_of(&n).is_none() && !out.contains(&n) {
                    out.push(n);
                }
            }
            out
        };

        let norm_manual = norm_list(manual_tags);
        let seed_source = if !seed_own_genres.is_empty() {
            norm_list(seed_own_genres)
        } else {
            norm_list(fallback_active_tags)
        };

        // Order own_tags so manual tags and specific non-umbrella subgenres lead (immutable Primary #1)
        let mut own_tags: Vec<String> = Vec::new();
        for t in &norm_manual {
            if !own_tags.contains(t) {
                own_tags.push(t.clone());
            }
        }
        for t in &seed_source {
            if is_specific_genre(t) && !own_tags.contains(t) {
                own_tags.push(t.clone());
            }
        }
        for t in &seed_source {
            if !own_tags.contains(t) {
                own_tags.push(t.clone());
            }
        }

        let mut specific_own_count = own_tags.iter().filter(|t| is_specific_genre(t)).count();
        let mut promoted_one = false;

        // Sort peer fractions descending by fraction (then tag name) so promotion is deterministic
        let mut peers: Vec<(String, f32)> = peer_fractions
            .iter()
            .filter_map(|(raw, frac)| {
                let n = Self::normalize_trusted_genre_tag(raw)
                    .unwrap_or_else(|| normalize_tag_text(raw));
                if n.chars().count() < 2 || decade_of(&n).is_some() {
                    return None;
                }
                Some((n, *frac))
            })
            .collect();
        peers.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.cmp(&b.0))
        });

        let mut neighborhood_tags: Vec<(String, f32)> = Vec::new();
        let mut promoted_tag: Option<String> = None;

        for (tag, frac) in peers {
            if own_tags.contains(&tag) || neighborhood_tags.iter().any(|(t, _)| t == &tag) {
                continue;
            }
            let w = ((frac - 0.30) / 0.20).clamp(0.0, 1.0);
            if w <= 0.0 {
                continue;
            }
            if specific_own_count < 2
                && !promoted_one
                && frac > 0.50
                && is_specific_genre(&tag)
                && own_tags.iter().any(|ot| Self::tags_share_genre_family(ot, &tag))
            {
                // Insert promoted specific tag ahead of umbrella own tags, keeping primary #1 intact
                let insert_pos = own_tags
                    .iter()
                    .position(|ot| !is_specific_genre(ot))
                    .unwrap_or(own_tags.len());
                own_tags.insert(insert_pos, tag.clone());
                promoted_tag = Some(tag);
                promoted_one = true;
                specific_own_count += 1;
            } else {
                neighborhood_tags.push((tag, w));
            }
        }

        // Filter foreign umbrella own_tags once we have >= 1 specific tag (own or promoted):
        // - Umbrellas sharing a GenreFamily with tag #1 (e.g. `pop` with `pop latino`) stay (72g).
        // - Foreign umbrellas (e.g. `rock` on Laura Pausini) are removed from `own_tags` and seed families!
        if specific_own_count >= 1 {
            if let Some(primary_tag) = own_tags.first().cloned() {
                own_tags.retain(|t| {
                    if is_specific_genre(t) || norm_manual.contains(t) {
                        true
                    } else {
                        Self::tags_share_genre_family(&primary_tag, t)
                    }
                });
            }
        }

        // Direct same-family implicit umbrella for tag #1 (never crossing families: e.g.
        // `pop latino` -> `pop`, `thrash metal` -> `metal` [NEVER `rock`!], `rock en español` -> `rock`).
        let implicit_umbrella = own_tags
            .first()
            .and_then(|primary| direct_same_family_umbrella(primary))
            .filter(|u| !own_tags.iter().any(|ot| ot == u))
            .map(str::to_string);

        StationTagProfile {
            own_tags,
            manual_tags: norm_manual,
            neighborhood_tags,
            promoted_tag,
            implicit_umbrella,
        }
    }

    /// Evaluates an artist's Wikidata genres against a `StationTagProfile`, enforcing:
    /// - Only `own_tags` (seed P136 + manual + at most 1 promoted tag) can award `Primary (100)`,
    ///   `Secondary specific (96)`, or double-subgenre (`+10`).
    /// - Sprawling Wikidata lists (`>= 5` genres, all `normal` rank): matches at index `>= 3` are
    ///   **tail matches** (`Secondary`, `specific_own_count = 0`, capped at `72`, never `Primary`).
    /// - `neighborhood_tags` (peer-only consensus like `hard rock` on Metallica) can NEVER award
    ///   `Secondary` or double-subgenre; they yield at most `Compatible` (`max(family, 42 * w)`).
    /// - Computes `foreign_specific_ratio` (independent of `P136` order; `0.0` when 0 specific tags).
    pub fn evaluate_artist_style_with_profile(
        artist_tags: &[String],
        profile: &StationTagProfile,
    ) -> ArtistGenreEval {
        if profile.own_tags.is_empty() && profile.neighborhood_tags.is_empty() {
            return ArtistGenreEval {
                style_fit: ArtistStyleFit::Compatible,
                specific_own_count: 0,
                matched_real_own_specific: false,
                is_tail_match: false,
                foreign_specific_ratio: 0.0,
                via_bridge_only: false,
                base_genre_pts: 42,
            };
        }

        let norm_artist: Vec<String> = artist_tags
            .iter()
            .map(|t| {
                Self::normalize_trusted_genre_tag(t)
                    .unwrap_or_else(|| normalize_tag_text(t))
            })
            .filter(|t| t.chars().count() >= 2 && decade_of(t).is_none())
            .collect();
        if norm_artist.is_empty() {
            return ArtistGenreEval {
                style_fit: ArtistStyleFit::Unknown,
                specific_own_count: 0,
                matched_real_own_specific: false,
                is_tail_match: false,
                foreign_specific_ratio: 0.0,
                via_bridge_only: false,
                base_genre_pts: 16,
            };
        }

        let is_specific = |t: &str| -> bool {
            t.chars().count() >= 2
                && decade_of(t).is_none()
                && !is_umbrella_genre_tag(t)
                && !matches!(t, "alternative rock" | "indie rock")
        };

        let mut own_families: HashSet<GenreFamily> = HashSet::new();
        for tg in &profile.own_tags {
            for &fam in genre_families(tg) {
                own_families.insert(fam);
            }
        }

        // Order-independent foreign specific genre ratio (0/0 -> 0.0, never NaN)
        let specific_artist_genres: Vec<&String> =
            norm_artist.iter().filter(|t| is_specific(t)).collect();
        let foreign_specific_ratio = if specific_artist_genres.is_empty() || own_families.is_empty()
        {
            0.0
        } else {
            let foreign_cnt = specific_artist_genres
                .iter()
                .filter(|tg| !genre_families(tg).iter().any(|f| own_families.contains(f)))
                .count();
            foreign_cnt as f32 / specific_artist_genres.len() as f32
        };

        let is_sprawling = norm_artist.len() >= 5;
        let core_tags: &[String] = if is_sprawling {
            &norm_artist[..3]
        } else {
            &norm_artist[..]
        };
        let tail_tags: &[String] = if is_sprawling {
            &norm_artist[3..]
        } else {
            &[]
        };

        // Count distinct specific OWN tags matched inside the artist's core genres
        let specific_own_count = profile
            .own_tags
            .iter()
            .filter(|ot| is_specific(ot) && core_tags.iter().any(|a| a == *ot))
            .count()
            .min(u8::MAX as usize) as u8;
        let matched_real_own_specific = profile.own_tags.iter().any(|ot| {
            let is_promo = profile.promoted_tag.as_deref() == Some(ot.as_str());
            !is_promo && is_specific(ot) && core_tags.iter().any(|a| a == ot)
        }) || profile
            .manual_tags
            .iter()
            .any(|m| core_tags.iter().any(|a| a == m));
        let multi_bonus = if specific_own_count >= 2 { 10 } else { 0 };

        // 1. Manual tags in core -> Primary
        if profile
            .manual_tags
            .iter()
            .any(|m| core_tags.iter().any(|a| a == m))
        {
            return ArtistGenreEval {
                style_fit: ArtistStyleFit::Primary,
                specific_own_count,
                matched_real_own_specific,
                is_tail_match: false,
                foreign_specific_ratio,
                via_bridge_only: false,
                base_genre_pts: 100 + multi_bonus,
            };
        }

        // 2. Primary own tag (#1) in core -> Primary (100 + multi_bonus)
        if let Some(primary) = profile.own_tags.first() {
            if core_tags.iter().any(|a| a == primary) {
                return ArtistGenreEval {
                    style_fit: ArtistStyleFit::Primary,
                    specific_own_count,
                    matched_real_own_specific,
                    is_tail_match: false,
                    foreign_specific_ratio,
                    via_bridge_only: false,
                    base_genre_pts: 100 + multi_bonus,
                };
            }
        }

        // 3. Any other own tag in core -> Secondary (96 if specific, 72 if generic same-family umbrella)
        if profile
            .own_tags
            .iter()
            .skip(1)
            .any(|ot| core_tags.iter().any(|a| a == ot))
        {
            let base = if specific_own_count >= 1 { 96 } else { 72 };
            return ArtistGenreEval {
                style_fit: ArtistStyleFit::Secondary,
                specific_own_count,
                matched_real_own_specific,
                is_tail_match: false,
                foreign_specific_ratio,
                via_bridge_only: false,
                base_genre_pts: base + multi_bonus,
            };
        }

        // 3b. Direct same-family implicit umbrella of tag #1 (e.g. `pop` on Juanes whose P136 has
        //     only `pop latino`) -> generic Secondary (72g, never strong own, never crosses families).
        if let Some(ref imp) = profile.implicit_umbrella {
            if norm_artist.iter().any(|a| a == imp) {
                return ArtistGenreEval {
                    style_fit: ArtistStyleFit::Secondary,
                    specific_own_count: 0,
                    matched_real_own_specific: false,
                    is_tail_match: !core_tags.iter().any(|a| a == imp),
                    foreign_specific_ratio,
                    via_bridge_only: false,
                    base_genre_pts: 72,
                };
            }
        }

        // 4. Tail match on an own tag (index >= 3 on a >=5-genre sprawling Wikidata list, e.g. RHCP / Queen):
        //    capped at 72 (generic Secondary), NEVER Primary, NEVER double-subgenre!
        if profile
            .own_tags
            .iter()
            .any(|ot| tail_tags.iter().any(|a| a == ot))
        {
            return ArtistGenreEval {
                style_fit: ArtistStyleFit::Secondary,
                specific_own_count: 0,
                matched_real_own_specific: false,
                is_tail_match: true,
                foreign_specific_ratio,
                via_bridge_only: false,
                base_genre_pts: 72,
            };
        }

        // 5. Family compatibility vs neighborhood tag match vs explicit cross-family bridge:
        //    - Always take `max(family_pts, 42 * w_nbr)` so a partial-weight neighborhood match
        //      NEVER downgrades an artist below its natural `Compatible` family level (`42g`).
        //    - Explicit Latin pop <-> Latin rock bridge sits OUTSIDE `own_families` (keeps
        //      `foreign_specific_ratio` honest and marks `via_bridge_only = true` so bridged nodes
        //      cannot expand without a direct YTM edge to the seed).
        let best_nbr_w = profile
            .neighborhood_tags
            .iter()
            .filter(|(nt, _)| norm_artist.iter().any(|a| a == nt))
            .map(|(_, w)| *w)
            .fold(0.0_f32, f32::max);
        let nbr_pts = if best_nbr_w > 0.0 {
            (42.0 * best_nbr_w).round().clamp(1.0, 42.0) as i32
        } else {
            0
        };

        let mut all_artist_families: HashSet<GenreFamily> = HashSet::new();
        for tg in &norm_artist {
            for &fam in genre_families(tg) {
                all_artist_families.insert(fam);
            }
        }

        let family_pts = if all_artist_families.iter().any(|f| own_families.contains(f)) {
            42
        } else {
            0
        };
        let best_compat_pts = family_pts.max(nbr_pts);
        if best_compat_pts > 0 {
            return ArtistGenreEval {
                style_fit: ArtistStyleFit::Compatible,
                specific_own_count: 0,
                matched_real_own_specific: false,
                is_tail_match: false,
                foreign_specific_ratio,
                via_bridge_only: false,
                base_genre_pts: best_compat_pts,
            };
        }

        if matches_latin_pop_rock_bridge(&profile.own_tags, &norm_artist) {
            return ArtistGenreEval {
                style_fit: ArtistStyleFit::Compatible,
                specific_own_count: 0,
                matched_real_own_specific: false,
                is_tail_match: false,
                foreign_specific_ratio,
                via_bridge_only: true,
                base_genre_pts: 42,
            };
        }

        if own_families.is_empty() || all_artist_families.is_empty() {
            ArtistGenreEval {
                style_fit: ArtistStyleFit::Unknown,
                specific_own_count: 0,
                matched_real_own_specific: false,
                is_tail_match: false,
                foreign_specific_ratio,
                via_bridge_only: false,
                base_genre_pts: 16,
            }
        } else {
            ArtistGenreEval {
                style_fit: ArtistStyleFit::Clash,
                specific_own_count: 0,
                matched_real_own_specific: false,
                is_tail_match: false,
                foreign_specific_ratio,
                via_bridge_only: false,
                base_genre_pts: -999,
            }
        }
    }

    /// Multi-source & multi-track consensus tag composer ("smart mode" across Wikidata, iTunes,
    /// MusicBrainz, and YouTube canonical keywords over tracks #1, #2, and #3).
    /// - Rewards tags agreed upon by multiple independent sources and/or multiple tracks.
    /// - Requires YouTube-only tags to appear in >= 2 distinct tracks (blocks 1-video noise).
    /// - Suppresses broad umbrella genres (`pop`, `rock`, `latin`, etc.) when specific subgenres exist.
    /// - Gives the winning decade its own dedicated slot (when present) without polluting genres.
    pub fn compose_consensus_station_tags(votes: &[TagVote], max_tags: usize) -> Vec<String> {
        if votes.is_empty() || max_tags == 0 {
            return Vec::new();
        }

        // Deduplicate by (canonical_tag, source, track_idx), keeping max base_weight per triple
        let mut dedup: HashMap<(String, TagSource, u8), u32> = HashMap::new();
        for v in votes {
            if v.base_weight == 0 {
                continue;
            }
            let normalized = match v.source {
                TagSource::Youtube => Self::canonicalize_musical_tag(&v.tag).map(str::to_string),
                TagSource::Wikidata
                | TagSource::Itunes
                | TagSource::MusicBrainz
                | TagSource::YtmPeers
                | TagSource::YtmTrack => Self::normalize_trusted_genre_tag(&v.tag),
            };
            let Some(canon) = normalized else {
                continue;
            };
            dedup
                .entry((canon, v.source, v.track_idx))
                .and_modify(|w| *w = (*w).max(v.base_weight))
                .or_insert(v.base_weight);
        }

        #[derive(Default)]
        struct TagAgg {
            weight_sum: u32,
            sources: HashSet<TagSource>,
            tracks: HashSet<u8>,
            has_seed: bool,
        }

        let mut genre_aggs: HashMap<String, TagAgg> = HashMap::new();
        let mut decade_aggs: HashMap<String, TagAgg> = HashMap::new();

        for ((canon, src, tidx), w) in dedup {
            let map = if decade_of(&canon).is_some() {
                &mut decade_aggs
            } else {
                &mut genre_aggs
            };
            let entry = map.entry(canon).or_default();
            entry.weight_sum = entry.weight_sum.saturating_add(w);
            entry.sources.insert(src);
            entry.tracks.insert(tidx);
            if tidx == 0 {
                entry.has_seed = true;
            }
        }

        // 1. Resolve winning decade by mode across sources & tracks
        let chosen_decade = decade_aggs
            .into_iter()
            .filter(|(_, agg)| {
                let yt_only = agg.sources.len() == 1 && agg.sources.contains(&TagSource::Youtube);
                !yt_only || agg.tracks.len() >= 2
            })
            .map(|(dec, agg)| {
                let src_bonus = (agg.sources.len().saturating_sub(1) as u32) * 2;
                let trk_bonus = (agg.tracks.len().saturating_sub(1) as u32) * 2;
                let score = agg.weight_sum + src_bonus + trk_bonus;
                (dec, score, agg.has_seed, agg.tracks.len())
            })
            .max_by(|a, b| {
                a.1.cmp(&b.1)
                    .then_with(|| a.2.cmp(&b.2))
                    .then_with(|| a.3.cmp(&b.3))
                    .then_with(|| b.0.cmp(&a.0))
            })
            .map(|(dec, _, _, _)| dec);

        // 2. Score genres by multi-source + multi-track consensus + specificity.
        let seed_has_any_genre = genre_aggs.values().any(|agg| {
            let yt_only = agg.sources.len() == 1 && agg.sources.contains(&TagSource::Youtube);
            agg.has_seed && (!yt_only || agg.tracks.len() >= 2)
        });

        let mut scored_genres: Vec<(String, u32, bool, usize, usize)> = genre_aggs
            .into_iter()
            .filter(|(_, agg)| {
                let yt_only = agg.sources.len() == 1 && agg.sources.contains(&TagSource::Youtube);
                if yt_only && agg.tracks.len() < 2 {
                    return false;
                }
                if seed_has_any_genre && !agg.has_seed && agg.tracks.len() < 2 {
                    return false;
                }
                true
            })
            .map(|(tag, agg)| {
                let source_bonus = match agg.sources.len() {
                    0 | 1 => 0,
                    2 => 4,
                    _ => 7,
                };
                let track_bonus = (agg.tracks.len().saturating_sub(1) as u32) * 3;
                let seed_bonus = if agg.has_seed { 2 } else { 0 };
                let specificity_bonus =
                    if !is_umbrella_genre_tag(&tag) && !is_region_only_tag(&tag) {
                        3
                    } else {
                        0
                    };
                let score =
                    agg.weight_sum + source_bonus + track_bonus + seed_bonus + specificity_bonus;
                (tag, score, agg.has_seed, agg.sources.len(), agg.tracks.len())
            })
            .collect();

        // Anti-dilution: suppress mega-umbrellas if any specific subgenre exists
        let has_specific = scored_genres
            .iter()
            .any(|(t, _, _, _, _)| !is_umbrella_genre_tag(t) && !is_region_only_tag(t));
        if has_specific {
            scored_genres.retain(|(t, _, _, _, _)| !is_umbrella_genre_tag(t));
        }

        scored_genres.sort_by(|a, b| {
            b.1.cmp(&a.1)
                .then_with(|| b.2.cmp(&a.2)) // Seed tags always win ties over neighbor-only tags
                .then_with(|| b.3.cmp(&a.3))
                .then_with(|| b.4.cmp(&a.4))
                .then_with(|| is_region_only_tag(&a.0).cmp(&is_region_only_tag(&b.0)))
                .then_with(|| a.0.len().cmp(&b.0.len()))
                .then_with(|| a.0.cmp(&b.0))
        });

        // Reserve a dedicated slot for decade when `max_tags >= 4` (up to 3 genres + 1 decade)
        // without ever padding a 4th weak genre if no decade is known.
        let genre_slots = if chosen_decade.is_some() && max_tags >= 2 {
            (max_tags - 1).min(3)
        } else {
            max_tags.min(3)
        };

        let mut out: Vec<String> = scored_genres
            .into_iter()
            .take(genre_slots)
            .map(|(t, _, _, _, _)| t)
            .collect();

        if let Some(dec) = chosen_decade {
            if out.len() < max_tags && !out.contains(&dec) {
                out.push(dec);
            }
        }

        out
    }

    /// Composes a crisp, focused radio tag profile (typically 3 tags: up to 2 specific genres +
    /// 1 decade, or up to 3 specific genres if no decade is known) from weighted genre votes,
    /// applying an anti-dilution rule so overly broad umbrella tags (`pop`, `rock`, `latin`,
    /// `electronic`, `dance`, `world`) never open a backdoor to genre drift when more specific
    /// subgenres (`flamenco`, `britpop`, `city pop`, `nu metal`, etc.) are already present.
    #[cfg(test)]
    pub fn compose_station_tags(
        weighted_genres: &[(String, u32)],
        decade: Option<&str>,
        max_tags: usize,
    ) -> Vec<String> {
        if max_tags == 0 {
            return Vec::new();
        }
        let clean_decade = decade.and_then(|d| {
            let c = Self::canonicalize_musical_tag(d)?;
            decade_of(c).map(|_| c.to_string())
        });

        let mut votes: HashMap<String, u32> = HashMap::new();
        let mut best_decade_vote: Option<(u32, String)> = None;

        for (raw, weight) in weighted_genres {
            if *weight == 0 {
                continue;
            }
            let Some(canon) = Self::normalize_trusted_genre_tag(raw) else {
                continue;
            };
            if decade_of(&canon).is_some() {
                let entry = votes.entry(canon.clone()).or_insert(0);
                *entry = entry.saturating_add(*weight);
                let total = *entry;
                if best_decade_vote
                    .as_ref()
                    .map(|(bw, _)| total > *bw)
                    .unwrap_or(true)
                {
                    best_decade_vote = Some((total, canon));
                }
                continue;
            }
            let entry = votes.entry(canon).or_insert(0);
            *entry = entry.saturating_add(*weight);
        }

        let chosen_decade = clean_decade.or_else(|| best_decade_vote.map(|(_, d)| d));

        let mut genre_entries: Vec<(String, u32)> = votes
            .into_iter()
            .filter(|(t, _)| decade_of(t).is_none())
            .collect();

        // Anti-dilution: if at least 1 specific genre/subgenre exists, suppress mega-broad
        // umbrella genres so they don't widen the strict radio filter unnecessarily.
        let has_specific_genre = genre_entries
            .iter()
            .any(|(t, _)| !is_umbrella_genre_tag(t) && !is_region_only_tag(t));
        if has_specific_genre {
            genre_entries.retain(|(t, _)| !is_umbrella_genre_tag(t));
        }
        // Prefer actual musical genres over pure region/nationality adjectives when sorting ties
        genre_entries.sort_by(|a, b| {
            b.1.cmp(&a.1)
                .then_with(|| is_region_only_tag(&a.0).cmp(&is_region_only_tag(&b.0)))
                .then_with(|| a.0.len().cmp(&b.0.len()))
                .then_with(|| a.0.cmp(&b.0))
        });

        // Reserve a dedicated slot for decade when `max_tags >= 4` (up to 3 genres + 1 decade)
        // without ever padding a 4th weak genre if no decade is known.
        let genre_slots = if chosen_decade.is_some() && max_tags >= 2 {
            (max_tags - 1).min(3)
        } else {
            max_tags.min(3)
        };

        let mut out: Vec<String> = genre_entries
            .into_iter()
            .take(genre_slots)
            .map(|(t, _)| t)
            .collect();

        if let Some(dec) = chosen_decade {
            if out.len() < max_tags && !out.contains(&dec) {
                out.push(dec);
            }
        }

        out
    }
    /// Extracts deduplicated canonical musical tags from a candidate video's keywords & hashtags.
    pub fn extract_canonical_tags_from_keywords(keywords: &[String]) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for kw in keywords {
            if let Some(canon) = Self::canonicalize_musical_tag(kw) {
                if !out.iter().any(|t| t == canon) {
                    out.push(canon.to_string());
                    if out.len() >= 10 {
                        break;
                    }
                }
            }
        }
        out
    }

    /// Computes statistical consensus ("mode") musical genre/era/scene tags across sibling videos
    /// of the chosen seed track, strictly filtering through the canonical musical taxonomy so
    /// record labels ("sony music europe"), random acronyms ("id", "fnp"), and artist/song names
    /// never leak into the Discover tag bar.
    pub fn extract_consensus_tags(
        seed_title: &str,
        seed_artist: &str,
        samples: &[TagSample],
        max_tags: usize,
    ) -> Vec<String> {
        if samples.is_empty() || max_tags == 0 {
            return Vec::new();
        }

        let seed_artist_clean = normalize_tag_text(strip_topic_suffix(seed_artist));
        let seed_title_clean = normalize_tag_text(&clean_music_title(seed_title));
        let seed_core_clean = normalize_tag_text(&core_title_part(seed_title));
        let seed_artist_keys = extract_artist_keys(seed_artist, seed_title);

        let mut distinct_channels: HashMap<String, HashSet<String>> = HashMap::new();
        let mut total_counts: HashMap<String, usize> = HashMap::new();
        let mut display_form: HashMap<String, String> = HashMap::new();

        for (idx, sample) in samples.iter().enumerate() {
            let ch_key = {
                let c = normalize_tag_text(strip_topic_suffix(&sample.channel));
                if c.is_empty() {
                    format!("__sample_{}", idx)
                } else {
                    c
                }
            };
            let mut seen_in_sample: HashSet<String> = HashSet::new();

            for raw_kw in &sample.keywords {
                let Some(canon) = Self::canonicalize_musical_tag(raw_kw) else {
                    continue;
                };
                // Skip tags that are just repeating the seed's own title or artist
                if is_seed_self_tag(
                    canon,
                    &seed_artist_clean,
                    &seed_title_clean,
                    &seed_core_clean,
                    &seed_artist_keys,
                ) {
                    continue;
                }

                let compact_key = compact_alnum(canon);
                if compact_key.chars().count() < 2 {
                    continue;
                }
                if !seen_in_sample.insert(compact_key.clone()) {
                    continue;
                }

                distinct_channels
                    .entry(compact_key.clone())
                    .or_default()
                    .insert(ch_key.clone());
                *total_counts.entry(compact_key.clone()).or_insert(0) += 1;
                display_form
                    .entry(compact_key)
                    .or_insert_with(|| canon.to_string());
            }
        }

        if total_counts.is_empty() {
            return Vec::new();
        }

        let channels_with_tags = samples
            .iter()
            .filter(|s| !s.keywords.is_empty())
            .count();

        let mut ranked: Vec<(String, usize, usize)> = total_counts
            .into_iter()
            .map(|(k, tot)| {
                let ch_cnt = distinct_channels.get(&k).map(|s| s.len()).unwrap_or(0);
                (k, ch_cnt, tot)
            })
            .collect();

        ranked.sort_by(|a, b| {
            b.1.cmp(&a.1)
                .then_with(|| b.2.cmp(&a.2))
                .then_with(|| a.0.len().cmp(&b.0.len()))
                .then_with(|| a.0.cmp(&b.0))
        });

        let min_channels = if channels_with_tags >= 2 { 2 } else { 1 };
        let mut chosen: Vec<String> = Vec::with_capacity(max_tags);

        for (k, ch_cnt, _) in &ranked {
            if *ch_cnt < min_channels {
                continue;
            }
            if let Some(label) = display_form.get(k) {
                if !chosen.iter().any(|c| c == label) {
                    chosen.push(label.clone());
                    if chosen.len() >= max_tags {
                        break;
                    }
                }
            }
        }

        // Only fall back to 1-channel canonical tags when consensus >= 2 yielded NOTHING at all,
        // so a clean consensus tag like ["flamenco"] is NEVER polluted by random 1-video noise
        // like "r&b" or "folk" from an unrelated sibling upload!
        if chosen.is_empty() {
            for (k, _, _) in &ranked {
                if let Some(label) = display_form.get(k) {
                    if !chosen.iter().any(|c| c == label) {
                        chosen.push(label.clone());
                        if chosen.len() >= 2.min(max_tags) {
                            break;
                        }
                    }
                }
            }
        }

        chosen
    }

    /// Merges Mix + Sidebar hits, filters non-music junk, scores studio quality, popularity,
    /// strict-mode anchor/tag affinity & fast-skip avoidance, deduplicates alternate versions,
    /// and schedules tracks with a 2-song artist cooldown.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub fn curate(
        seed_id: &str,
        seed_duration: Option<f64>,
        recent_artists: &[String],
        exclude_ids: &HashSet<String>,
        exclude_titles: &[String],
        mix_hits: Vec<RelatedRawHit>,
        sidebar_hits: Vec<RelatedRawHit>,
        limit: usize,
        options: &DiscoverOptions<'_>,
    ) -> Vec<SearchResultItem> {
        Self::curate_with_trace(
            seed_id,
            seed_duration,
            recent_artists,
            exclude_ids,
            exclude_titles,
            mix_hits,
            sidebar_hits,
            limit,
            options,
        )
        .0
    }

    /// Same as `curate`, also returning a compact `CurateTrace` for transparent `perf.log` auditing.
    #[allow(clippy::too_many_arguments)]
    pub fn curate_with_trace(
        seed_id: &str,
        seed_duration: Option<f64>,
        recent_artists: &[String],
        exclude_ids: &HashSet<String>,
        exclude_titles: &[String],
        mix_hits: Vec<RelatedRawHit>,
        sidebar_hits: Vec<RelatedRawHit>,
        limit: usize,
        options: &DiscoverOptions<'_>,
    ) -> (Vec<SearchResultItem>, CurateTrace) {
        let mut trace = CurateTrace::default();
        let allow_long_form = seed_duration.map(|d| d > 600.0).unwrap_or(false);
        let min_dur = 90.0_f64;
        let max_dur = if allow_long_form {
            (seed_duration.unwrap_or(900.0) * 2.5).max(3600.0)
        } else {
            600.0_f64
        };

        let has_mix_or_tag_candidates = !mix_hits.is_empty();
        // Merge mix + sidebar hits by videoId (keeping Mix affinity + Anchor + Peer + Sidebar metadata)
        let mut merged: HashMap<String, RelatedRawHit> = HashMap::new();
        for hit in mix_hits {
            if let Some(existing) = merged.get_mut(&hit.id) {
                existing.from_mix |= hit.from_mix;
                existing.from_anchor_mix |= hit.from_anchor_mix;
                existing.from_peer_mix |= hit.from_peer_mix;
                if hit.from_mix {
                    existing.mix_source_count = existing
                        .mix_source_count
                        .saturating_add(hit.mix_source_count.max(1));
                }
                existing.from_tag_search |= hit.from_tag_search;
                if hit.mix_rank < existing.mix_rank {
                    existing.mix_rank = hit.mix_rank;
                }
                if existing.view_count.is_none() {
                    existing.view_count = hit.view_count;
                }
                if hit.is_verified_artist {
                    existing.is_verified_artist = true;
                }
                if existing.duration.is_none() {
                    existing.duration = hit.duration;
                }
                if existing.category.is_none() {
                    existing.category = hit.category;
                }
                for tg in hit.detected_tags {
                    if !existing.detected_tags.contains(&tg) {
                        existing.detected_tags.push(tg);
                    }
                }
            } else {
                let mut h = hit;
                if h.from_mix && h.mix_source_count == 0 {
                    h.mix_source_count = 1;
                }
                merged.insert(h.id.clone(), h);
            }
        }
        for hit in sidebar_hits {
            if let Some(existing) = merged.get_mut(&hit.id) {
                existing.from_sidebar = true;
                existing.from_anchor_mix |= hit.from_anchor_mix;
                existing.from_peer_mix |= hit.from_peer_mix;
                existing.from_tag_search |= hit.from_tag_search;
                if existing.view_count.is_none() {
                    existing.view_count = hit.view_count;
                }
                if hit.is_verified_artist {
                    existing.is_verified_artist = true;
                }
                if existing.duration.is_none() {
                    existing.duration = hit.duration;
                }
                if existing.category.is_none() {
                    existing.category = hit.category;
                }
                for tg in hit.detected_tags {
                    if !existing.detected_tags.contains(&tg) {
                        existing.detected_tags.push(tg);
                    }
                }
            } else if !options.strict_mode || !has_mix_or_tag_candidates {
                // In Strict mode, anonymous watch-page sidebar (`compactVideoRenderer`) often injects
                // unrelated country-trending viral videos (e.g. regional pop/urban hits). Only enrich
                // existing Mix/Tag candidates unless Mix returned nothing at all.
                merged.insert(hit.id.clone(), hit);
            }
        }

        let active_tags: Vec<String> = options
            .tags
            .iter()
            .map(|t| {
                Self::normalize_trusted_genre_tag(t)
                    .unwrap_or_else(|| normalize_tag_text(t))
            })
            .filter(|t| t.chars().count() >= 2)
            .collect();

        let manual_tags: Vec<String> = options
            .manual_tags
            .iter()
            .map(|t| {
                Self::normalize_trusted_genre_tag(t)
                    .unwrap_or_else(|| normalize_tag_text(t))
            })
            .filter(|t| t.chars().count() >= 2)
            .collect();

        let mut active_families: HashSet<GenreFamily> = HashSet::new();
        let mut active_decades: Vec<u16> = Vec::new();
        for tg in active_tags.iter().chain(manual_tags.iter()) {
            for &fam in genre_families(tg) {
                active_families.insert(fam);
            }
            if let Some(dec) = decade_of(tg) {
                if !active_decades.contains(&dec) {
                    active_decades.push(dec);
                }
            }
        }
        let has_manual_tags = !manual_tags.is_empty();

        let avoid_artist_windows: Vec<Vec<String>> = options
            .avoid_artists
            .iter()
            .map(|entry| {
                let (ch, ti) = entry.split_once("||").unwrap_or((entry.as_str(), ""));
                extract_artist_keys(ch, ti)
            })
            .filter(|keys| !keys.is_empty())
            .collect();

        let seed_script = detect_non_latin_script(
            options.seed_title.unwrap_or(""),
            options.seed_artist.unwrap_or(""),
        );

        let seed_title_low = fold_latin_str(&options.seed_title.unwrap_or("").to_lowercase());
        let seed_wants_live_or_acoustic =
            Self::has_alt_version_marker(options.seed_title.unwrap_or(""))
                || seed_title_low.contains("live")
                || seed_title_low.contains("en vivo")
                || seed_title_low.contains("en directo")
                || seed_title_low.contains("directo")
                || seed_title_low.contains("acoustic")
                || seed_title_low.contains("acustico")
                || seed_title_low.contains("unplugged");

        let mut scored: Vec<(i32, bool, RelatedRawHit)> = Vec::new();
        for hit in merged.into_values() {
            if hit.id == seed_id || exclude_ids.contains(&hit.id) {
                continue;
            }
            if hit.is_live {
                continue;
            }
            if !allow_long_form {
                if let Some(ref cat) = hit.category {
                    if !cat.is_empty() && !cat.eq_ignore_ascii_case("music") {
                        trace.category_dropped += 1;
                        continue;
                    }
                }
            }
            if Self::is_non_music_junk_title(&hit.title, allow_long_form)
                || Self::is_non_music_junk_channel(&hit.channel)
            {
                continue;
            }
            if let Some(dur) = hit.duration {
                if dur < min_dur || dur > max_dur {
                    continue;
                }
            }
            let hit_dedup_label = compose_dedup_label(&hit.title, &hit.channel);
            if exclude_titles
                .iter()
                .any(|ex| Self::are_duplicate_titles(&hit_dedup_label, ex))
            {
                continue;
            }

            let mut score: i32 = 0;
            if hit.from_mix {
                let mix_base = if options.strict_mode { 96 } else { 90 };
                score += mix_base - (hit.mix_rank.min(20) as i32);
            } else if hit.from_tag_search {
                // Tag-guided discovery candidates sit just under direct anchor Mix hits;
                // auto-tag candidates additionally require verified tag confirmation below.
                let tag_base = if options.strict_mode {
                    if has_manual_tags {
                        86
                    } else {
                        82
                    }
                } else {
                    42
                };
                score += tag_base;
            } else {
                score += if options.strict_mode { 22 } else { 40 };
            }
            if hit.from_anchor_mix && options.strict_mode {
                // Keep anchor priority gentle enough that direct genre tag matches still win
                // over off-tag mainstream tracks placed high in YouTube's ordering.
                let anchor_bonus = if hit.mix_rank < 8 {
                    16
                } else if hit.mix_rank < 15 {
                    12
                } else {
                    6
                };
                score += anchor_bonus;
            }
            // Strong collaborative-filtering consensus bonus when a candidate appears in 2+
            // independent Mixes (e.g. Anchor + Peer A, or Peer A + Peer B)!
            if hit.mix_source_count >= 3 {
                score += 44;
            } else if hit.mix_source_count >= 2 || (hit.from_anchor_mix && hit.from_peer_mix) {
                score += 28;
            }
            if hit.from_mix && hit.from_sidebar {
                score += 18;
            }
            if hit.is_topic_channel {
                score += 34;
            }
            if hit.is_verified_artist {
                // Mix renderers (`playlistPanelVideoRenderer`) omit `ownerBadges`, so cap this bonus
                // on search-only hits to prevent verified pop stars from overriding Mix neighbors.
                score += if hit.from_mix { 22 } else { 6 };
            }
            let lower_t = hit.title.to_lowercase();
            let folded_t = fold_latin_str(&lower_t);
            let lower_ch = hit.channel.to_lowercase();
            let folded_ch = fold_latin_str(&lower_ch);

            // Reject electronic/club/urban remixes & genre mashups (e.g. "FLAMENCO TECH HOUSE",
            // "DJ Remix", "Trap Remix") when the seed radio itself isn't electronic/urban/remix!
            if options.strict_mode {
                let seed_wants_electronic_or_remix = active_families.contains(&GenreFamily::Electronic)
                    || active_families.contains(&GenreFamily::LatinUrban)
                    || active_families.contains(&GenreFamily::HipHopRap)
                    || seed_title_low.contains("remix")
                    || seed_title_low.contains("house")
                    || seed_title_low.contains("techno")
                    || seed_title_low.contains("dj ");
                if !seed_wants_electronic_or_remix {
                    const CLUB_REMIX_MARKERS: &[&str] = &[
                        "tech house",
                        "deep house",
                        "afro house",
                        "electro house",
                        "house remix",
                        "house mix",
                        "techno remix",
                        "edm remix",
                        "trap remix",
                        "reggaeton remix",
                        "club mix",
                        "club remix",
                        "dj remix",
                        "dj mix",
                        "bootleg",
                        "hardstyle",
                        "phonk",
                        "dubstep",
                        "drum and bass",
                    ];
                    if CLUB_REMIX_MARKERS.iter().any(|m| folded_t.contains(m)) {
                        continue;
                    }
                }
            }
            if folded_t.contains("choreography")
                || folded_t.contains("dance practice")
                || folded_t.contains("official mv")
                || folded_t.contains("official music video")
            {
                score -= 14;
            }
            // Soft penalty (never hard block) for TV/radio fancams & fan-edited uploads so studio tracks rank first
            if !hit.is_topic_channel {
                let is_non_studio_tv_or_fan = folded_t.contains("fancam")
                    || lower_t.contains("직캠")
                    || lower_t.contains("아돌라캠")
                    || folded_t.contains("color coded")
                    || folded_t.contains("performance video")
                    || folded_t.contains("performance film")
                    || folded_t.contains("version ")
                    || folded_t.contains("cover")
                    || folded_ch.contains("radio")
                    || folded_ch.contains("kbs world")
                    || folded_ch.contains("mnet");
                if is_non_studio_tv_or_fan {
                    score -= 18;
                }
                if !hit.is_verified_artist && folded_t.contains("4k") {
                    score -= 10;
                }
            }
            // When the user started Discover from a studio song, strongly demote live/directo/acoustic
            // or alternate versions using the single shared `has_alt_version_marker` predicate.
            if !seed_wants_live_or_acoustic && Self::has_alt_version_marker(&hit.title) {
                score -= 56;
            }
            // Hit-floor & gentle tie-breaker: once a track clears the "established song" threshold
            // (~1M views, or ~200K for official `- Topic` / YTM audio masters), give a flat small
            // bonus so billion-view mainstream hits never crush on-genre hits (nu metal, flamenco, etc.).
            if let Some(views) = hit.view_count {
                let hit_floor = if hit.is_topic_channel {
                    200_000
                } else {
                    1_000_000
                };
                if views >= hit_floor {
                    score += if options.strict_mode { 8 } else { 14 };
                } else if views >= 100_000 {
                    score += if options.strict_mode { 4 } else { 8 };
                } else if views < 50_000 && !hit.is_topic_channel && !hit.is_verified_artist {
                    score -= 45;
                }
            }

            // Strict mode style verification: compare candidate's REAL `/player` + Wikidata tags
            // against active/manual tags and genre families to boost on-genre hits and block drift.
            // Never match auto-tags against song titles (avoids false positives like "Beyoncé - FLAMENCO").
            let mut matched_primary_tag = false;
            if options.strict_mode {
                if !active_tags.is_empty() || !manual_tags.is_empty() {
                    let haystack = format!("{} {}", folded_t, folded_ch);
                    let mut direct_manual_hits = 0i32;
                    let mut direct_active_hits = 0i32;
                    let mut direct_active_bonus = 0i32;

                    for mtag in &manual_tags {
                        if decade_of(mtag).is_some() {
                            continue;
                        }
                        let matched_detected = hit.detected_tags.iter().any(|dt| dt == mtag);
                        if matched_detected || tag_matches_text(&haystack, mtag) {
                            direct_manual_hits += 1;
                            matched_primary_tag = true;
                        }
                    }
                    // Active genre tags are ordered by consensus strength from seed tag resolution:
                    // Tag #1 (e.g. `nu metal`, `flamenco`, `balada`) carries primary weight (+36),
                    // Tag #2 (e.g. `alternative rock`, `pop latino`) carries secondary weight (+16),
                    // preventing mega-broad secondary tags from outranking the defining subgenre.
                    let mut genre_rank = 0usize;
                    for tag in &active_tags {
                        if decade_of(tag).is_some() || manual_tags.iter().any(|m| m == tag) {
                            continue;
                        }
                        if hit.detected_tags.iter().any(|dt| dt == tag) {
                            direct_active_hits += 1;
                            if genre_rank == 0 {
                                matched_primary_tag = true;
                                direct_active_bonus += 36;
                            } else if genre_rank == 1 {
                                direct_active_bonus += 16;
                            } else {
                                direct_active_bonus += 10;
                            }
                        }
                        genre_rank += 1;
                    }

                    let mut cand_families: HashSet<GenreFamily> = HashSet::new();
                    let mut cand_decades: Vec<u16> = Vec::new();
                    for dt in &hit.detected_tags {
                        for &fam in genre_families(dt) {
                            cand_families.insert(fam);
                        }
                        if let Some(dec) = decade_of(dt) {
                            if !cand_decades.contains(&dec) {
                                cand_decades.push(dec);
                            }
                        }
                    }

                    let family_overlap = !active_families.is_empty()
                        && cand_families.iter().any(|f| active_families.contains(f));
                    let has_genre_clash = !active_families.is_empty()
                        && !cand_families.is_empty()
                        && !family_overlap
                        && direct_manual_hits == 0
                        && direct_active_hits == 0;

                    // Auto-tag search injection safety gate: when no manual tags are active,
                    // a `from_tag_search` candidate ONLY enters if Wikidata or `/player`
                    // independently verified that it matches an active genre tag (blocks
                    // title-spam like "Beyoncé - FLAMENCO" and unverified compilation uploads).
                    if hit.from_tag_search && !has_manual_tags && direct_active_hits == 0 {
                        continue;
                    }

                    if has_genre_clash {
                        // In Strict mode, once we have verified genre metadata (from Wikidata or
                        // YouTube `/player`) proving a candidate belongs to a completely unrelated
                        // genre family (e.g. Hip-Hop/Rap inside an Alternative Rock/Metal station),
                        // reject it — even if YouTube's anchor Mix suggested it — so off-genre hits
                        // can never enter the playlist or become future peers!
                        if trace.clash_dropped.len() < 8 {
                            let label_art = strip_topic_suffix(&hit.channel).trim();
                            let short_tags: Vec<&str> = hit
                                .detected_tags
                                .iter()
                                .map(String::as_str)
                                .take(2)
                                .collect();
                            trace.clash_dropped.push(format!(
                                "{}[{}]",
                                label_art,
                                short_tags.join("/")
                            ));
                        }
                        continue;
                    } else {
                        let tag_bonus: i32 =
                            (direct_manual_hits * 36).min(60) + direct_active_bonus.min(52);
                        if tag_bonus > 0 {
                            score += tag_bonus.min(72);
                        } else if family_overlap {
                            // Verified artist matched NO active genre tag (e.g. Bon Jovi glam-metal
                            // inside a `nu metal` + `alternative rock` station): keep as soft
                            // fallback rather than hard-dropping, but demote below on-tag hits.
                            score -= 12;
                        }
                    }

                    if !active_decades.is_empty() && !cand_decades.is_empty() {
                        let min_gap = active_decades
                            .iter()
                            .flat_map(|ad| cand_decades.iter().map(move |cd| ad.abs_diff(*cd)))
                            .min()
                            .unwrap_or(0);
                        if min_gap == 0 {
                            score += 14;
                        } else if min_gap >= 20 {
                            score -= 18;
                        }
                    }
                }
                if let Some(expected_script) = seed_script {
                    if detect_non_latin_script(&hit.title, &hit.channel) == Some(expected_script) {
                        score += 14;
                    }
                }
            }

            // Negative reinforcement for artists the user quickly skipped in this Discover session
            if !avoid_artist_windows.is_empty() {
                let cand_keys = extract_artist_keys(&hit.channel, &hit.title);
                if avoid_artist_windows
                    .iter()
                    .any(|av| artists_overlap_with_title(av, &cand_keys, &folded_t))
                {
                    score -= 95;
                }
            }

            scored.push((score, matched_primary_tag, hit));
        }

        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.2.mix_rank.cmp(&b.2.mix_rank)));

        // Deduplicate alternate versions of the same song within the current candidate batch
        let mut unique_pool: Vec<(i32, bool, RelatedRawHit)> = Vec::with_capacity(scored.len());
        for (sc, primary_match, hit) in scored {
            let hit_label = compose_dedup_label(&hit.title, &hit.channel);
            if unique_pool.iter().any(|(_, _, kept)| {
                let kept_label = compose_dedup_label(&kept.title, &kept.channel);
                Self::are_duplicate_titles(&kept_label, &hit_label)
            }) {
                continue;
            }
            unique_pool.push((sc, primary_match, hit));
        }

        // Artist cooldown & per-batch diversity scheduling:
        // require at least 2 tracks by other artists before repeating an artist AND prefer
        // at most 2 tracks per artist per curated batch so one artist never dominates the radio.
        let mut selected: Vec<SearchResultItem> = Vec::with_capacity(limit);
        let mut recent_window: Vec<Vec<String>> = recent_artists
            .iter()
            .map(|entry| {
                let (ch, ti) = entry.split_once("||").unwrap_or((entry.as_str(), ""));
                extract_artist_keys(ch, ti)
            })
            .filter(|keys| !keys.is_empty())
            .collect();
        if recent_window.len() > 2 {
            recent_window = recent_window.split_off(recent_window.len() - 2);
        }
        let mut batch_artist_counts: Vec<(Vec<String>, usize)> = Vec::new();
        let artist_batch_count = |counts: &[(Vec<String>, usize)], keys: &[String], title_folded: &str| -> usize {
            counts
                .iter()
                .filter(|(k, _)| artists_overlap_with_title(k, keys, title_folded))
                .map(|(_, c)| *c)
                .max()
                .unwrap_or(0)
        };

        let push_item = |hit: &RelatedRawHit, primary_match: bool, out: &mut Vec<SearchResultItem>| {
            let is_official = !hit.is_live
                && (hit.is_topic_channel
                    || (hit.is_verified_artist && is_official_audio_title(&hit.title)));
            out.push(SearchResultItem {
                id: hit.id.clone(),
                title: clean_music_title(&hit.title),
                artist: hit.channel.clone(),
                duration: hit.duration,
                source: "remote".to_string(),
                target: format!("https://www.youtube.com/watch?v={}", hit.id),
                is_official_audio: is_official,
                is_live: hit.is_live,
                from_anchor: hit.from_anchor_mix,
                matches_primary_tag: primary_match,
                sparse_seed: false,
                pool_warming: false,
            });
        };

        while selected.len() < limit && !unique_pool.is_empty() {
            // Tier 1: strict 2-song cooldown AND <= 1 prior pick of this artist in this batch
            // Tier 2: strict 2-song cooldown (allows 2nd track in batch if pool is small)
            // Tier 3: 1-song cooldown
            // Tier 4: best remaining only if unavoidable
            let pick_idx = unique_pool
                .iter()
                .position(|(_, _, h)| {
                    let keys = extract_artist_keys(&h.channel, &h.title);
                    let title_folded = fold_latin_str(&h.title.to_lowercase());
                    let under_cap = artist_batch_count(&batch_artist_counts, &keys, &title_folded) < 2;
                    under_cap
                        && !recent_window
                            .iter()
                            .any(|r| artists_overlap_with_title(r, &keys, &title_folded))
                })
                .or_else(|| {
                    unique_pool.iter().position(|(_, _, h)| {
                        let keys = extract_artist_keys(&h.channel, &h.title);
                        let title_folded = fold_latin_str(&h.title.to_lowercase());
                        !recent_window
                            .iter()
                            .any(|r| artists_overlap_with_title(r, &keys, &title_folded))
                    })
                })
                .or_else(|| {
                    unique_pool.iter().position(|(_, _, h)| {
                        let keys = extract_artist_keys(&h.channel, &h.title);
                        let title_folded = fold_latin_str(&h.title.to_lowercase());
                        recent_window
                            .last()
                            .map(|last| !artists_overlap_with_title(last, &keys, &title_folded))
                            .unwrap_or(true)
                    })
                })
                .unwrap_or(0);

            let (chosen_score, chosen_primary, chosen) = unique_pool.remove(pick_idx);
            let keys = extract_artist_keys(&chosen.channel, &chosen.title);
            let title_folded = fold_latin_str(&chosen.title.to_lowercase());
            if !keys.is_empty() {
                if let Some((_, c)) = batch_artist_counts
                    .iter_mut()
                    .find(|(k, _)| artists_overlap_with_title(k, &keys, &title_folded))
                {
                    *c += 1;
                } else {
                    batch_artist_counts.push((keys.clone(), 1));
                }
                recent_window.push(keys);
                if recent_window.len() > 2 {
                    recent_window.remove(0);
                }
            }
            if trace.top_picked.len() < 6 {
                let src = match (chosen.from_anchor_mix, chosen.from_peer_mix, chosen.from_tag_search) {
                    (true, true, _) => "A+P",
                    (true, false, _) => "A",
                    (false, true, _) => "P",
                    (_, _, true) => "T",
                    _ => "S",
                };
                let short_t: String = clean_music_title(&chosen.title).chars().take(28).collect();
                let short_tags: Vec<&str> = chosen
                    .detected_tags
                    .iter()
                    .map(String::as_str)
                    .take(2)
                    .collect();
                let views_k = chosen
                    .view_count
                    .map(|v| format!("{}k", v / 1000))
                    .unwrap_or_else(|| "-".to_string());
                trace.top_picked.push(format!(
                    "{}({},{},v={},[{}])",
                    short_t,
                    chosen_score,
                    src,
                    views_k,
                    short_tags.join("/")
                ));
            }
            push_item(&chosen, chosen_primary, &mut selected);
        }

        (selected, trace)
    }
}

/// Extracts canonical song tokens (stripping MV/Visualizer/Official/Choreography noise while
/// preserving numbers & percentages like "0%"), used to catch duplicate versions of the same song.
fn compose_dedup_label(title: &str, channel: &str) -> String {
    let t = title.trim();
    let low = t.to_lowercase();
    let has_sep = low.contains(" - ")
        || low.contains(" — ")
        || low.contains(" – ")
        || low.contains(" by ");
    let ch = strip_topic_suffix(channel).trim();
    if !has_sep
        && !ch.is_empty()
        && ch.to_lowercase() != "youtube"
        && !low.contains(&ch.to_lowercase())
    {
        format!("{} - {}", ch, t)
    } else {
        t.to_string()
    }
}

fn canonical_song_tokens(raw_title: &str) -> HashSet<String> {
    const NOISE: &[&str] = &[
        "official",
        "oficial",
        "mv",
        "music",
        "video",
        "videoclip",
        "visualizer",
        "visualiser",
        "debut",
        "audio",
        "lyric",
        "lyrics",
        "letra",
        "letras",
        "lirik",
        "terjemahan",
        "paroles",
        "testo",
        "testi",
        "songtext",
        "traduccion",
        "traducción",
        "traducao",
        "tradução",
        "legendado",
        "acoustic",
        "acustico",
        "acústico",
        "unplugged",
        "session",
        "sessions",
        "choreography",
        "performance",
        "dance",
        "practice",
        "ver",
        "version",
        "versión",
        "hd",
        "hq",
        "4k",
        "live",
        "teaser",
        "clip",
        "short",
        "full",
        "sub",
        "subs",
        "espanol",
        "español",
        "spanish",
        "english",
        "feat",
        "ft",
        "featuring",
        "prod",
        "remastered",
        "remaster",
        "the",
        "a",
        "an",
        "el",
        "la",
        "los",
        "las",
        "de",
        "del",
        "of",
        "by",
        "x",
        "y",
        "and",
    ];

    let cleaned = fold_latin_str(&clean_music_title(raw_title).to_lowercase());
    let mut tokens = HashSet::new();
    let mut buf = String::new();

    let flush = |b: &mut String, out: &mut HashSet<String>| {
        let tok = b.trim_matches('%').to_string();
        let raw_tok = b.clone();
        b.clear();
        if tok.is_empty() {
            return;
        }
        // Keep tokens with >= 2 chars OR numeric/percentage titles like "0%" / "7"
        let has_digit = tok.chars().any(|c| c.is_ascii_digit());
        if !has_digit && tok.chars().count() < 2 {
            return;
        }
        if NOISE.contains(&tok.as_str()) {
            return;
        }
        if raw_tok.ends_with('%') && has_digit {
            out.insert(raw_tok);
        } else {
            out.insert(tok);
        }
    };

    for ch in cleaned.chars() {
        if ch.is_alphanumeric() || ch == '%' {
            buf.push(ch);
        } else {
            flush(&mut buf, &mut tokens);
        }
    }
    flush(&mut buf, &mut tokens);
    tokens
}

/// Extracts just the quoted or post-dash song name tokens when present, helping distinguish
/// "SANTOS BRAVOS - ORIGAMI" from "SANTOS BRAVOS - MHM" while matching "ORIGAMI" with "ORIGAMI OFFICIAL MV".
fn core_title_part(raw_title: &str) -> String {
    // Check quoted song title first (e.g. SANTOS BRAVOS "0%" DEBUT VISUALIZER -> 0%)
    for (open, close) in [('"', '"'), ('“', '”'), ('\'', '\''), ('‘', '’'), ('«', '»')] {
        if let Some(start) = raw_title.find(open) {
            let rest = &raw_title[start + open.len_utf8()..];
            if let Some(end) = rest.find(close) {
                let inside = rest[..end].trim();
                if !inside.is_empty() && inside.len() <= 60 {
                    return inside.to_string();
                }
            }
        }
    }
    // Otherwise prefer the part after " - " if present (Artist - Song)
    for sep in [" - ", " — ", " – "] {
        if let Some((_, right)) = raw_title.split_once(sep) {
            let trimmed = right.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    raw_title.to_string()
}

/// Extracts normalized artist/collaborator keys from BOTH channel (handling "HYBE LABELS y SANTOS BRAVOS",
/// "HYBE LABELS y 2 más", "- Topic") and title patterns (`[ARTIST] ...`, `ARTIST - Song`, `ARTIST "Song"`, `... | ARTIST`).
fn extract_artist_keys(channel: &str, title: &str) -> Vec<String> {
    const GENERIC_LABELS: &[&str] = &[
        "hybe labels",
        "smtown",
        "jyp entertainment",
        "yg entertainment",
        "1thek",
        "stone music entertainment",
        "starshiptv",
        "sony music",
        "warner music",
        "universal music",
        "youtube",
        "mv",
        "hd",
        "4k",
        "live",
        "audio",
        "lyrics",
        "teaser",
        "sub",
        "color coded",
    ];

    let mut keys: Vec<String> = Vec::new();
    let mut push_clean = |candidate: String| {
        let trimmed = candidate.trim().to_string();
        if trimmed.len() < 2
            || trimmed.ends_with(" más")
            || trimmed.ends_with(" mas")
            || trimmed.ends_with(" more")
            || trimmed
                .chars()
                .all(|c| c.is_ascii_digit() || c.is_whitespace())
            || GENERIC_LABELS.contains(&trimmed.as_str())
        {
            return;
        }
        if !keys.contains(&trimmed) {
            keys.push(trimmed);
        }
    };

    let mut push_key = |raw: &str| {
        let stripped = fold_latin_str(&strip_topic_suffix(raw).to_lowercase())
            .replace("vevo", "")
            .replace("official", "")
            .replace("oficial", "");
        // Strip wrapping/stray brackets, pipes & decorative symbols, collapsing whitespace
        let normalized: String = stripped
            .chars()
            .map(|c| {
                if matches!(
                    c,
                    '[' | ']' | '(' | ')' | '{' | '}' | '|' | '✨' | '★' | '•'
                ) {
                    ' '
                } else {
                    c
                }
            })
            .collect::<String>()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");

        // If mixed Latin + CJK/Hangul (e.g. "santos bravos サントスブラボス 산토스브라보스"),
        // also push the clean Latin segment so it overlaps reliably with Latin-only uploads.
        let has_non_ascii_alpha = normalized
            .chars()
            .any(|c| !c.is_ascii() && c.is_alphabetic());
        if has_non_ascii_alpha {
            let latin_only: String = normalized
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '&' || c == '\'' || c.is_whitespace() {
                        c
                    } else {
                        ' '
                    }
                })
                .collect::<String>()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            if latin_only.len() >= 3 {
                push_clean(latin_only);
            }
        }

        push_clean(normalized);
    };

    // 1. Split YouTube collaborator channels ("HYBE LABELS y SANTOS BRAVOS", "Artist A & Artist B")
    let chan_norm = strip_topic_suffix(channel);
    let mut split_found = false;
    for sep in [" y ", " and ", " & ", ", ", " x ", " X "] {
        if chan_norm.contains(sep) {
            split_found = true;
            for part in chan_norm.split(sep) {
                push_key(part);
            }
        }
    }
    if !split_found {
        push_key(chan_norm);
    }

    // 2. Leading `[ARTIST]` prefix (e.g. `[SANTOS BRAVOS] 'Ella es el Hechizo...'`)
    let trimmed_title = title.trim_start();
    if let Some(rest) = trimmed_title.strip_prefix('[') {
        if let Some(end) = rest.find(']') {
            let inside = rest[..end].trim();
            if inside.len() >= 2 && inside.len() <= 45 {
                push_key(inside);
            }
        }
    }

    // 3. Title lead before " - " / " — " / " – " or before opening quote (e.g. `SANTOS BRAVOS "0%" ...`)
    let mut dash_found = false;
    for sep in [" - ", " — ", " – "] {
        if let Some((lead, _)) = title.split_once(sep) {
            dash_found = true;
            for csep in [" x ", " X ", " & ", " feat. ", " ft. "] {
                if lead.contains(csep) {
                    for part in lead.split(csep) {
                        push_key(part);
                    }
                }
            }
            push_key(lead);
            break;
        }
    }
    if !dash_found {
        let mut quote_found = false;
        for q in ['"', '“', '\'', '「', '【'] {
            if let Some(pos) = title.find(q) {
                quote_found = true;
                let lead = title[..pos].trim();
                if lead.len() >= 2 && lead.len() <= 48 {
                    push_key(lead);
                }
                break;
            }
        }
        // Handle separator-free collaboration titles (e.g. "Camaron de la isla y Paco de Lucia Como El Agua")
        if !quote_found {
            let low_t = title.to_lowercase();
            for conn in [" y ", " & ", " feat. ", " feat ", " ft. ", " ft ", " con ", " vs. ", " vs "] {
                if let Some(pos) = low_t.find(conn) {
                    if title.is_char_boundary(pos) {
                        let lead = title[..pos].trim();
                        if (1..=5).contains(&lead.split_whitespace().count()) && lead.len() >= 3 {
                            push_key(lead);
                        }
                    }
                    break;
                }
            }
        }
    }
    // Also extract trailing artist when formatted as "Song - Artist" with non-ASCII artist name (e.g. "あまく危険な香り - 山下達郎")
    for sep in [" - ", " — ", " – "] {
        if let Some((_, tail)) = title.rsplit_once(sep) {
            let clean_tail = tail.trim();
            if clean_tail.chars().any(|c| !c.is_ascii() && c.is_alphabetic())
                && clean_tail.chars().count() >= 2
                && clean_tail.chars().count() <= 24
            {
                push_key(clean_tail);
            }
            break;
        }
    }

    // 4. Trailing `| ARTIST` suffix (e.g. `“Gabriela” Performance Video | KATSEYE`)
    if let Some((_, tail)) = title.rsplit_once('|') {
        let tail = tail.trim();
        if tail.len() >= 2 && tail.len() <= 40 {
            push_key(tail);
        }
    }

    keys
}

fn contains_whole_phrase_min(haystack_lower: &str, needle: &str, min_bytes: usize) -> bool {
    if needle.len() < min_bytes || haystack_lower.len() < needle.len() {
        return false;
    }
    let mut search_from = 0usize;
    while let Some(rel) = haystack_lower[search_from..].find(needle) {
        let start = search_from + rel;
        let end = start + needle.len();
        let left_ok = haystack_lower[..start]
            .chars()
            .next_back()
            .map(|c| !c.is_alphanumeric())
            .unwrap_or(true);
        let right_ok = haystack_lower[end..]
            .chars()
            .next()
            .map(|c| !c.is_alphanumeric())
            .unwrap_or(true);
        if left_ok && right_ok {
            return true;
        }
        if let Some(ch) = haystack_lower[start..].chars().next() {
            search_from = start + ch.len_utf8();
        } else {
            break;
        }
    }
    false
}

fn contains_whole_phrase(haystack_lower: &str, needle: &str) -> bool {
    contains_whole_phrase_min(haystack_lower, needle, 5)
}

fn artists_overlap(a: &[String], b: &[String]) -> bool {
    a.iter().any(|ka| {
        b.iter().any(|kb| {
            ka == kb
                || (ka.len() >= 4
                    && kb.len() >= 4
                    && (contains_whole_phrase(ka, kb) || contains_whole_phrase(kb, ka)))
        })
    })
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

fn fold_latin_str(s: &str) -> String {
    s.chars()
        .flat_map(|c| c.to_lowercase())
        .map(fold_latin_char)
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum GenreFamily {
    FlamencoIberian,
    RockAlt,
    HardRock,
    PopRockSoft,
    Metal,
    HipHopRap,
    LatinUrban,
    LatinTropical,
    Brazilian,
    CityPopJPop,
    KPop,
    PopMainstream,
    SoulFunkRnB,
    Electronic,
    JazzBlues,
    FolkCountry,
    ReggaeSka,
    Afrobeat,
    ClassicalScore,
}

fn strip_trailing_music_word(s: &str) -> &str {
    for suffix in [" music", " musica", " música", " subculture"] {
        if let Some(prefix) = s.strip_suffix(suffix) {
            let p = prefix.trim();
            if p.chars().count() >= 2 {
                return p;
            }
        }
    }
    s
}

fn genre_families(canonical_tag: &str) -> &'static [GenreFamily] {
    use GenreFamily::*;
    match canonical_tag {
        "flamenco" | "nuevo flamenco" | "rumba" | "rumba flamenca" | "rumba catalana"
        | "sevillanas" | "copla" | "bulerias" | "alegrias" | "fandango" | "solea" | "fado"
        | "pasodoble" | "flamenco pop" | "flamenco rock" => &[FlamencoIberian],
        "hard rock" | "classic rock" | "arena rock" | "blues rock" | "southern rock"
        | "glam rock" | "stoner rock" | "grunge" | "post-grunge" | "punk" | "punk rock"
        | "post-punk" | "alternative rock" | "progressive rock" | "psychedelic rock"
        | "art rock" | "garage rock" | "noise rock" | "rap rock" | "rock urbano" | "j-rock"
        | "visual kei" => &[HardRock, RockAlt],
        "rock" | "indie rock" | "indie" | "pop punk" | "emo" | "shoegaze" | "folk rock"
        | "math rock" | "surf rock" | "rockabilly" | "rock and roll" | "rock en español"
        | "rock latino" | "rock argentino" | "indie español" => &[RockAlt],
        "soft rock" | "pop rock" | "power pop" | "dream pop" | "britpop" => {
            &[PopRockSoft, PopMainstream, RockAlt]
        }
        "metal" | "heavy metal" | "thrash metal" | "speed metal" | "nu metal"
        | "alternative metal" | "metalcore" | "death metal" | "black metal" | "power metal"
        | "progressive metal" | "symphonic metal" | "doom metal" | "gothic metal"
        | "industrial metal" | "industrial" | "hardcore" | "post-hardcore" | "glam metal" => {
            &[Metal, HardRock]
        }
        "hip hop" | "rap" | "trap" | "boom bap" | "gangsta rap" | "old school hip hop"
        | "conscious hip hop" | "drill" | "grime" | "lo-fi hip hop" | "rap en español"
        | "k-hip hop" | "horrorcore" => &[HipHopRap],
        "reggaeton" | "dembow" | "latin trap" | "trap latino" | "urbano latino"
        | "funk carioca" => &[LatinUrban],
        "salsa" | "bachata" | "merengue" | "cumbia" | "vallenato" | "bolero" | "tango"
        | "ranchera" | "mariachi" | "corridos" | "corridos tumbados" | "banda" | "norteno"
        | "regional mexicano" | "latin jazz" | "son cubano" => &[LatinTropical],
        "bossa nova" | "mpb" | "samba" | "sertanejo" | "pagode" | "forro" => &[Brazilian],
        "city pop" | "j-pop" | "shibuya-kei" | "enka" | "future funk" => {
            &[CityPopJPop, SoulFunkRnB]
        }
        "anime" => &[CityPopJPop],
        "k-pop" | "k-r&b" => &[KPop, PopMainstream],
        "pop" | "dance pop" | "teen pop" | "electropop" | "art pop" | "chamber pop"
        | "baroque pop" | "hyperpop" | "europop" | "pop latino" | "pop español" | "indie pop"
        | "ballad" | "balada" | "balada pop" | "latin ballad" | "pop ballad"
        | "adult contemporary" | "soft pop" | "easy listening" | "c-pop" | "chanson"
        | "canzone" | "italian pop" | "schlager" | "bollywood" | "arabic pop" | "raï" => {
            &[PopMainstream]
        }
        "synthpop" => &[PopMainstream, Electronic],
        "new wave" => &[PopMainstream, Electronic, PopRockSoft],
        "funk" | "soul" | "neo-soul" | "motown" | "r&b" | "contemporary r&b" | "gospel"
        | "disco" | "italo disco" => &[SoulFunkRnB],
        "electronic" | "edm" | "house" | "deep house" | "tech house" | "progressive house"
        | "tropical house" | "electro house" | "french house" | "techno" | "trance"
        | "psytrance" | "drum and bass" | "jungle" | "dubstep" | "uk garage" | "breakbeat"
        | "trip hop" | "downtempo" | "ambient" | "chillout" | "chillwave" | "synthwave"
        | "retrowave" | "vaporwave" | "lo-fi" | "idm" | "eurodance" | "dance" | "electro"
        | "big beat" | "darkwave" | "coldwave" => &[Electronic],
        "jazz" | "smooth jazz" | "acid jazz" | "jazz fusion" | "bebop" | "swing" | "blues"
        | "delta blues" | "electric blues" => &[JazzBlues],
        "folk" | "indie folk" | "acoustic" | "singer-songwriter" | "cantautor" | "trova"
        | "country" | "alt-country" | "americana" | "bluegrass" | "celtic" => &[FolkCountry],
        "reggae" | "dub" | "ska" | "ska punk" | "dancehall" | "rocksteady" => &[ReggaeSka],
        "afrobeat" | "afrobeats" | "amapiano" | "highlife" => &[Afrobeat],
        "classical" | "baroque" | "opera" | "orchestral" | "soundtrack" | "film score"
        | "video game" | "new age" => &[ClassicalScore],
        // Infer family for dynamic Wikidata subgenres not explicitly enumerated above
        other => {
            let f = fold_latin_str(other);
            if f.contains("flamenco") || f.contains("rumba") || f.contains("copla") {
                &[FlamencoIberian]
            } else if f.contains("metal") {
                &[Metal, HardRock]
            } else if f.contains("grunge") || f.contains("punk") {
                &[HardRock, RockAlt]
            } else if f.contains("rock") {
                &[RockAlt]
            } else if f.contains("ballad") || f.contains("balada") || f.contains("pop") {
                &[PopMainstream]
            } else if f.contains("rap") || f.contains("hip hop") || f.contains("hip-hop") || f.contains("trap") {
                &[HipHopRap]
            } else if f.contains("jazz") || f.contains("blues") {
                &[JazzBlues]
            } else if f.contains("folk") || f.contains("country") || f.contains("acoustic") {
                &[FolkCountry]
            } else if f.contains("house") || f.contains("techno") || f.contains("trance") || f.contains("electro") {
                &[Electronic]
            } else if f.contains("soul") || f.contains("funk") || f.contains("r&b") {
                &[SoulFunkRnB]
            } else {
                &[]
            }
        }
    }
}

fn direct_same_family_umbrella(primary_tag: &str) -> Option<&'static str> {
    if is_umbrella_genre_tag(primary_tag) {
        return None;
    }
    let fams = genre_families(primary_tag);
    // Strict same-family mapping ONLY — NEVER cross from Metal to `rock`!
    if fams.contains(&GenreFamily::Metal) {
        Some("metal")
    } else if fams.contains(&GenreFamily::PopMainstream) {
        Some("pop")
    } else if fams.contains(&GenreFamily::RockAlt) {
        Some("rock")
    } else if fams.contains(&GenreFamily::Electronic) {
        Some("electronic")
    } else {
        None
    }
}

fn is_latin_pop_bridge_tag(tag: &str) -> bool {
    matches!(
        tag,
        "pop latino" | "pop español" | "balada" | "balada pop" | "latin ballad"
    )
}

fn is_latin_rock_bridge_tag(tag: &str) -> bool {
    matches!(
        tag,
        "rock latino"
            | "rock en español"
            | "rock argentino"
            | "latin alternative"
            | "indie español"
    )
}

/// Symmetric cross-family bridge (`pop latino` <-> `rock latino / rock en español / latin alternative`)
/// kept strictly OUTSIDE `own_families` so it yields `Compatible (42g)` without mutating
/// `foreign_specific_ratio`, tag promotion, or unanchored expansion.
fn matches_latin_pop_rock_bridge(own_tags: &[String], artist_tags: &[String]) -> bool {
    let own_latin_pop = own_tags.iter().any(|t| is_latin_pop_bridge_tag(t));
    let own_latin_rock = own_tags.iter().any(|t| is_latin_rock_bridge_tag(t));
    let art_latin_pop = artist_tags.iter().any(|t| is_latin_pop_bridge_tag(t));
    let art_latin_rock = artist_tags.iter().any(|t| is_latin_rock_bridge_tag(t));
    (own_latin_pop && art_latin_rock) || (own_latin_rock && art_latin_pop)
}

fn is_umbrella_genre_tag(canonical_tag: &str) -> bool {
    matches!(
        canonical_tag,
        "pop" | "rock" | "latin" | "electronic" | "dance" | "world"
    )
}

fn is_region_only_tag(canonical_tag: &str) -> bool {
    matches!(
        canonical_tag,
        "japanese"
            | "korean"
            | "spanish"
            | "latin"
            | "british"
            | "french"
            | "italian"
            | "brazilian"
            | "mexican"
            | "argentinian"
            | "colombian"
            | "cuban"
            | "jamaican"
            | "irish"
    )
}

fn decade_of(canonical_tag: &str) -> Option<u16> {
    match canonical_tag {
        "50s" => Some(1950),
        "60s" => Some(1960),
        "70s" => Some(1970),
        "80s" => Some(1980),
        "90s" => Some(1990),
        "2000s" => Some(2000),
        "2010s" => Some(2010),
        "2020s" => Some(2020),
        _ => None,
    }
}

fn lookup_canonical_musical_tag(spaced: &str, compact: &str) -> Option<&'static str> {
    // Convert explicit 4-digit musical years (1950..=2029) into their canonical decade tag
    if spaced.len() == 4 && spaced.chars().all(|c| c.is_ascii_digit()) {
        if let Ok(year) = spaced.parse::<u32>() {
            return match year {
                1950..=1959 => Some("50s"),
                1960..=1969 => Some("60s"),
                1970..=1979 => Some("70s"),
                1980..=1989 => Some("80s"),
                1990..=1999 => Some("90s"),
                2000..=2009 => Some("2000s"),
                2010..=2019 => Some("2010s"),
                2020..=2029 => Some("2020s"),
                _ => None,
            };
        }
    }
    match spaced {
        // Eras / Decades
        "50s" | "50 s" | "1950s" | "anos 50" | "fifties" | "50s music" => return Some("50s"),
        "60s" | "60 s" | "1960s" | "anos 60" | "sixties" | "60s music" => return Some("60s"),
        "70s" | "70 s" | "1970s" | "anos 70" | "seventies" | "70s music" => return Some("70s"),
        "80s" | "80 s" | "1980s" | "anos 80" | "eighties" | "80s music" | "80s pop"
        | "80s rock" => return Some("80s"),
        "90s" | "90 s" | "1990s" | "anos 90" | "nineties" | "90s music" | "90s rock"
        | "90s pop" => return Some("90s"),
        "2000s" | "00s" | "00 s" | "anos 2000" | "2000s music" => return Some("2000s"),
        "2010s" | "10s" | "2010s music" => return Some("2010s"),
        "2020s" | "2020s music" => return Some("2020s"),

        // Flamenco & Iberian
        "flamenco" | "cante jondo" | "cante flamenco" | "flamenco tradicional" => {
            return Some("flamenco")
        }
        "nuevo flamenco" | "new flamenco" | "flamenco fusion" => return Some("nuevo flamenco"),
        "flamenco pop" | "flamenquito" => return Some("flamenco pop"),
        "rumba" => return Some("rumba"),
        "rumba flamenca" | "rumbas" => return Some("rumba flamenca"),
        "rumba catalana" => return Some("rumba catalana"),
        "sevillanas" => return Some("sevillanas"),
        "copla" | "copla espanola" => return Some("copla"),
        "bulerias" | "buleria" => return Some("bulerias"),
        "alegrias" => return Some("alegrias"),
        "fandango" | "fandangos" => return Some("fandango"),
        "solea" | "soleares" => return Some("solea"),
        "pasodoble" => return Some("pasodoble"),
        "fado" => return Some("fado"),

        // Rock & Alternative
        "rock" => return Some("rock"),
        "classic rock" | "rock clasico" => return Some("classic rock"),
        "hard rock" | "rock duro" => return Some("hard rock"),
        "soft rock" => return Some("soft rock"),
        "alternative rock" | "alt rock" | "rock alternativo" | "alternative" => {
            return Some("alternative rock")
        }
        "indie rock" => return Some("indie rock"),
        "indie" => return Some("indie"),
        "indie pop" => return Some("indie pop"),
        "indie folk" => return Some("indie folk"),
        "indie espanol" => return Some("indie español"),
        "britpop" | "brit pop" => return Some("britpop"),
        "grunge" => return Some("grunge"),
        "post grunge" => return Some("post-grunge"),
        "punk" => return Some("punk"),
        "punk rock" => return Some("punk rock"),
        "pop punk" => return Some("pop punk"),
        "post punk" => return Some("post-punk"),
        "emo" | "emo rock" => return Some("emo"),
        "shoegaze" => return Some("shoegaze"),
        "dream pop" => return Some("dream pop"),
        "psychedelic rock" | "psychedelic" | "rock psicodelico" => return Some("psychedelic rock"),
        "progressive rock" | "prog rock" | "rock progresivo" => return Some("progressive rock"),
        "art rock" => return Some("art rock"),
        "garage rock" => return Some("garage rock"),
        "blues rock" => return Some("blues rock"),
        "folk rock" => return Some("folk rock"),
        "southern rock" => return Some("southern rock"),
        "glam rock" => return Some("glam rock"),
        "stoner rock" => return Some("stoner rock"),
        "math rock" => return Some("math rock"),
        "noise rock" => return Some("noise rock"),
        "surf rock" => return Some("surf rock"),
        "rockabilly" => return Some("rockabilly"),
        "rock and roll" | "rock n roll" | "rock & roll" => return Some("rock and roll"),
        "power pop" => return Some("power pop"),
        "pop rock" => return Some("pop rock"),
        "arena rock" => return Some("arena rock"),
        "rap rock" => return Some("rap rock"),
        "rock urbano" => return Some("rock urbano"),
        "flamenco rock" => return Some("flamenco rock"),
        "glam metal" | "hair metal" => return Some("glam metal"),
        "rock en espanol" | "rock espanol" => return Some("rock en español"),
        "rock latino" | "latin rock" => return Some("rock latino"),
        "rock argentino" | "rock nacional" => return Some("rock argentino"),

        // Metal & Hardcore
        "metal" => return Some("metal"),
        "heavy metal" => return Some("heavy metal"),
        "thrash metal" | "thrash" => return Some("thrash metal"),
        "nu metal" | "numetal" => return Some("nu metal"),
        "alternative metal" | "alt metal" => return Some("alternative metal"),
        "metalcore" => return Some("metalcore"),
        "death metal" => return Some("death metal"),
        "black metal" => return Some("black metal"),
        "power metal" => return Some("power metal"),
        "progressive metal" | "prog metal" => return Some("progressive metal"),
        "symphonic metal" => return Some("symphonic metal"),
        "doom metal" => return Some("doom metal"),
        "gothic metal" => return Some("gothic metal"),
        "industrial metal" => return Some("industrial metal"),
        "industrial" => return Some("industrial"),
        "hardcore" | "hardcore punk" => return Some("hardcore"),
        "post hardcore" => return Some("post-hardcore"),

        // Pop, Soul, Funk, R&B
        "pop" => return Some("pop"),
        "synthpop" | "synth pop" => return Some("synthpop"),
        "electropop" | "electro pop" => return Some("electropop"),
        "dance pop" => return Some("dance pop"),
        "teen pop" => return Some("teen pop"),
        "art pop" => return Some("art pop"),
        "chamber pop" => return Some("chamber pop"),
        "baroque pop" => return Some("baroque pop"),
        "hyperpop" => return Some("hyperpop"),
        "europop" => return Some("europop"),
        "pop latino" | "latin pop" => return Some("pop latino"),
        "pop espanol" | "spanish pop" => return Some("pop español"),
        "ballad" | "power ballad" | "sentimental ballad" => return Some("ballad"),
        "pop ballad" | "balada pop" => return Some("balada pop"),
        "latin ballad" | "balada latina" | "balada" | "baladas" | "balada romantica" => {
            return Some("balada")
        }
        "adult contemporary" => return Some("adult contemporary"),
        "soft pop" => return Some("soft pop"),
        "easy listening" => return Some("easy listening"),
        "italian pop" => return Some("italian pop"),
        "disco" => return Some("disco"),
        "italo disco" => return Some("italo disco"),
        "funk" | "funky" => return Some("funk"),
        "soul" => return Some("soul"),
        "neo soul" => return Some("neo-soul"),
        "motown" => return Some("motown"),
        "r&b" | "r & b" | "rnb" | "rhythm and blues" | "rhythm & blues" => return Some("r&b"),
        "contemporary r&b" => return Some("contemporary r&b"),
        "gospel" => return Some("gospel"),

        // Hip Hop & Rap
        "hip hop" | "hiphop" => return Some("hip hop"),
        "rap" => return Some("rap"),
        "trap" => return Some("trap"),
        "boom bap" => return Some("boom bap"),
        "gangsta rap" => return Some("gangsta rap"),
        "old school hip hop" | "old school rap" => return Some("old school hip hop"),
        "conscious hip hop" => return Some("conscious hip hop"),
        "drill" | "uk drill" => return Some("drill"),
        "grime" => return Some("grime"),
        "lo fi hip hop" | "lofi hip hop" => return Some("lo-fi hip hop"),
        "rap en espanol" | "rap espanol" => return Some("rap en español"),

        // Latin, Tropical, Regional & Brazilian
        "reggaeton" | "regueton" => return Some("reggaeton"),
        "dembow" => return Some("dembow"),
        "latin trap" => return Some("latin trap"),
        "trap latino" => return Some("trap latino"),
        "urbano latino" | "latin urban" => return Some("urbano latino"),
        "salsa" | "salsa romantica" => return Some("salsa"),
        "bachata" => return Some("bachata"),
        "merengue" => return Some("merengue"),
        "cumbia" => return Some("cumbia"),
        "vallenato" => return Some("vallenato"),
        "bolero" | "boleros" => return Some("bolero"),
        "tango" => return Some("tango"),
        "ranchera" | "rancheras" => return Some("ranchera"),
        "mariachi" => return Some("mariachi"),
        "corridos" | "corrido" => return Some("corridos"),
        "corridos tumbados" => return Some("corridos tumbados"),
        "banda" | "musica de banda" => return Some("banda"),
        "norteno" | "nortena" => return Some("norteno"),
        "regional mexicano" => return Some("regional mexicano"),
        "son cubano" => return Some("son cubano"),
        "latin jazz" => return Some("latin jazz"),
        "bossa nova" | "bossanova" => return Some("bossa nova"),
        "mpb" => return Some("mpb"),
        "samba" => return Some("samba"),
        "sertanejo" => return Some("sertanejo"),
        "pagode" => return Some("pagode"),
        "forro" => return Some("forro"),
        "funk carioca" | "baile funk" => return Some("funk carioca"),

        // Asian Scenes (JP / KR / CN / IN)
        "city pop" | "citypop" | "japanese city pop" => return Some("city pop"),
        "j pop" | "jpop" | "japanese pop" => return Some("j-pop"),
        "j rock" | "jrock" | "japanese rock" => return Some("j-rock"),
        "shibuya kei" => return Some("shibuya-kei"),
        "visual kei" => return Some("visual kei"),
        "enka" => return Some("enka"),
        "anime" | "anisong" | "anime ost" => return Some("anime"),
        "k pop" | "kpop" | "korean pop" => return Some("k-pop"),
        "k hip hop" | "khiphop" => return Some("k-hip hop"),
        "k r&b" | "krnb" => return Some("k-r&b"),
        "c pop" | "cpop" | "mandopop" | "cantopop" => return Some("c-pop"),
        "bollywood" | "filmi" => return Some("bollywood"),

        // Electronic & Dance
        "electronic" | "electronica" => return Some("electronic"),
        "edm" => return Some("edm"),
        "house" => return Some("house"),
        "deep house" => return Some("deep house"),
        "tech house" => return Some("tech house"),
        "progressive house" => return Some("progressive house"),
        "tropical house" => return Some("tropical house"),
        "electro house" => return Some("electro house"),
        "french house" => return Some("french house"),
        "techno" => return Some("techno"),
        "trance" => return Some("trance"),
        "psytrance" => return Some("psytrance"),
        "drum and bass" | "drum & bass" | "dnb" => return Some("drum and bass"),
        "jungle" => return Some("jungle"),
        "dubstep" => return Some("dubstep"),
        "uk garage" => return Some("uk garage"),
        "breakbeat" => return Some("breakbeat"),
        "trip hop" | "triphop" => return Some("trip hop"),
        "downtempo" => return Some("downtempo"),
        "ambient" => return Some("ambient"),
        "chillout" | "chill out" | "chill" => return Some("chillout"),
        "chillwave" => return Some("chillwave"),
        "synthwave" => return Some("synthwave"),
        "retrowave" => return Some("retrowave"),
        "vaporwave" => return Some("vaporwave"),
        "future funk" => return Some("future funk"),
        "lo fi" | "lofi" => return Some("lo-fi"),
        "idm" => return Some("idm"),
        "eurodance" => return Some("eurodance"),
        "dance" => return Some("dance"),
        "electro" => return Some("electro"),
        "big beat" => return Some("big beat"),
        "new wave" => return Some("new wave"),
        "darkwave" => return Some("darkwave"),
        "coldwave" => return Some("coldwave"),

        // Jazz, Blues, Folk, Country, Reggae, World & Classical
        "jazz" => return Some("jazz"),
        "smooth jazz" => return Some("smooth jazz"),
        "acid jazz" => return Some("acid jazz"),
        "jazz fusion" => return Some("jazz fusion"),
        "bebop" => return Some("bebop"),
        "swing" => return Some("swing"),
        "blues" => return Some("blues"),
        "delta blues" => return Some("delta blues"),
        "electric blues" => return Some("electric blues"),
        "folk" | "folk music" => return Some("folk"),
        "acoustic" | "acustico" => return Some("acoustic"),
        "singer songwriter" => return Some("singer-songwriter"),
        "cantautor" | "cancion de autor" => return Some("cantautor"),
        "trova" | "nueva trova" => return Some("trova"),
        "country" | "country music" => return Some("country"),
        "alt country" => return Some("alt-country"),
        "americana" => return Some("americana"),
        "bluegrass" => return Some("bluegrass"),
        "celtic" | "celta" => return Some("celtic"),
        "reggae" => return Some("reggae"),
        "dub" => return Some("dub"),
        "ska" => return Some("ska"),
        "ska punk" => return Some("ska punk"),
        "dancehall" => return Some("dancehall"),
        "rocksteady" => return Some("rocksteady"),
        "afrobeat" => return Some("afrobeat"),
        "afrobeats" => return Some("afrobeats"),
        "amapiano" => return Some("amapiano"),
        "highlife" => return Some("highlife"),
        "chanson" | "chanson francaise" | "french pop" => return Some("chanson"),
        "canzone" => return Some("canzone"),
        "schlager" => return Some("schlager"),
        "arabic pop" | "arabic" => return Some("arabic pop"),
        "rai" => return Some("raï"),
        "classical" | "musica clasica" | "classical music" => return Some("classical"),
        "baroque" => return Some("baroque"),
        "opera" => return Some("opera"),
        "orchestral" | "symphonic" => return Some("orchestral"),
        "soundtrack" | "ost" | "bso" => return Some("soundtrack"),
        "film score" | "score" => return Some("film score"),
        "video game" | "vgm" | "video game music" => return Some("video game"),
        "new age" => return Some("new age"),

        // Musical cultural scenes / languages (strictly musical adjectives, not corporate country codes)
        "japanese" | "japan" | "nihon" => return Some("japanese"),
        "korean" => return Some("korean"),
        "spanish" | "espanol" => return Some("spanish"),
        "latin" | "latino" => return Some("latin"),
        "british" => return Some("british"),
        "french" => return Some("french"),
        "italian" => return Some("italian"),
        "brazilian" | "brasil" => return Some("brazilian"),
        "mexican" => return Some("mexican"),
        "argentinian" | "argentine" => return Some("argentinian"),
        "colombian" => return Some("colombian"),
        "cuban" => return Some("cuban"),
        "jamaican" => return Some("jamaican"),
        "irish" => return Some("irish"),
        _ => {}
    }

    // Secondary compact lookup for spaceless hashtags (`#citypop`, `#rockenespanol`, `#numetal`, `#シティポップ`)
    match compact {
        "citypop" | "シティポップ" => Some("city pop"),
        "jpop" | "邦楽" => Some("j-pop"),
        "jrock" => Some("j-rock"),
        "kpop" | "케이팝" => Some("k-pop"),
        "cpop" => Some("c-pop"),
        "hiphop" => Some("hip hop"),
        "rnb" | "r&b" => Some("r&b"),
        "numetal" => Some("nu metal"),
        "britpop" => Some("britpop"),
        "synthpop" => Some("synthpop"),
        "electropop" => Some("electropop"),
        "dreampop" => Some("dream pop"),
        "indierock" => Some("indie rock"),
        "indiepop" => Some("indie pop"),
        "indiefolk" => Some("indie folk"),
        "altrock" | "alternativerock" => Some("alternative rock"),
        "classicrock" => Some("classic rock"),
        "hardrock" => Some("hard rock"),
        "softrock" => Some("soft rock"),
        "punkrock" => Some("punk rock"),
        "poppunk" => Some("pop punk"),
        "postpunk" => Some("post-punk"),
        "rockenespanol" | "rockespanol" => Some("rock en español"),
        "poplatino" | "latinpop" => Some("pop latino"),
        "rocklatino" | "latinrock" => Some("rock latino"),
        "nuevoflamenco" => Some("nuevo flamenco"),
        "rumbaflamenca" => Some("rumba flamenca"),
        "bossanova" => Some("bossa nova"),
        "lofi" => Some("lo-fi"),
        "lofihiphop" => Some("lo-fi hip hop"),
        "deephouse" => Some("deep house"),
        "drumandbass" | "dnb" => Some("drum and bass"),
        "triphop" => Some("trip hop"),
        "newwave" => Some("new wave"),
        "futurefunk" => Some("future funk"),
        "neosoul" => Some("neo-soul"),
        "italodisco" => Some("italo disco"),
        "heavymetal" => Some("heavy metal"),
        "thrashmetal" => Some("thrash metal"),
        "deathmetal" => Some("death metal"),
        "blackmetal" => Some("black metal"),
        "powermetal" => Some("power metal"),
        "smoothjazz" => Some("smooth jazz"),
        "jazzfusion" => Some("jazz fusion"),
        "latintrap" => Some("latin trap"),
        "traplatino" => Some("trap latino"),
        "corridostumbados" => Some("corridos tumbados"),
        "regionalmexicano" => Some("regional mexicano"),
        "singersongwriter" => Some("singer-songwriter"),
        "shibuyakei" => Some("shibuya-kei"),
        "visualkei" => Some("visual kei"),
        _ => None,
    }
}

fn normalize_tag_text(raw: &str) -> String {
    raw.trim()
        .trim_matches(|c: char| {
            matches!(
                c,
                '#' | '"'
                    | '\''
                    | '“'
                    | '”'
                    | '('
                    | ')'
                    | '['
                    | ']'
                    | ','
                    | '.'
                    | '!'
                    | '?'
                    | '|'
                    | '/'
                    | '-'
                    | '_'
                    | '・'
            )
        })
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn compact_alnum(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .map(fold_latin_char)
        .collect()
}

fn is_seed_self_tag(
    tag: &str,
    seed_artist_clean: &str,
    seed_title_clean: &str,
    seed_core_clean: &str,
    seed_artist_keys: &[String],
) -> bool {
    let tag_compact = compact_alnum(tag);
    if !seed_artist_clean.is_empty() {
        let artist_compact = compact_alnum(seed_artist_clean);
        if tag == seed_artist_clean
            || (tag.len() >= 4 && seed_artist_clean.contains(tag))
            || (seed_artist_clean.len() >= 4 && tag.contains(seed_artist_clean))
            || (tag_compact.len() >= 4
                && !artist_compact.is_empty()
                && (tag_compact == artist_compact
                    || artist_compact.contains(&tag_compact)
                    || (artist_compact.len() >= 4 && tag_compact.contains(&artist_compact))))
        {
            return true;
        }
    }
    if !seed_title_clean.is_empty() {
        let title_compact = compact_alnum(seed_title_clean);
        if tag == seed_title_clean
            || (tag.len() >= 5 && seed_title_clean.contains(tag))
            || (seed_title_clean.len() >= 5 && tag.contains(seed_title_clean))
            || (tag_compact.len() >= 5
                && !title_compact.is_empty()
                && (tag_compact == title_compact
                    || title_compact.contains(&tag_compact)
                    || (title_compact.len() >= 5 && tag_compact.contains(&title_compact))))
        {
            return true;
        }
    }
    if !seed_core_clean.is_empty() {
        let core_compact = compact_alnum(seed_core_clean);
        if tag == seed_core_clean
            || (seed_core_clean.len() >= 4 && tag.contains(seed_core_clean))
            || (tag_compact.len() >= 4
                && !core_compact.is_empty()
                && (tag_compact == core_compact
                    || core_compact.contains(&tag_compact)
                    || (core_compact.len() >= 4 && tag_compact.contains(&core_compact))))
        {
            return true;
        }
    }
    seed_artist_keys.iter().any(|k| {
        let kc = compact_alnum(k);
        (k.len() >= 4 && (tag == k || tag.contains(k.as_str()) || k.contains(tag)))
            || (kc.len() >= 4 && !tag_compact.is_empty() && (tag_compact == kc || tag_compact.contains(&kc)))
    })
}

fn tag_matches_text(haystack_lower: &str, tag_lower: &str) -> bool {
    let folded_hay = fold_latin_str(haystack_lower);
    let folded_tag = fold_latin_str(tag_lower);
    if contains_whole_phrase_min(&folded_hay, &folded_tag, 2) {
        return true;
    }
    let compact_tag: String = folded_tag
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .collect();
    if compact_tag.len() >= 4 && compact_tag != folded_tag && folded_hay.contains(&compact_tag) {
        return true;
    }
    false
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NonLatinScript {
    Japanese,
    Korean,
    Cyrillic,
}

fn detect_non_latin_script(title: &str, channel: &str) -> Option<NonLatinScript> {
    let mut jp = 0usize;
    let mut kr = 0usize;
    let mut cy = 0usize;
    for ch in title.chars().chain(channel.chars()) {
        let code = ch as u32;
        if (0x3040..=0x30FF).contains(&code) {
            jp += 2;
        } else if (0x4E00..=0x9FFF).contains(&code) {
            jp += 1;
        } else if (0xAC00..=0xD7AF).contains(&code) || (0x1100..=0x11FF).contains(&code) {
            kr += 2;
        } else if (0x0400..=0x04FF).contains(&code) {
            cy += 2;
        }
    }
    if jp >= 2 && jp >= kr && jp >= cy {
        Some(NonLatinScript::Japanese)
    } else if kr >= 2 && kr > jp && kr >= cy {
        Some(NonLatinScript::Korean)
    } else if cy >= 2 && cy > jp && cy > kr {
        Some(NonLatinScript::Cyrillic)
    } else {
        None
    }
}

fn artists_overlap_with_title(
    recent_keys: &[String],
    cand_keys: &[String],
    cand_title_lower: &str,
) -> bool {
    if artists_overlap(recent_keys, cand_keys) {
        return true;
    }
    // Catch fan-uploads & TV/radio cams whose channel is unrelated (e.g. "Fer", "IDOL RADIO UNIVERSE")
    // while explicitly naming the recent artist in the title (`Gabriela (version santos bravos)`, `[아돌라캠 4K] SANTOS BRAVOS`).
    recent_keys
        .iter()
        .any(|rk| rk.len() >= 5 && contains_whole_phrase(cand_title_lower, rk))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_hit(
        id: &str,
        title: &str,
        channel: &str,
        duration: Option<f64>,
        is_topic: bool,
        is_verified: bool,
        views: Option<u64>,
        from_mix: bool,
        from_sidebar: bool,
        mix_rank: usize,
    ) -> RelatedRawHit {
        RelatedRawHit {
            id: id.into(),
            title: title.into(),
            channel: channel.into(),
            duration,
            is_live: false,
            is_topic_channel: is_topic,
            is_verified_artist: is_verified,
            has_structured_artist: is_topic || is_verified,
            view_count: views,
            from_mix,
            from_sidebar,
            from_anchor_mix: false,
            from_peer_mix: false,
            mix_source_count: if from_mix { 1 } else { 0 },
            from_tag_search: false,
            mix_rank,
            detected_tags: Vec::new(),
            category: None,
        }
    }

    #[test]
    fn filters_non_music_junk_and_enforces_discover_quality_and_diversity() {
        let mix = vec![
            make_hit("seed0000000", "Seed Song", "BandA - Topic", Some(220.0), true, false, None, true, false, 0),
            make_hit("junk1111111", "BandA - Song REACTION & Review", "ReactorGuy", Some(300.0), false, false, Some(500_000), true, false, 1),
            make_hit("long1111111", "1 Hour Classic Rock Mix", "MixChannel", Some(3600.0), false, false, Some(2_000_000), true, false, 2),
            make_hit("good1111111", "Great Song One (Lyrics)", "BandB - Topic", Some(240.0), true, false, None, true, false, 3),
            make_hit("good2222222", "Another Song By BandB", "BandB - Topic", Some(215.0), true, false, None, true, false, 4),
            make_hit("good4444444", "BandA Second Song", "BandA - Topic", Some(230.0), true, false, None, true, false, 1),
            make_hit("good3333333", "Great Song Two", "BandC - Topic", Some(250.0), true, false, None, true, false, 5),
        ];

        // Seed is BandA: BandA cannot reappear until at least 2 tracks by other artists (BandB, BandC)
        let recent = vec!["BandA - Topic||Seed Song".to_string()];
        let res = DiscoverRanker::curate(
            "seed0000000",
            Some(220.0),
            &recent,
            &HashSet::new(),
            &[],
            mix,
            vec![],
            4,
            &DiscoverOptions::default(),
        );
        assert_eq!(res.len(), 4);
        assert_eq!(res[0].id, "good1111111"); // BandB
        assert_eq!(res[1].id, "good3333333"); // BandC
        assert_eq!(res[2].id, "good4444444"); // BandA allowed now (2 songs after seed BandA!)
        assert_eq!(res[3].id, "good2222222"); // BandB allowed now (2 songs after res[0] BandB!)
    }

    #[test]
    fn extracts_consensus_tags_stripping_seo_spam_and_seed_name() {
        let samples = vec![
            TagSample {
                channel: "CityPopArchive".into(),
                keywords: vec![
                    "music".into(),
                    "official".into(),
                    "lyrics".into(),
                    "Tatsuro Yamashita".into(),
                    "Ride on Time".into(),
                    "city pop".into(),
                    "japanese".into(),
                    "80s".into(),
                    "funk".into(),
                ],
            },
            TagSample {
                channel: "TokyoVinyl80s".into(),
                keywords: vec![
                    "music".into(),
                    "hd".into(),
                    "audio".into(),
                    "citypop".into(),
                    "80s".into(),
                    "japanese".into(),
                    "rare one channel tag".into(),
                ],
            },
            TagSample {
                channel: "RetroGroove".into(),
                keywords: vec![
                    "music".into(),
                    "viral".into(),
                    "tiktok".into(),
                    "City Pop".into(),
                    "80s".into(),
                    "funk".into(),
                ],
            },
        ];

        let tags = DiscoverRanker::extract_consensus_tags(
            "Tatsuro Yamashita - Ride on Time",
            "Tatsuro Yamashita - Topic",
            &samples,
            4,
        );
        assert!(tags.contains(&"city pop".to_string()), "got {:?}", tags);
        assert!(tags.contains(&"80s".to_string()), "got {:?}", tags);
        assert!(tags.contains(&"japanese".to_string()), "got {:?}", tags);
        assert!(!tags.iter().any(|t| t == "music" || t == "official" || t == "viral" || t.contains("tatsuro")));

        // Spaceless hashtag of the seed song itself (e.g. #lavidaesunratico) must also be stripped
        let juanes_samples = vec![
            TagSample {
                channel: "Juanes".into(),
                keywords: vec!["lavidaesunratico".into(), "pop latino".into(), "rock en español".into()],
            },
            TagSample {
                channel: "LatinMix".into(),
                keywords: vec!["lavidaesunratico".into(), "pop latino".into(), "rock en español".into()],
            },
        ];
        let juanes_tags = DiscoverRanker::extract_consensus_tags(
            "Juanes - La Vida Es Un Ratico",
            "Juanes",
            &juanes_samples,
            4,
        );
        assert!(!juanes_tags.iter().any(|t| t == "lavidaesunratico"), "got {:?}", juanes_tags);
        assert!(juanes_tags.contains(&"pop latino".to_string()), "got {:?}", juanes_tags);
    }

    #[test]
    fn strict_mode_prevents_viral_western_drift_and_applies_soft_tag_and_skip_signals() {
        let mut citypop_anchor = make_hit(
            "jp111111111",
            "Mariya Takeuchi - Plastic Love",
            "CityPopVinyl",
            Some(295.0),
            false,
            false,
            Some(320_000),
            true,
            false,
            2,
        );
        citypop_anchor.from_anchor_mix = true;

        let mut citypop_topic = make_hit(
            "jp222222222",
            "Anri - Last Summer Whisper",
            "Anri - Topic",
            Some(301.0),
            true,
            false,
            None,
            true,
            false,
            4,
        );
        citypop_topic.from_anchor_mix = true;

        let mut skipped_artist_hit = make_hit(
            "jp333333333",
            "Miki Matsubara - Stay With Me (City Pop 80s)",
            "Miki Matsubara - Topic",
            Some(312.0),
            true,
            false,
            Some(2_000_000),
            true,
            false,
            1,
        );
        skipped_artist_hit.from_anchor_mix = true;

        let western_sidebar = make_hit(
            "us999999999",
            "Eric Carmen - Hungry Eyes (Official HD Video)",
            "Eric Carmen",
            Some(246.0),
            true,
            true,
            Some(120_000_000),
            false,
            true,
            999,
        );

        let tags = vec!["city pop".to_string(), "80s".to_string(), "japanese".to_string()];
        let avoid = vec!["Miki Matsubara - Topic||Stay With Me".to_string()];
        let opts = DiscoverOptions {
            strict_mode: true,
            tags: &tags,
            manual_tags: &[],
            avoid_artists: &avoid,
            seed_title: Some("山下達郎 - Ride On Time"),
            seed_artist: Some("Tatsuro Yamashita"),
        };

        let res = DiscoverRanker::curate(
            "seed0000000",
            Some(260.0),
            &[],
            &HashSet::new(),
            &[],
            vec![citypop_anchor, citypop_topic, skipped_artist_hit],
            vec![western_sidebar],
            4,
            &opts,
        );

        // In Strict mode, unrelated sidebar-only viral hits (e.g. Hungry Eyes, regional trending pop)
        // must NOT enter the pool at all when Mix/Tag candidates exist!
        assert_eq!(res.len(), 3);
        assert!(!res.iter().any(|r| r.id == "us999999999"));
        assert!(res[0].id == "jp222222222" || res[0].id == "jp111111111");
        assert!(res[1].id == "jp222222222" || res[1].id == "jp111111111");
        // Skipped artist must be pushed behind unskipped anchor tracks
        assert_eq!(res[2].id, "jp333333333");

        // Verify short tags like "80s" match properly and Japanese bracketed titles overlap for cooldown
        assert!(tag_matches_text("tatsuro yamashita ride on time 80s", "80s"));
        let k_jp1 = extract_artist_keys("山下達郎 Tatsuro Yamashita", "山下達郎 「SPARKLE」 Music Video (2023)");
        let k_jp2 = extract_artist_keys("レトロポップ", "山下達郎 【GET BACK IN LOVE】");
        let k_jp3 = extract_artist_keys("Kenny.T - City Pop Track", "あまく危険な香り - 山下達郎");
        assert!(artists_overlap(&k_jp1, &k_jp2));
        assert!(artists_overlap(&k_jp1, &k_jp3));
    }

    #[test]
    fn catches_mv_visualizer_and_collab_duplicate_versions() {
        assert!(DiscoverRanker::are_duplicate_titles(
            "SANTOS BRAVOS \"0%\" DEBUT VISUALIZER",
            "SANTOS BRAVOS “0%” Official MV"
        ));
        assert!(DiscoverRanker::are_duplicate_titles(
            "SANTOS BRAVOS - ORIGAMI",
            "SANTOS BRAVOS x &TEAM - “ORIGAMI” OFFICIAL MV"
        ));
        // Distinct songs by the same artist MUST NOT be treated as duplicates
        assert!(!DiscoverRanker::are_duplicate_titles(
            "SANTOS BRAVOS - ORIGAMI",
            "SANTOS BRAVOS - \"MHM\""
        ));
        assert!(!DiscoverRanker::are_duplicate_titles(
            "SANTOS BRAVOS \"0%\" DEBUT VISUALIZER",
            "SANTOS BRAVOS - \"MHM\""
        ));
        // Collaborator channel "HYBE LABELS y SANTOS BRAVOS" overlaps with title artist "SANTOS BRAVOS - ORIGAMI"
        let k1 = extract_artist_keys(
            "HYBE LABELS y SANTOS BRAVOS",
            "SANTOS BRAVOS \"0%\" DEBUT VISUALIZER",
        );
        let k2 = extract_artist_keys("Amanecer", "SANTOS BRAVOS - ORIGAMI");
        assert!(artists_overlap(&k1, &k2));

        // Bracketed fan upload `[SANTOS BRAVOS]` overlaps with multi-script TV upload, fan version, and radio cam
        let k_br = extract_artist_keys(
            "dazzl1t",
            "[SANTOS BRAVOS] 'Ella es el Hechizo (From HEXED)' (Color Coded)",
        );
        let k_tv = extract_artist_keys(
            "KBS WORLD TV",
            "SANTOS BRAVOS サントスブラボス 산토스브라보스 - VELOCIDAD",
        );
        assert!(artists_overlap(&k_br, &k_tv));
        assert!(artists_overlap_with_title(
            &k_br,
            &extract_artist_keys("Fer", "Gabriela (version santos bravos)"),
            "gabriela (version santos bravos)"
        ));
        assert!(artists_overlap_with_title(
            &k_br,
            &extract_artist_keys(
                "IDOL RADIO UNIVERSE",
                "[아돌라캠 4K] ✨최초공개✨ SANTOS BRAVOS (산토스 브라보)"
            ),
            "[아돌라캠 4k] ✨최초공개✨ santos bravos (산토스 브라보)"
        ));

        // Two distinct artists under the same mega-label ("HYBE LABELS y SANTOS BRAVOS" vs "HYBE LABELS y CORTIS") MUST NOT collide
        let k_cortis = extract_artist_keys(
            "HYBE LABELS y CORTIS",
            "CORTIS (코르티스) 'REDRED' Conceptual Performance Film",
        );
        assert!(!artists_overlap(&k1, &k_cortis));
    }

    #[test]
    fn filters_multilingual_seo_junk_tags_while_preserving_real_genres() {
        let samples = vec![
            TagSample {
                channel: "ChannelJP1".to_string(),
                keywords: vec![
                    "高音質".to_string(),
                    "歌詞".to_string(),
                    "音楽".to_string(),
                    "city pop".to_string(),
                    "80s".to_string(),
                    "clip officiel".to_string(),
                    "musikvideo".to_string(),
                    "testo".to_string(),
                    "가사".to_string(),
                    "完整版".to_string(),
                    "गाना".to_string(),
                    "فيديو كليب".to_string(),
                    "clipe oficial".to_string(),
                ],
            },
            TagSample {
                channel: "ChannelJP2".to_string(),
                keywords: vec![
                    "高音質".to_string(),
                    "歌詞".to_string(),
                    "音楽".to_string(),
                    "city pop".to_string(),
                    "80s".to_string(),
                    "clip officiel".to_string(),
                    "musikvideo".to_string(),
                    "testo".to_string(),
                    "가사".to_string(),
                    "完整版".to_string(),
                    "गाना".to_string(),
                    "فيديو كليب".to_string(),
                    "clipe oficial".to_string(),
                ],
            },
        ];

        let tags = DiscoverRanker::extract_consensus_tags(
            "Tatsuro Yamashita - Sparkle",
            "Tatsuro Yamashita",
            &samples,
            5,
        );
        assert_eq!(tags, vec!["80s".to_string(), "city pop".to_string()]);

        // Real genre/regional tags must NEVER be blocked by the SEO dictionary
        for real_genre in [
            "jpop",
            "kpop",
            "cpop",
            "bollywood",
            "chanson",
            "bossa nova",
            "city pop",
            "arabic pop",
            "anime",
            "japan",
        ] {
            assert!(
                !DiscoverRanker::is_seo_junk_tag(real_genre),
                "genre tag `{}` must not be treated as SEO junk",
                real_genre
            );
        }
    }

    #[test]
    fn deduplicates_reversed_lirik_titles_blocks_talk_shows_and_karaoke_without_blocking_lyrics() {
        // Reversed title order with foreign lyrics marker ("Lirik") must match as duplicate
        assert!(DiscoverRanker::are_duplicate_titles(
            "Stand By Me (Lirik) - Oasis",
            "Oasis - Stand By Me"
        ));
        // Subset containment catches radio/acoustic session duplicates of the same track
        assert!(DiscoverRanker::are_duplicate_titles(
            "Noel Gallagher - Wonderwall",
            "Noel Gallagher “Wonderwall” Live on the Stern Show (1997)"
        ));
        // Whole-word comparison NEVER confuses anagrams ("amor" vs "roma") or distinct songs by same artist
        assert!(!DiscoverRanker::are_duplicate_titles(
            "Artista - Amor",
            "Artista - Roma"
        ));
        assert!(!DiscoverRanker::are_duplicate_titles(
            "Oasis - Stand By Me",
            "Oasis - Don't Go Away"
        ));
        // Lyrics / Letra / Lirik titles MUST NOT be rejected as junk (great for avoiding MVs!)
        assert!(!DiscoverRanker::is_non_music_junk_title(
            "Oasis - Stand By Me (Letra)",
            false
        ));
        assert!(!DiscoverRanker::is_non_music_junk_title(
            "Stand By Me (Lirik) - Oasis",
            false
        ));
        // Spoken talk-shows and karaoke channels/titles ARE rejected
        assert!(DiscoverRanker::is_non_music_junk_title(
            "Noel Gallagher “Wonderwall” Live on the Stern Show (1997)",
            false
        ));
        assert!(DiscoverRanker::is_non_music_junk_channel("The Howard Stern Show"));
        assert!(DiscoverRanker::is_non_music_junk_channel("Sing King Karaoke"));
        // Medleys / mashups blocked
        assert!(DiscoverRanker::is_non_music_junk_title(
            "Brit Pop - 4 Songs in 4 Minutes | Parklife, Wonderwall",
            false
        ));
        // Artist + Title dedup catches "Oasis - Wonderwall" vs official "Wonderwall (Remastered)" by channel "Oasis"
        assert!(DiscoverRanker::are_duplicate_titles(
            &compose_dedup_label("Oasis - Wonderwall", "MAYELEVRSE"),
            &compose_dedup_label("Wonderwall (Remastered)", "Oasis")
        ));
        // While distinct artists sharing a 1-word song title ("Time") are NEVER confused!
        assert!(!DiscoverRanker::are_duplicate_titles(
            &compose_dedup_label("Time", "Pink Floyd - Topic"),
            &compose_dedup_label("Time", "Hans Zimmer - Topic")
        ));
    }

    #[test]
    fn canonical_taxonomy_blocks_labels_acronyms_and_artists_while_keeping_real_genres() {
        let samples = vec![
            TagSample {
                channel: "SonyMusicSpain".into(),
                keywords: vec![
                    "sony music europe".into(),
                    "universal music spain".into(),
                    "s.l.".into(),
                    "id".into(),
                    "fnp".into(),
                    "air".into(),
                    "camarón".into(),
                    "paco de lucía".into(),
                    "tomatito".into(),
                    "カマロンデライスラ".into(),
                    "カマロン・デ・ラ・イスラ".into(),
                    "flamenco".into(),
                    "rumba flamenca".into(),
                ],
            },
            TagSample {
                channel: "FlamencoArchivo".into(),
                keywords: vec![
                    "sony music europe".into(),
                    "id".into(),
                    "camarón".into(),
                    "tomatito".into(),
                    "Flamenco".into(),
                    "Rumba Flamenca".into(),
                    "nuevo flamenco".into(),
                ],
            },
        ];

        let tags = DiscoverRanker::extract_consensus_tags(
            "Camaron de la isla y Paco de Lucia   Como El Agua",
            "Djoulou Ram",
            &samples,
            5,
        );
        assert!(tags.contains(&"flamenco".to_string()), "got {:?}", tags);
        assert!(tags.contains(&"rumba flamenca".to_string()), "got {:?}", tags);
        assert!(!tags.iter().any(|t| {
            t.contains("sony")
                || t.contains("universal")
                || t == "id"
                || t == "s.l"
                || t == "fnp"
                || t == "air"
                || t.contains("camar")
                || t.contains("tomatito")
                || t.contains("paco")
                || t.contains("カマロン")
        }));
    }

    #[test]
    fn strict_mode_rejects_off_genre_peer_drift_demotes_en_directo_and_enforces_accentless_cooldown() {
        let mut drifted_reggaeton = make_hit(
            "reg99999999",
            "Super Viral Hit",
            "UrbanStar - Topic",
            Some(200.0),
            true,
            true,
            Some(120_000_000),
            true,
            false,
            0,
        );
        drifted_reggaeton.from_peer_mix = true;
        drifted_reggaeton.detected_tags = vec!["reggaeton".to_string(), "urbano latino".to_string()];

        let mut flamenco_hit = make_hit(
            "fla11111111",
            "Ay Que Dolor",
            "Los Chunguitos - Topic",
            Some(247.0),
            true,
            false,
            Some(18_000_000),
            true,
            false,
            3,
        );
        flamenco_hit.from_peer_mix = true;
        flamenco_hit.detected_tags = vec!["rumba flamenca".to_string(), "flamenco".to_string()];

        let mut same_artist_live = make_hit(
            "cam22222222",
            "Soy Gitano (En Directo En El Festival De Jazz De Montreux / 1991)",
            "Camarón de la Isla",
            Some(340.0),
            false,
            true,
            Some(5_000_000),
            true,
            false,
            1,
        );
        same_artist_live.from_anchor_mix = true;
        same_artist_live.detected_tags = vec!["flamenco".to_string()];

        let tags = vec!["flamenco".to_string()];
        let opts = DiscoverOptions {
            strict_mode: true,
            tags: &tags,
            manual_tags: &[],
            avoid_artists: &[],
            seed_title: Some("Camaron de la isla y Paco de Lucia   Como El Agua"),
            seed_artist: Some("Djoulou Ram"),
        };

        let recent = vec!["Djoulou Ram||Camaron de la isla y Paco de Lucia   Como El Agua".to_string()];
        let res = DiscoverRanker::curate(
            "seed0000000",
            Some(222.0),
            &recent,
            &HashSet::new(),
            &[],
            vec![drifted_reggaeton, flamenco_hit, same_artist_live],
            vec![],
            4,
            &opts,
        );

        // Off-genre 2-hop reggaeton hit must be rejected completely in Strict mode!
        assert!(!res.iter().any(|r| r.id == "reg99999999"), "got {:?}", res);
        // Studio on-genre hit by another artist must rank #1 ahead of same-artist live recording
        assert_eq!(res[0].id, "fla11111111");
    }

    #[test]
    fn consensus_never_pads_with_single_video_noise_and_rejects_club_remixes_and_title_false_positives() {
        // Only "flamenco" has >= 2-channel consensus; single-channel "r&b" and "folk" must NOT leak!
        let noisy_samples = vec![
            TagSample {
                channel: "Flamenco1".into(),
                keywords: vec!["flamenco".into(), "r&b".into()],
            },
            TagSample {
                channel: "Flamenco2".into(),
                keywords: vec!["flamenco".into(), "folk".into()],
            },
        ];
        let tags = DiscoverRanker::extract_consensus_tags(
            "Camaron de la isla y Paco de Lucia Como El Agua",
            "Djoulou Ram",
            &noisy_samples,
            5,
        );
        assert_eq!(tags, vec!["flamenco".to_string()]);

        // "Beyoncé - FLAMENCO" (tag_search, verified, 20M views, r&b/pop tags) and
        // "ROCIO JURADO (FLAMENCO TECH HOUSE)" must NEVER hijack real Mix tracks!
        let mut beyonce = make_hit(
            "bey11111111",
            "Beyoncé - FLAMENCO",
            "Beyoncé",
            Some(113.0),
            false,
            true,
            Some(20_000_000),
            false,
            false,
            15,
        );
        beyonce.from_tag_search = true;
        beyonce.detected_tags = vec!["r&b".to_string(), "pop".to_string()];

        let mut tech_house = make_hit(
            "thh22222222",
            "COMO UNA OLA - ROCIO JURADO (FLAMENCO TECH HOUSE)",
            "youmusic",
            Some(257.0),
            false,
            false,
            Some(500_000),
            false,
            false,
            16,
        );
        tech_house.from_tag_search = true;

        let mut real_flamenco = make_hit(
            "jm333333333",
            "Del amanecer",
            "José Mercé",
            Some(259.0),
            false,
            false,
            Some(4_000_000),
            true,
            false,
            3,
        );
        real_flamenco.from_anchor_mix = true;
        real_flamenco.from_peer_mix = true;
        real_flamenco.mix_source_count = 2;

        let opts = DiscoverOptions {
            strict_mode: true,
            tags: &tags,
            manual_tags: &[],
            avoid_artists: &[],
            seed_title: Some("Camaron de la isla y Paco de Lucia Como El Agua"),
            seed_artist: Some("Djoulou Ram"),
        };

        let res = DiscoverRanker::curate(
            "seed0000000",
            Some(222.0),
            &[],
            &HashSet::new(),
            &[],
            vec![beyonce, tech_house, real_flamenco],
            vec![],
            4,
            &opts,
        );
        assert_eq!(res.len(), 1, "got {:?}", res);
        assert_eq!(res[0].id, "jm333333333");
    }

    #[test]
    fn composes_focused_3_tag_station_profile_with_anti_dilution() {
        // Weighted votes across seed (weight 2) + neighbors #2 and #3 (weight 1 each)
        // Umbrella tags ("pop", "latin") must be suppressed when specific genres exist!
        let votes = vec![
            ("flamenco".to_string(), 2),
            ("nuevo flamenco".to_string(), 2),
            ("pop".to_string(), 2),
            ("flamenco".to_string(), 1),
            ("rumba flamenca".to_string(), 1),
            ("latin".to_string(), 1),
        ];
        let composed = DiscoverRanker::compose_station_tags(&votes, Some("80s"), 3);
        assert_eq!(composed.len(), 3, "got {:?}", composed);
        assert_eq!(composed[0], "flamenco");
        assert!(composed.contains(&"nuevo flamenco".to_string()));
        assert_eq!(composed[2], "80s");
        assert!(!composed.iter().any(|t| t == "pop" || t == "latin"));

        // When ONLY an umbrella genre exists (e.g. mainstream pop artist), keep it!
        let pop_only = vec![("pop".to_string(), 2)];
        assert_eq!(
            DiscoverRanker::compose_station_tags(&pop_only, Some("2010s"), 3),
            vec!["pop".to_string(), "2010s".to_string()]
        );

        // Laura Pausini case: Wikidata gave only umbrellas ("pop", "rock"), while iTunes gave
        // specific "pop latino" + "2000s" -> anti-dilution drops "pop" and "rock"!
        let pausini_votes = vec![
            ("pop".to_string(), 4),
            ("rock".to_string(), 3),
            ("pop latino".to_string(), 3),
        ];
        assert_eq!(
            DiscoverRanker::compose_station_tags(&pausini_votes, Some("2000s"), 3),
            vec!["pop latino".to_string(), "2000s".to_string()]
        );

        // 4-digit years normalize cleanly to decades
        assert_eq!(DiscoverRanker::canonicalize_musical_tag("1984"), Some("80s"));
        assert_eq!(DiscoverRanker::canonicalize_musical_tag("2000"), Some("2000s"));

        // Sharing ONLY a decade ("80s") must NEVER disable genre-clash rejection for an off-genre 2-hop hit!
        let mut pop_80s = make_hit(
            "pop80000000",
            "80s Pop Track",
            "PopStar - Topic",
            Some(220.0),
            true,
            true,
            Some(50_000_000),
            true,
            false,
            0,
        );
        pop_80s.from_peer_mix = true;
        pop_80s.detected_tags = vec!["pop".to_string(), "80s".to_string()];

        let mut flamenco_80s = make_hit(
            "fla80000000",
            "Classic Flamenco",
            "FlamencoStar - Topic",
            Some(230.0),
            true,
            false,
            Some(2_000_000),
            true,
            false,
            2,
        );
        flamenco_80s.from_peer_mix = true;
        flamenco_80s.detected_tags = vec!["flamenco".to_string(), "80s".to_string()];

        let fl_tags = vec!["flamenco".to_string(), "80s".to_string()];
        let opts = DiscoverOptions {
            strict_mode: true,
            tags: &fl_tags,
            manual_tags: &[],
            avoid_artists: &[],
            seed_title: Some("Como El Agua"),
            seed_artist: Some("Camarón de la Isla"),
        };
        let res = DiscoverRanker::curate(
            "seed0000000",
            Some(222.0),
            &[],
            &HashSet::new(),
            &[],
            vec![pop_80s, flamenco_80s],
            vec![],
            4,
            &opts,
        );
        assert_eq!(res.len(), 1, "got {:?}", res);
        assert_eq!(res[0].id, "fla80000000");
    }

    #[test]
    fn multi_source_consensus_matrix_surfaces_balada_and_pop_latino_over_single_source_rock() {
        let votes = vec![
            // Seed #0: Laura Pausini - Entre Tú Y Mil Mares
            TagVote { tag: "pop".into(), source: TagSource::Wikidata, track_idx: 0, base_weight: 3 },
            TagVote { tag: "rock".into(), source: TagSource::Wikidata, track_idx: 0, base_weight: 3 },
            TagVote { tag: "pop latino".into(), source: TagSource::Itunes, track_idx: 0, base_weight: 2 },
            TagVote { tag: "2000s".into(), source: TagSource::Itunes, track_idx: 0, base_weight: 2 },
            TagVote { tag: "balada".into(), source: TagSource::Youtube, track_idx: 0, base_weight: 2 },
            TagVote { tag: "pop latino".into(), source: TagSource::Youtube, track_idx: 0, base_weight: 2 },
            TagVote { tag: "sony music europe".into(), source: TagSource::Youtube, track_idx: 0, base_weight: 2 },
            // Neighbor #1: Chayanne
            TagVote { tag: "pop".into(), source: TagSource::Wikidata, track_idx: 1, base_weight: 2 },
            TagVote { tag: "pop latino".into(), source: TagSource::Itunes, track_idx: 1, base_weight: 1 },
            TagVote { tag: "balada romantica".into(), source: TagSource::Youtube, track_idx: 1, base_weight: 2 },
            TagVote { tag: "r&b".into(), source: TagSource::Youtube, track_idx: 1, base_weight: 2 }, // 1-video YT noise!
            // Neighbor #2: Cristian Castro - Por Amarte Así
            TagVote { tag: "pop latino".into(), source: TagSource::Wikidata, track_idx: 2, base_weight: 2 },
            TagVote { tag: "pop latino".into(), source: TagSource::Itunes, track_idx: 2, base_weight: 1 },
            TagVote { tag: "2000s".into(), source: TagSource::Itunes, track_idx: 2, base_weight: 1 },
            TagVote { tag: "balada".into(), source: TagSource::Youtube, track_idx: 2, base_weight: 2 },
        ];

        let tags = DiscoverRanker::compose_consensus_station_tags(&votes, 3);
        assert_eq!(
            tags,
            vec!["pop latino".to_string(), "balada".to_string(), "2000s".to_string()]
        );

        // Single outlier neighbor (Ellie Goulding: synthpop, electropop, indie pop) must NEVER
        // hijack Laura Pausini (pop latino, 2000s) + Chayanne (pop)!
        let outlier_votes = vec![
            TagVote { tag: "pop".into(), source: TagSource::Wikidata, track_idx: 0, base_weight: 3 },
            TagVote { tag: "rock".into(), source: TagSource::Wikidata, track_idx: 0, base_weight: 3 },
            TagVote { tag: "pop latino".into(), source: TagSource::Itunes, track_idx: 0, base_weight: 2 },
            TagVote { tag: "2000s".into(), source: TagSource::Itunes, track_idx: 0, base_weight: 2 },
            TagVote { tag: "synthpop".into(), source: TagSource::Wikidata, track_idx: 1, base_weight: 2 },
            TagVote { tag: "electropop".into(), source: TagSource::Wikidata, track_idx: 1, base_weight: 2 },
            TagVote { tag: "indie pop".into(), source: TagSource::Wikidata, track_idx: 1, base_weight: 2 },
            TagVote { tag: "soundtrack".into(), source: TagSource::Itunes, track_idx: 1, base_weight: 1 },
            TagVote { tag: "pop".into(), source: TagSource::Wikidata, track_idx: 2, base_weight: 2 },
        ];
        let clean = DiscoverRanker::compose_consensus_station_tags(&outlier_votes, 3);
        assert_eq!(clean, vec!["pop latino".to_string(), "2000s".to_string()]);

        // Seed-only 4-source consensus for Linkin Park: unordered Wikidata P136 includes "hip hop",
        // but MusicBrainz community ranking confirms "nu metal" + "rap rock" -> zero "hip hop"!
        let lp_seed_votes = vec![
            TagVote { tag: "hip hop".into(), source: TagSource::Wikidata, track_idx: 0, base_weight: 3 },
            TagVote { tag: "alternative metal".into(), source: TagSource::Wikidata, track_idx: 0, base_weight: 3 },
            TagVote { tag: "nu metal".into(), source: TagSource::Wikidata, track_idx: 0, base_weight: 3 },
            TagVote { tag: "alternative rock".into(), source: TagSource::Wikidata, track_idx: 0, base_weight: 3 },
            TagVote { tag: "rap rock".into(), source: TagSource::Wikidata, track_idx: 0, base_weight: 3 },
            TagVote { tag: "hard rock".into(), source: TagSource::Itunes, track_idx: 0, base_weight: 3 },
            TagVote { tag: "2000s".into(), source: TagSource::Itunes, track_idx: 0, base_weight: 3 },
            TagVote { tag: "nu metal".into(), source: TagSource::MusicBrainz, track_idx: 0, base_weight: 3 },
            TagVote { tag: "rock".into(), source: TagSource::MusicBrainz, track_idx: 0, base_weight: 3 },
            TagVote { tag: "rap rock".into(), source: TagSource::MusicBrainz, track_idx: 0, base_weight: 2 },
            TagVote { tag: "alternative rock".into(), source: TagSource::MusicBrainz, track_idx: 0, base_weight: 1 },
        ];
        let lp_tags = DiscoverRanker::compose_consensus_station_tags(&lp_seed_votes, 3);
        assert_eq!(
            lp_tags,
            vec!["nu metal".to_string(), "rap rock".to_string(), "2000s".to_string()]
        );
    }

    #[test]
    fn primary_tag_and_flat_hit_floor_rank_nu_metal_above_billion_view_mainstream_alt_rock() {
        let mut coldplay = make_hit(
            "cld11111111",
            "Paradise",
            "Coldplay",
            Some(278.0),
            false,
            true,
            Some(1_800_000_000),
            true,
            false,
            0,
        );
        coldplay.from_anchor_mix = true;
        coldplay.detected_tags = vec!["alternative rock".into(), "pop".into()];

        let mut korn = make_hit(
            "krn22222222",
            "Freak on a Leash",
            "Korn",
            Some(255.0),
            true,
            true,
            Some(5_000_000),
            true,
            false,
            3,
        );
        korn.from_anchor_mix = true;
        korn.detected_tags = vec!["nu metal".into(), "alternative metal".into()];

        let tags = vec![
            "nu metal".to_string(),
            "alternative rock".to_string(),
            "2000s".to_string(),
        ];
        let opts = DiscoverOptions {
            strict_mode: true,
            tags: &tags,
            manual_tags: &[],
            avoid_artists: &[],
            seed_title: Some("Linkin Park - Numb"),
            seed_artist: Some("Linkin Park"),
        };

        let res = DiscoverRanker::curate(
            "seed0000000",
            Some(186.0),
            &[],
            &HashSet::new(),
            &[],
            vec![coldplay, korn],
            vec![],
            4,
            &opts,
        );
        assert_eq!(res.len(), 2);
        assert_eq!(res[0].id, "krn22222222");
        assert!(res[0].matches_primary_tag);
        assert!(!res[1].matches_primary_tag);

        // Verified Tag #1 `tag_search` hit (`Slipknot` -> `nu metal`) must beat an off-tag
        // anchor Mix track (`Bon Jovi` -> `rock/glam metal`), while an unverified `tag_search`
        // upload (`detected_tags = []`) must be blocked by the auto-tag safety gate!
        let mut bon_jovi = make_hit(
            "bjv11111111",
            "It's My Life",
            "Bon Jovi",
            Some(224.0),
            false,
            true,
            Some(1_600_000_000),
            true,
            false,
            1,
        );
        bon_jovi.from_anchor_mix = true;
        bon_jovi.detected_tags = vec!["rock".into(), "glam metal".into(), "hard rock".into()];

        let mut slipknot_search = make_hit(
            "slp22222222",
            "Slipknot - Duality",
            "Slipknot",
            Some(214.0),
            false,
            true,
            Some(400_000_000),
            false,
            false,
            15,
        );
        slipknot_search.from_tag_search = true;
        slipknot_search.detected_tags = vec!["nu metal".into(), "alternative metal".into()];

        let mut unverified_search = make_hit(
            "unk33333333",
            "NU METAL 2000s RANDOM UPLOAD",
            "RandomChannel",
            Some(210.0),
            false,
            false,
            Some(500_000),
            false,
            false,
            15,
        );
        unverified_search.from_tag_search = true;

        let res2 = DiscoverRanker::curate(
            "seed0000000",
            Some(186.0),
            &[],
            &HashSet::new(),
            &[],
            vec![bon_jovi, slipknot_search, unverified_search],
            vec![],
            4,
            &opts,
        );
        assert_eq!(res2.len(), 2, "unverified tag_search upload must be filtered out: {:?}", res2);
        assert_eq!(res2[0].id, "slp22222222");
        assert!(res2[0].matches_primary_tag);
        assert_eq!(res2[1].id, "bjv11111111");
    }

    #[test]
    fn alt_version_marker_detects_non_studio_and_respects_clean_whitelist() {
        // Must detect acoustic, live, solo-cut, remix, unplugged (with or without diacritics)
        assert!(DiscoverRanker::has_alt_version_marker(
            "El mismo aire (Acústico 2022)"
        ));
        assert!(DiscoverRanker::has_alt_version_marker(
            "Sin miedo a nada (sólo Alex)"
        ));
        assert!(DiscoverRanker::has_alt_version_marker(
            "Numb (Live in Texas)"
        ));
        assert!(DiscoverRanker::has_alt_version_marker(
            "La Flaca - En Vivo"
        ));
        assert!(DiscoverRanker::has_alt_version_marker(
            "Despacito [Remix]"
        ));
        assert!(DiscoverRanker::has_alt_version_marker(
            "Everlong - Acoustic"
        ));
        assert!(DiscoverRanker::has_alt_version_marker(
            "Creep (MTV Unplugged)"
        ));
        assert!(DiscoverRanker::has_alt_version_marker(
            "Nothing Else Matters (Official Live Video)"
        ));

        // Must NEVER flag clean studio releases or regular song titles
        assert!(!DiscoverRanker::has_alt_version_marker(
            "Master of Puppets (Remastered)"
        ));
        assert!(!DiscoverRanker::has_alt_version_marker(
            "Nothing Else Matters (Official Music Video)"
        ));
        assert!(!DiscoverRanker::has_alt_version_marker(
            "The Reason (Official Audio)"
        ));
        assert!(!DiscoverRanker::has_alt_version_marker(
            "Amores Extraños (Radio Edit)"
        ));
        assert!(!DiscoverRanker::has_alt_version_marker(
            "Oasis - Live Forever"
        ));
        assert!(!DiscoverRanker::has_alt_version_marker(
            "Canción (Solo tú)"
        ));
        assert!(!DiscoverRanker::has_alt_version_marker(
            "Aunque no te pueda ver"
        ));
    }
}
