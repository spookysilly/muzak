//! Matching "artist + title" requests against YouTube Music search results.
//!
//! The scoring half of this module is pure and offline-testable: it parses
//! titles (stripping remaster/official-video noise, pulling out featured
//! artists and version markers such as "live" or "slowed"), compares artist
//! credit sets, and grades each candidate as `exact`, `version`, `weak` or
//! `none`. The resolver half runs a small, bounded search strategy against a
//! [`TrackSource`] (the InnerTube client in production, fixtures in tests).

use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde::{Deserialize, Serialize};

use crate::artist_match::{
    artist_match_keys, normalize_text, split_artist_credits, split_bracketed_groups_tagged,
};
use crate::innertube::InnerTubeClient;
use crate::models::{BrowseKind, BrowseSummary, SearchFilter, Track};

// ---------------------------------------------------------------------------
// Public types
// ---------------------------------------------------------------------------

/// What the caller asked for. Either structured (`artist` and/or `title`) or
/// free text (`query` only). `album` is a tie-breaker only.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    /// Accept live/remix/edit/cover/... versions without demoting them.
    #[serde(default)]
    pub allow_versions: bool,
}

impl TrackRequest {
    pub fn from_query(query: impl Into<String>) -> Self {
        Self {
            query: Some(query.into()),
            ..Default::default()
        }
    }

    pub fn from_artist_title(artist: impl Into<String>, title: impl Into<String>) -> Self {
        Self {
            artist: Some(artist.into()),
            title: Some(title.into()),
            ..Default::default()
        }
    }

    fn artist_str(&self) -> Option<&str> {
        non_empty(self.artist.as_deref())
    }

    fn title_str(&self) -> Option<&str> {
        non_empty(self.title.as_deref())
    }

    fn query_str(&self) -> Option<&str> {
        non_empty(self.query.as_deref())
    }

    /// True when `artist` or `title` is set (`query` is then ignored for
    /// matching, except as a source of requested version words).
    pub fn is_structured(&self) -> bool {
        self.artist_str().is_some() || self.title_str().is_some()
    }

    /// The text used for the primary songs search.
    pub fn search_text(&self) -> String {
        if self.is_structured() {
            [self.artist_str(), self.title_str()]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" ")
        } else {
            self.query_str().unwrap_or_default().to_string()
        }
    }

    pub fn is_empty(&self) -> bool {
        !self.is_structured() && self.query_str().is_none()
    }

    /// With `artist` set but no `title`, the `query` is the title.
    pub fn normalized(&self) -> Self {
        let mut out = self.clone();
        if out.artist_str().is_some() && out.title_str().is_none() && out.query_str().is_some() {
            out.title = out.query.take();
        }
        out
    }
}

/// How sure we are that a candidate is the requested recording.
/// Ordered: `None < Weak < Version < Exact`.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum MatchConfidence {
    /// Nothing plausible.
    #[default]
    None,
    /// Partial match: wrong/unverified artist, or a different-but-similar title.
    Weak,
    /// Right artist and title, but a live/remix/cover/edit/... version that
    /// was not asked for.
    Version,
    /// Right artist and title.
    Exact,
}

impl MatchConfidence {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Weak => "weak",
            Self::Version => "version",
            Self::Exact => "exact",
        }
    }
}

/// Which search produced a candidate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateSource {
    /// Songs-filter search.
    Songs,
    /// The artist's own page / song list.
    ArtistPage,
    /// Videos-filter search (last resort, lower prior).
    Videos,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct TrackCandidate {
    pub video_id: String,
    pub title: String,
    pub artists: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub album: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_secs: Option<f64>,
    pub confidence: MatchConfidence,
    pub score: f32,
    pub reasons: Vec<String>,
    pub source: CandidateSource,
    /// The full track as parsed from search, ready for queueing.
    #[serde(skip)]
    pub track: Track,
}

impl TrackCandidate {
    pub fn to_track(&self) -> Track {
        self.track.clone()
    }

    fn rank_key(&self) -> (MatchConfidence, f32) {
        (self.confidence, self.score)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct TrackResolution {
    pub request: TrackRequest,
    /// The best candidate, if it is at least `weak`.
    pub best: Option<TrackCandidate>,
    /// Confidence of `best` (`none` when there is no best).
    pub confidence: MatchConfidence,
    /// Up to three runners-up, excluding `best`.
    pub alternatives: Vec<TrackCandidate>,
    /// Searches/browses performed, e.g. `"songs: Holy Other Yr Love"`.
    pub searched: Vec<String>,
    /// Set when nothing was found and a search request itself failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl TrackResolution {
    pub fn is_exact(&self) -> bool {
        self.confidence == MatchConfidence::Exact
    }
}

/// Result of [`InnerTubeClient::search_artist_tracks`].
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ArtistTrackSearch {
    /// The artist page that was matched, if any.
    pub artist: Option<BrowseSummary>,
    /// Tracks credited to that artist, best title match first when a title
    /// query was given.
    pub tracks: Vec<Track>,
    pub searched: Vec<String>,
}

// ---------------------------------------------------------------------------
// Normalization
// ---------------------------------------------------------------------------

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|v| !v.is_empty())
}

/// Normalize title text: `&` reads as "and", then case/diacritics/punctuation
/// folding from [`normalize_text`].
pub fn normalize_title_text(raw: &str) -> String {
    normalize_text(&raw.replace('&', " and ").replace('+', " "))
}

const LOOSE_STOPWORDS: &[&str] = &["the", "a", "an", "and"];

fn loose(norm: &str) -> String {
    let words: Vec<&str> = norm
        .split_whitespace()
        .filter(|w| !LOOSE_STOPWORDS.contains(w))
        .collect();
    if words.is_empty() {
        norm.to_string()
    } else {
        words.join(" ")
    }
}

fn tokens(norm: &str) -> Vec<&str> {
    norm.split_whitespace().collect()
}

fn loose_tokens(norm: &str) -> HashSet<String> {
    loose(norm).split_whitespace().map(str::to_string).collect()
}

const FEAT_WORDS: &[&str] = &["feat", "ft", "featuring", "with", "prod", "produced"];

/// Words that mark a different recording of the same song.
const VERSION_WORDS: &[&str] = &[
    "live",
    "remix",
    "remixed",
    "rmx",
    "mix",
    "edit",
    "version",
    "acoustic",
    "cover",
    "karaoke",
    "instrumental",
    "slowed",
    "sped",
    "8d",
    "nightcore",
    "reverb",
    "reverbed",
    "demo",
    "tribute",
    "unplugged",
    "rework",
    "reworked",
    "bootleg",
    "vip",
    "acapella",
    "cappella",
    "orchestral",
    "piano",
    "rerecorded",
    "rerecording",
    "extended",
    "dub",
    "session",
    "sessions",
    "originally",
    "style",
    "chopped",
    "screwed",
    "lofi",
    "flip",
];

/// Version words that are suspicious even outside brackets/dash suffixes.
const STRONG_VERSION_WORDS: &[&str] = &[
    "karaoke",
    "nightcore",
    "slowed",
    "sped",
    "8d",
    "tribute",
    "reverbed",
];

/// Words in an artist credit that indicate a cover/karaoke act.
const COVER_ARTIST_WORDS: &[&str] = &[
    "karaoke",
    "tribute",
    "nightcore",
    "lullaby",
    "lullabies",
    "8d",
    "quartet",
    "covers",
];

/// Bracket/dash groups made only of these (plus numbers) are dropped.
const NOISE_WORDS: &[&str] = &[
    "remaster",
    "remastered",
    "remasterd",
    "remastering",
    "official",
    "audio",
    "video",
    "music",
    "lyric",
    "lyrics",
    "visualizer",
    "visualiser",
    "hd",
    "hq",
    "4k",
    "explicit",
    "clean",
    "mono",
    "stereo",
    "deluxe",
    "edition",
    "bonus",
    "track",
    "digital",
    "digitally",
    "anniversary",
    "expanded",
    "album",
    "single",
    "original",
    "full",
    "the",
    "a",
    "and",
    "of",
    "in",
    "mv",
    "m",
    "v",
    "uncensored",
    "censored",
];

fn is_numberish(word: &str) -> bool {
    word.chars().all(|c| c.is_ascii_digit()) || matches!(word, "st" | "nd" | "rd" | "th" | "s")
}

#[derive(Clone, Debug, Default, PartialEq)]
struct ParsedTitle {
    /// Normalized main title (no brackets, no dash suffix, no feat.).
    core: String,
    /// Normalized core plus any unrecognized bracket/dash text.
    full: String,
    /// Normalized version markers found (deduped).
    markers: Vec<String>,
    /// Normalized featured-artist keys from the title.
    feat_keys: Vec<String>,
    /// For "Left - Right" titles: the raw left/right parts.
    dash_split: Option<(String, String)>,
    /// For "A / B" titles (medleys, double titles): each normalized part.
    slash_parts: Vec<String>,
}

enum GroupKind {
    Feat(Vec<String>),
    Version(Vec<String>),
    Noise,
    Extra,
}

fn classify_group(raw: &str) -> GroupKind {
    let norm = normalize_title_text(raw);
    let words = tokens(&norm);
    let Some(first) = words.first() else {
        return GroupKind::Noise;
    };
    if FEAT_WORDS.contains(first) {
        let rest: Vec<&str> = raw
            .split_whitespace()
            .skip_while(|w| {
                let n = normalize_text(w);
                n.is_empty() || FEAT_WORDS.contains(&n.as_str()) || n == "by"
            })
            .collect();
        return GroupKind::Feat(artist_match_keys(&rest.join(" ")));
    }
    // "Original Mix", "Album Version", "Remastered Version", "Mono Version",
    // "Stereo Mix", "Radio Edit", "Explicit Version", "Single Edit"... are
    // the canonical recording: a version/mix/edit word qualified only by
    // noise words.
    let qualifiers: Vec<&&str> = words
        .iter()
        .filter(|w| !matches!(**w, "version" | "mix" | "edit"))
        .collect();
    let is_canonical_version = words.len() <= 5
        && qualifiers.len() < words.len()
        && !qualifiers.is_empty()
        && qualifiers
            .iter()
            .all(|w| NOISE_WORDS.contains(*w) || **w == "radio" || is_numberish(w));
    if is_canonical_version {
        return GroupKind::Noise;
    }
    let markers = version_markers_in(&words);
    if !markers.is_empty() {
        return GroupKind::Version(markers);
    }
    if words
        .iter()
        .all(|w| NOISE_WORDS.contains(w) || is_numberish(w))
    {
        return GroupKind::Noise;
    }
    GroupKind::Extra
}

fn version_markers_in(words: &[&str]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for w in words {
        let marker = if VERSION_WORDS.contains(w) || *w == "capella" {
            Some(canonical_marker(w))
        } else {
            None
        };
        if let Some(m) = marker
            && !out.iter().any(|seen| seen == m)
        {
            out.push(m.to_string());
        }
    }
    out
}

fn canonical_marker(word: &str) -> &str {
    match word {
        "remixed" | "rmx" => "remix",
        "reverbed" => "reverb",
        "reworked" => "rework",
        "rerecording" => "rerecorded",
        "acapella" | "capella" => "cappella",
        "sessions" => "session",
        other => other,
    }
}

fn split_dash(raw: &str) -> Option<(&str, &str)> {
    for sep in [" - ", " – ", " — ", " -- "] {
        if let Some(idx) = raw.find(sep) {
            let left = raw[..idx].trim();
            let right = raw[idx + sep.len()..].trim();
            if !left.is_empty() && !right.is_empty() {
                return Some((left, right));
            }
        }
    }
    None
}

fn parse_title(raw: &str) -> ParsedTitle {
    let mut parsed = ParsedTitle::default();
    let mut base_parts: Vec<&str> = Vec::new();
    let mut groups: Vec<String> = Vec::new();
    for (text, bracketed) in split_bracketed_groups_tagged(raw) {
        if bracketed {
            groups.push(text.to_string());
        } else {
            base_parts.push(text);
        }
    }
    // Text after a bracket ("Song (Live) - 2011 Remaster") is a trailing
    // group, not part of the main title.
    let mut base = base_parts.first().copied().unwrap_or_default().to_string();
    for extra in base_parts.iter().skip(1) {
        let trimmed = extra.trim_start_matches(['-', '–', '—', ' ']).trim();
        if !trimmed.is_empty() {
            groups.push(trimmed.to_string());
        }
    }
    if let Some((left, right)) = split_dash(&base) {
        parsed.dash_split = Some((left.to_string(), right.to_string()));
        let left = left.to_string();
        let mut rest = right.to_string();
        if let Some((r1, r2)) = split_dash(&rest) {
            let (r1, r2) = (r1.to_string(), r2.to_string());
            groups.push(r2);
            rest = r1;
        }
        groups.push(rest);
        base = left;
    }

    // Inline "feat." in the main title.
    let base_words: Vec<&str> = base.split_whitespace().collect();
    if let Some(pos) = base_words.iter().position(|w| {
        let n = normalize_text(w);
        matches!(n.as_str(), "feat" | "ft" | "featuring")
    }) && pos > 0
    {
        parsed
            .feat_keys
            .extend(artist_match_keys(&base_words[pos + 1..].join(" ")));
        base = base_words[..pos].join(" ");
    }

    parsed.core = normalize_title_text(&base);
    if base.contains('/') {
        parsed.slash_parts = base
            .split('/')
            .map(normalize_title_text)
            .filter(|part| !part.is_empty())
            .collect();
        if parsed.slash_parts.len() < 2 {
            parsed.slash_parts.clear();
        }
    }
    let mut full = parsed.core.clone();
    for group in &groups {
        match classify_group(group) {
            GroupKind::Feat(keys) => parsed.feat_keys.extend(keys),
            GroupKind::Version(markers) => {
                for m in markers {
                    if !parsed.markers.contains(&m) {
                        parsed.markers.push(m);
                    }
                }
            }
            GroupKind::Noise => {}
            GroupKind::Extra => {
                let norm = normalize_title_text(group);
                if !norm.is_empty() {
                    if !full.is_empty() {
                        full.push(' ');
                    }
                    full.push_str(&norm);
                }
            }
        }
    }
    // Strong markers count even when they're in the main title text
    // ("Song sped up"); the core is cut before the first one.
    let core_words: Vec<String> = tokens(&parsed.core)
        .into_iter()
        .map(str::to_string)
        .collect();
    if let Some(pos) = core_words
        .iter()
        .position(|w| STRONG_VERSION_WORDS.contains(&w.as_str()))
    {
        for word in &core_words[pos..] {
            if STRONG_VERSION_WORDS.contains(&word.as_str())
                || VERSION_WORDS.contains(&word.as_str())
            {
                let m = canonical_marker(word).to_string();
                if !parsed.markers.contains(&m) {
                    parsed.markers.push(m);
                }
            }
        }
        if pos > 0 {
            let cut = core_words[..pos].join(" ");
            if full.starts_with(&parsed.core) {
                full = format!("{cut}{}", &full[parsed.core.len()..]);
            }
            parsed.core = cut;
        }
    }
    parsed.full = full;
    parsed
}

/// Parse a requested title: like [`parse_title`], but trailing version words
/// typed without brackets ("Why Not live") also count as requested markers.
fn parse_request_title(raw: &str) -> ParsedTitle {
    let mut parsed = parse_title(raw);
    let mut words: Vec<String> = tokens(&parsed.core)
        .into_iter()
        .map(str::to_string)
        .collect();
    let mut moved = false;
    while words.len() > 1
        && words
            .last()
            .is_some_and(|w| VERSION_WORDS.contains(&w.as_str()) && w != "style")
    {
        let w = words.pop().unwrap_or_default();
        let m = canonical_marker(&w).to_string();
        if !parsed.markers.contains(&m) {
            parsed.markers.push(m);
        }
        moved = true;
    }
    if moved {
        let cut = words.join(" ");
        if parsed.full.starts_with(&parsed.core) {
            parsed.full = format!("{cut}{}", &parsed.full[parsed.core.len()..]);
        }
        parsed.core = cut;
    }
    parsed
}

fn push_key_variants(out: &mut Vec<String>, key: &str) {
    let mut push = |key: &str| {
        if key.chars().count() >= 2 && !out.iter().any(|k| k == key) {
            out.push(key.to_string());
        }
    };
    push(key);
    if let Some(stripped) = key.strip_prefix("the ") {
        push(stripped);
    }
    for suffix in [" vevo", " topic", " official"] {
        if let Some(stripped) = key.strip_suffix(suffix) {
            push(stripped);
        }
    }
    if let Some(stripped) = key.strip_suffix("vevo")
        && !stripped.is_empty()
        && !stripped.ends_with(' ')
    {
        push(stripped);
    }
}

/// Candidate-side artist keys: every credit of the candidate's credit
/// string, with tolerant variants ("The X" ↔ "X", "X VEVO"/"X - Topic" ↔ "X").
fn artist_keys(raw: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for key in artist_match_keys(raw) {
        push_key_variants(&mut out, &key);
    }
    out
}

/// Request-side artist keys: the requested name whole ("Earth, Wind &
/// Fire", "Simon & Garfunkel" stay one name), plus its primary credit
/// ("A" from "A & B" / "A feat. B"). Not split into every credit.
fn requested_artist_keys(raw: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    push_key_variants(&mut out, &normalize_text(raw));
    if let Some(primary) = split_artist_credits(raw).into_iter().next() {
        push_key_variants(&mut out, &normalize_text(&primary));
    }
    out
}

fn contains_word_span(hay: &str, needle: &str) -> bool {
    let h = tokens(hay);
    let n = tokens(needle);
    if n.is_empty() || n.len() > h.len() {
        return false;
    }
    h.windows(n.len()).any(|w| w == n.as_slice())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ArtistMatch {
    Match,
    Partial,
    Miss,
}

fn squash(key: &str) -> String {
    key.replace(' ', "")
}

fn match_artist(req_keys: &[String], cand_keys: &[String]) -> ArtistMatch {
    if req_keys.iter().any(|k| cand_keys.contains(k)) {
        return ArtistMatch::Match;
    }
    // Spaceless comparison: "BADBADNOTGOOD" vs "Bad Bad Not Good",
    // "VinceStaples" (channel) vs "Vince Staples".
    if req_keys.iter().any(|r| {
        let r = squash(r);
        r.len() >= 4 && cand_keys.iter().any(|c| squash(c) == r)
    }) {
        return ArtistMatch::Match;
    }
    let partial = req_keys.iter().any(|r| {
        cand_keys.iter().any(|c| {
            (r.len() >= 3 && contains_word_span(c, r)) || (c.len() >= 3 && contains_word_span(r, c))
        })
    });
    if partial {
        ArtistMatch::Partial
    } else {
        ArtistMatch::Miss
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum TitleMatch {
    Exact { via_extra: bool },
    Partial(f32),
    Miss,
}

fn jaccard(a: &HashSet<String>, b: &HashSet<String>) -> f32 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let inter = a.intersection(b).count() as f32;
    let union = a.union(b).count() as f32;
    inter / union
}

fn match_title(req: &ParsedTitle, cand: &ParsedTitle) -> TitleMatch {
    let req_core = loose(&req.core);
    let cand_core = loose(&cand.core);
    if !req_core.is_empty() && req_core == cand_core {
        return TitleMatch::Exact { via_extra: false };
    }
    let req_full = loose(&req.full);
    let cand_full = loose(&cand.full);
    let pairs = [
        (&req_full, &cand_full),
        (&req_core, &cand_full),
        (&req_full, &cand_core),
    ];
    if pairs.iter().any(|(a, b)| !a.is_empty() && a == b) {
        return TitleMatch::Exact { via_extra: true };
    }
    // Spaceless ("Norf Norf" vs "NorfNorf").
    if !req_core.is_empty() && squash(&req_core) == squash(&cand_core) {
        return TitleMatch::Exact { via_extra: false };
    }
    // One half of a double title ("Weird Fishes / Arpeggi").
    if !req_core.is_empty() && cand.slash_parts.iter().any(|part| loose(part) == req_core) {
        return TitleMatch::Exact { via_extra: true };
    }
    let j = jaccard(&loose_tokens(&req.core), &loose_tokens(&cand.core))
        .max(jaccard(&loose_tokens(&req.full), &loose_tokens(&cand.full)));
    let contained = !req_core.is_empty()
        && !cand_core.is_empty()
        && (contains_word_span(&cand_core, &req_core) || contains_word_span(&req_core, &cand_core));
    if contained || j >= 0.34 {
        TitleMatch::Partial(if contained { j.max(0.5) } else { j })
    } else {
        TitleMatch::Miss
    }
}

// ---------------------------------------------------------------------------
// Scoring
// ---------------------------------------------------------------------------

/// For a free-text query, find a span of the query (prefix or suffix) that
/// is one of the given artist keys; the rest is the title. Returns
/// `(artist_key, title)`.
fn split_query_by_artist(query_norm: &str, artist_keys: &[String]) -> Option<(String, String)> {
    let q = tokens(query_norm);
    let mut best: Option<(usize, String, String)> = None;
    for key in artist_keys {
        let k = tokens(key);
        if k.is_empty() || k.len() >= q.len() {
            continue;
        }
        let rest = if q[..k.len()] == k[..] {
            Some(q[k.len()..].to_vec())
        } else if q[q.len() - k.len()..] == k[..] {
            Some(q[..q.len() - k.len()].to_vec())
        } else {
            None
        };
        let Some(mut rest) = rest else { continue };
        // "Title by Artist"
        while rest.last().is_some_and(|w| *w == "by") {
            rest.pop();
        }
        while rest.first().is_some_and(|w| *w == "by") {
            rest.remove(0);
        }
        if rest.is_empty() {
            continue;
        }
        if best.as_ref().is_none_or(|(len, _, _)| k.len() > *len) {
            best = Some((k.len(), key.clone(), rest.join(" ")));
        }
    }
    best.map(|(_, artist, title)| (artist, title))
}

fn requested_words(req: &TrackRequest) -> HashSet<String> {
    let mut words = HashSet::new();
    for text in [&req.title, &req.query, &req.album].into_iter().flatten() {
        let norm = normalize_title_text(text);
        for w in tokens(&norm) {
            words.insert(canonical_marker(w).to_string());
            words.insert(w.to_string());
        }
    }
    words
}

/// True when the request itself names a version (live, remix, slowed, ...),
/// in the title or the free-text query.
pub fn request_mentions_version(req: &TrackRequest) -> bool {
    [req.title.as_deref(), req.query.as_deref()]
        .into_iter()
        .flatten()
        .any(|text| !parse_request_title(text).markers.is_empty())
}

/// Score one track against a request. `rank` is the position in its result
/// list (0-based), used only as a small tie-breaker.
pub fn score_track(
    req: &TrackRequest,
    track: &Track,
    source: CandidateSource,
    rank: usize,
) -> TrackCandidate {
    // A trailing version word in the request ("Why Not live") may be a
    // version request or part of the title ("Long Live", "Take Cover"):
    // score both readings and keep the better one (plain wins ties).
    let plain = score_track_reading(req, track, source, rank, false);
    let stripped = score_track_reading(req, track, source, rank, true);
    if stripped.rank_key() > plain.rank_key() {
        stripped
    } else {
        plain
    }
}

fn score_track_reading(
    req: &TrackRequest,
    track: &Track,
    source: CandidateSource,
    rank: usize,
    strip_request_versions: bool,
) -> TrackCandidate {
    let mut reasons: Vec<String> = Vec::new();
    let mut cand_title = parse_title(&track.title);
    let mut cand_keys = artist_keys(&track.artist);
    for k in &cand_title.feat_keys {
        if !cand_keys.contains(k) {
            cand_keys.push(k.clone());
        }
    }

    // Work out the artist/title to compare against.
    let (derived_artist, derived_title): (Option<String>, String) = if req.is_structured() {
        (
            req.artist_str().map(str::to_string),
            req.title_str().unwrap_or_default().to_string(),
        )
    } else {
        let query = req.query_str().unwrap_or_default();
        let query_norm = normalize_title_text(query);
        let mut split = split_query_by_artist(&query_norm, &cand_keys);
        if split.is_none()
            && let Some((left, _)) = &cand_title.dash_split
        {
            split = split_query_by_artist(&query_norm, &artist_keys(left));
        }
        match split {
            Some((artist, title)) => {
                reasons.push(format!(
                    "query read as artist \"{artist}\" + title \"{title}\""
                ));
                (Some(artist), title)
            }
            None => (None, query.to_string()),
        }
    };
    let free_text_unsplit = !req.is_structured() && derived_artist.is_none();

    let req_title = if strip_request_versions {
        parse_request_title(&derived_title)
    } else {
        parse_title(&derived_title)
    };
    let req_keys = derived_artist
        .as_deref()
        .map(requested_artist_keys)
        .unwrap_or_default();

    // "Artist - Title" video/upload titles. The artist is then only in the
    // title of someone's upload; unless the credited uploader also matches
    // (e.g. an "ArtistVEVO" channel) this can be at most weak, because
    // "Title - Artist" uploads read the same way.
    let credited_keys = cand_keys.clone();
    let mut artist_from_title_only = false;
    if let Some((left, right)) = cand_title.dash_split.clone()
        && !req_keys.is_empty()
    {
        let left_keys = artist_keys(&left);
        if match_artist(&req_keys, &left_keys) == ArtistMatch::Match {
            artist_from_title_only = match_artist(&req_keys, &credited_keys) != ArtistMatch::Match;
            let mut reparsed = parse_title(&right);
            for m in &cand_title.markers {
                if !reparsed.markers.contains(m) {
                    reparsed.markers.push(m.clone());
                }
            }
            reparsed
                .feat_keys
                .extend(cand_title.feat_keys.iter().cloned());
            cand_title = reparsed;
            for k in left_keys {
                if !cand_keys.contains(&k) {
                    cand_keys.push(k);
                }
            }
            reasons.push("artist read from \"Artist - Title\" title".to_string());
            if artist_from_title_only {
                reasons.push(format!(
                    "artist only named in the title of an upload by \"{}\"",
                    track.artist
                ));
            }
        }
    }

    let query_norm = if free_text_unsplit {
        normalize_title_text(req.query_str().unwrap_or_default())
    } else {
        String::new()
    };

    let mut score: f32 = 0.0;
    let artist_match = if free_text_unsplit {
        // No artist split: does any credit appear anywhere in the query?
        if cand_keys.iter().any(|k| contains_word_span(&query_norm, k)) {
            ArtistMatch::Partial
        } else {
            ArtistMatch::Miss
        }
    } else if req_keys.is_empty() {
        ArtistMatch::Miss
    } else {
        match_artist(&req_keys, &cand_keys)
    };
    match artist_match {
        ArtistMatch::Match => {
            score += 0.5;
            reasons.push("artist matches".to_string());
        }
        ArtistMatch::Partial => {
            score += 0.2;
            reasons.push(format!("artist only partly matches (\"{}\")", track.artist));
        }
        ArtistMatch::Miss => {
            if req_keys.is_empty() && !free_text_unsplit {
                reasons.push("no artist given to verify".to_string());
            } else {
                reasons.push(format!("different artist (\"{}\")", track.artist));
            }
        }
    }

    let title_match = if free_text_unsplit {
        // Is the candidate's title contained in the query?
        let core = &cand_title.core;
        if !core.is_empty() && contains_word_span(&query_norm, core) {
            TitleMatch::Partial(0.6)
        } else {
            let j = jaccard(&loose_tokens(&query_norm), &loose_tokens(core));
            if j >= 0.34 {
                TitleMatch::Partial(j)
            } else {
                TitleMatch::Miss
            }
        }
    } else if derived_title.trim().is_empty() {
        TitleMatch::Miss
    } else {
        match_title(&req_title, &cand_title)
    };
    match title_match {
        TitleMatch::Exact { via_extra } => {
            score += if via_extra { 0.38 } else { 0.4 };
            reasons.push(if via_extra {
                "title matches (with bracketed text)".to_string()
            } else {
                "title matches".to_string()
            });
        }
        TitleMatch::Partial(j) => {
            score += 0.2 * j.clamp(0.0, 1.0);
            reasons.push(format!("title only partly matches (\"{}\")", track.title));
        }
        TitleMatch::Miss => {
            if !derived_title.trim().is_empty() {
                reasons.push(format!("different title (\"{}\")", track.title));
            }
        }
    }
    if free_text_unsplit {
        reasons.push("query couldn't be split into artist + title".to_string());
    }

    // Version markers not present in the request.
    let asked = requested_words(req);
    let unrequested: Vec<String> = cand_title
        .markers
        .iter()
        .filter(|m| !asked.contains(*m))
        .cloned()
        .collect();
    let cover_artist = tokens(&normalize_text(&track.artist))
        .into_iter()
        .any(|w| COVER_ARTIST_WORDS.contains(&w) && !asked.contains(w));
    if !unrequested.is_empty() {
        if req.allow_versions {
            reasons.push(format!("version allowed: {}", unrequested.join(", ")));
        } else {
            score -= (0.15 * unrequested.len() as f32).min(0.3);
            reasons.push(format!("unrequested version: {}", unrequested.join(", ")));
        }
    }
    // A specific version was asked for ("(Live)", "remix") but this isn't it.
    let missing: Vec<String> = req_title
        .markers
        .iter()
        .filter(|m| !cand_title.markers.contains(*m))
        .cloned()
        .collect();
    if !missing.is_empty() && !req.allow_versions {
        score -= 0.1;
        reasons.push(format!("missing requested version: {}", missing.join(", ")));
    }
    if cover_artist {
        score -= 0.2;
        reasons.push("credited artist looks like a cover/karaoke act".to_string());
    }

    if let Some(album) = non_empty(req.album.as_deref())
        && let Some(cand_album) = track.album.as_deref()
        && loose(&normalize_title_text(album)) == loose(&normalize_title_text(cand_album))
    {
        score += 0.05;
        reasons.push("album matches".to_string());
    }

    if source == CandidateSource::Videos {
        score -= 0.05;
        reasons.push("from video search".to_string());
    }
    score -= 0.004 * rank.min(10) as f32;

    let has_version = (!unrequested.is_empty() || !missing.is_empty()) && !req.allow_versions;
    let confidence = if cover_artist && !req.allow_versions {
        if matches!(title_match, TitleMatch::Miss) {
            MatchConfidence::None
        } else {
            MatchConfidence::Weak
        }
    } else {
        match (artist_match, title_match) {
            (ArtistMatch::Match, TitleMatch::Exact { .. }) => {
                if has_version {
                    MatchConfidence::Version
                } else {
                    MatchConfidence::Exact
                }
            }
            (ArtistMatch::Match, TitleMatch::Partial(_))
            | (ArtistMatch::Partial, TitleMatch::Exact { .. })
            | (ArtistMatch::Partial, TitleMatch::Partial(_))
            | (ArtistMatch::Miss, TitleMatch::Exact { .. }) => MatchConfidence::Weak,
            (ArtistMatch::Miss, TitleMatch::Partial(j)) if j >= 0.5 => MatchConfidence::Weak,
            _ => MatchConfidence::None,
        }
    };

    let confidence = if artist_from_title_only {
        confidence.min(MatchConfidence::Weak)
    } else {
        confidence
    };

    TrackCandidate {
        video_id: track.video_id.clone(),
        title: track.title.clone(),
        artists: split_artist_credits(&track.artist),
        album: track.album.clone(),
        duration_secs: track.duration_secs,
        confidence,
        score: score.clamp(0.0, 1.0),
        reasons,
        source,
        track: track.clone(),
    }
}

/// Score a result list and sort it best-first (by confidence, then score).
pub fn rank_tracks(
    req: &TrackRequest,
    tracks: &[Track],
    source: CandidateSource,
) -> Vec<TrackCandidate> {
    let mut out: Vec<TrackCandidate> = tracks
        .iter()
        .enumerate()
        .map(|(rank, t)| score_track(req, t, source, rank))
        .collect();
    sort_candidates(&mut out);
    out
}

fn sort_candidates(cands: &mut [TrackCandidate]) {
    cands.sort_by(|a, b| {
        b.rank_key()
            .partial_cmp(&a.rank_key())
            .unwrap_or(std::cmp::Ordering::Equal)
    });
}

// ---------------------------------------------------------------------------
// Resolver
// ---------------------------------------------------------------------------

/// The searches the resolver needs. Implemented by [`InnerTubeClient`];
/// tests use fixtures.
pub trait TrackSource {
    fn search_songs(&self, query: &str) -> Result<Vec<Track>, String>;
    fn search_videos(&self, query: &str) -> Result<Vec<Track>, String>;
    fn search_artists(&self, query: &str) -> Result<Vec<BrowseSummary>, String>;
    /// The artist's tracks (top songs; if `title_hint` isn't among them,
    /// also the first page of their full song list).
    fn artist_tracks(
        &self,
        artist: &BrowseSummary,
        title_hint: Option<&str>,
    ) -> Result<Vec<Track>, String>;
}

fn title_in_tracks(tracks: &[Track], title: &str) -> bool {
    let readings = [parse_title(title), parse_request_title(title)];
    tracks.iter().any(|t| {
        let cand = parse_title(&t.title);
        readings
            .iter()
            .any(|req| matches!(match_title(req, &cand), TitleMatch::Exact { .. }))
    })
}

impl TrackSource for InnerTubeClient {
    fn search_songs(&self, query: &str) -> Result<Vec<Track>, String> {
        Ok(self.search(query, SearchFilter::Songs)?.songs)
    }

    fn search_videos(&self, query: &str) -> Result<Vec<Track>, String> {
        InnerTubeClient::search_videos(self, query)
    }

    fn search_artists(&self, query: &str) -> Result<Vec<BrowseSummary>, String> {
        Ok(self.search(query, SearchFilter::Artists)?.artists)
    }

    fn artist_tracks(
        &self,
        artist: &BrowseSummary,
        title_hint: Option<&str>,
    ) -> Result<Vec<Track>, String> {
        let detail = self.browse_collection(&artist.browse_id)?;
        let mut tracks = detail.tracks;
        let needs_more = title_hint.is_some_and(|t| !title_in_tracks(&tracks, t));
        if needs_more
            && let Some(more_id) = detail.more_tracks_browse_id.as_deref()
            && let Ok(more) = self.browse_collection_first_page(more_id)
        {
            let mut seen: HashSet<String> = tracks.iter().map(|t| t.video_id.clone()).collect();
            for t in more.tracks {
                if seen.insert(t.video_id.clone()) {
                    tracks.push(t);
                }
            }
        }
        for t in &mut tracks {
            if t.artist.trim().is_empty() {
                t.artist = artist.title.clone();
            }
            if t.artist_browse_id.is_none() {
                t.artist_browse_id = Some(artist.browse_id.clone());
            }
        }
        Ok(tracks)
    }
}

/// Whole-name equality between a requested artist and an artist page name,
/// tolerant of "The", spacing and diacritics (not credit-split overlap).
fn artist_name_matches(name: &str, candidate: &str) -> bool {
    let full = |raw: &str| {
        let n = normalize_text(raw);
        let n = n.strip_prefix("the ").map(str::to_string).unwrap_or(n);
        squash(&n)
    };
    let a = full(name);
    !a.is_empty() && a == full(candidate)
}

fn pick_artist<'a>(name: &str, artists: &'a [BrowseSummary]) -> Option<&'a BrowseSummary> {
    artists.iter().find(|a| artist_name_matches(name, &a.title))
}

/// An artist page we can browse, taken from a result track whose primary
/// credit is `name`.
fn artist_from_tracks(name: &str, tracks: &[Track]) -> Option<BrowseSummary> {
    tracks.iter().find_map(|t| {
        let browse_id = t.artist_browse_id.as_deref()?.trim();
        if browse_id.is_empty() {
            return None;
        }
        let primary = split_artist_credits(&t.artist).into_iter().next()?;
        artist_name_matches(name, &primary).then(|| BrowseSummary {
            provider: t.provider,
            browse_id: browse_id.to_string(),
            title: primary,
            subtitle: String::new(),
            kind: BrowseKind::Artist,
            thumbnail_url: None,
            playlist_id: None,
            artist_browse_id: None,
            artist_name: None,
        })
    })
}

#[derive(Default)]
struct Pool {
    cands: Vec<TrackCandidate>,
}

impl Pool {
    fn add(&mut self, new: Vec<TrackCandidate>) {
        for c in new {
            if let Some(existing) = self.cands.iter_mut().find(|e| e.video_id == c.video_id) {
                if c.rank_key() > existing.rank_key() {
                    *existing = c;
                }
            } else {
                self.cands.push(c);
            }
        }
        sort_candidates(&mut self.cands);
    }

    fn best_confidence(&self) -> MatchConfidence {
        self.cands.first().map(|c| c.confidence).unwrap_or_default()
    }
}

fn split_reason(split: &TrackRequest) -> String {
    format!(
        "query read as artist \"{}\" + title \"{}\"",
        split.artist.as_deref().unwrap_or_default(),
        split.title.as_deref().unwrap_or_default()
    )
}

fn with_reason(mut cands: Vec<TrackCandidate>, reason: &str) -> Vec<TrackCandidate> {
    for c in &mut cands {
        if !c.reasons.iter().any(|r| r == reason) {
            c.reasons.insert(0, reason.to_string());
        }
    }
    cands
}

/// Resolve one request against any [`TrackSource`].
///
/// Strategy (at most three searches plus up to two browses):
/// 1. songs search for "artist title" (or the free-text query);
/// 2. if not exact: find the artist (from step 1's credits, else an artists
///    search) and score their own tracks;
/// 3. if still not exact: videos search, with a lower prior.
pub fn resolve_track_request_with<S: TrackSource + ?Sized>(
    source: &S,
    req: &TrackRequest,
) -> TrackResolution {
    let req = &req.normalized();
    let mut searched: Vec<String> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let mut pool = Pool::default();

    if req.is_empty() {
        return TrackResolution {
            request: req.clone(),
            best: None,
            confidence: MatchConfidence::None,
            alternatives: Vec::new(),
            searched,
            error: Some("empty request".to_string()),
        };
    }

    let primary_query = req.search_text();

    // 1. Songs search.
    searched.push(format!("songs: {primary_query}"));
    let song_results = source.search_songs(&primary_query).unwrap_or_else(|err| {
        errors.push(err);
        Vec::new()
    });
    pool.add(rank_tracks(req, &song_results, CandidateSource::Songs));

    // 2. Artist-scoped.
    if pool.best_confidence() < MatchConfidence::Exact {
        let mut scoped_req: Option<TrackRequest> = None;
        let mut artist_page: Option<BrowseSummary> = None;

        if let Some(artist) = req.artist_str() {
            scoped_req = Some(req.clone());
            artist_page = artist_from_tracks(artist, &song_results);
            if artist_page.is_none() {
                searched.push(format!("artists: {artist}"));
                match source.search_artists(artist) {
                    Ok(list) => artist_page = pick_artist(artist, &list).cloned(),
                    Err(err) => errors.push(err),
                }
            }
        } else if !req.is_structured() {
            let query = req.query_str().unwrap_or_default();
            let query_norm = normalize_title_text(query);
            let make_split = |artist: String, title: String| TrackRequest {
                artist: Some(artist),
                title: Some(title),
                album: None,
                query: req.query.clone(),
                allow_versions: req.allow_versions,
            };
            // A primary credit from step 1 that is a prefix/suffix of the query.
            for t in &song_results {
                let Some(primary) = split_artist_credits(&t.artist).into_iter().next() else {
                    continue;
                };
                if let Some((_, title)) = split_query_by_artist(&query_norm, &artist_keys(&primary))
                    && let Some(page) = artist_from_tracks(&primary, std::slice::from_ref(t))
                {
                    scoped_req = Some(make_split(primary, title));
                    artist_page = Some(page);
                    break;
                }
            }
            if artist_page.is_none() {
                searched.push(format!("artists: {query}"));
                match source.search_artists(query) {
                    Ok(list) => {
                        for a in &list {
                            if let Some((_, title)) =
                                split_query_by_artist(&query_norm, &artist_keys(&a.title))
                            {
                                scoped_req = Some(make_split(a.title.clone(), title));
                                artist_page = Some(a.clone());
                                break;
                            }
                        }
                    }
                    Err(err) => errors.push(err),
                }
            }
            // Re-score step 1 against the split, so a correct songs-search
            // hit by that artist can reach "exact".
            if let Some(split) = &scoped_req {
                let reason = split_reason(split);
                pool.add(with_reason(
                    rank_tracks(split, &song_results, CandidateSource::Songs),
                    &reason,
                ));
            }
        }

        if pool.best_confidence() < MatchConfidence::Exact
            && let (Some(scoped), Some(page)) = (scoped_req.as_ref(), artist_page.as_ref())
        {
            searched.push(format!("artist page: {} ({})", page.title, page.browse_id));
            match source.artist_tracks(page, scoped.title_str()) {
                Ok(tracks) => {
                    let ranked = rank_tracks(scoped, &tracks, CandidateSource::ArtistPage);
                    if req.is_structured() {
                        pool.add(ranked);
                    } else {
                        pool.add(with_reason(ranked, &split_reason(scoped)));
                    }
                }
                Err(err) => errors.push(err),
            }
        }
    }

    // 3. Videos, last resort (skipped once we have at least a version).
    if pool.best_confidence() < MatchConfidence::Version {
        searched.push(format!("videos: {primary_query}"));
        match source.search_videos(&primary_query) {
            Ok(tracks) => pool.add(rank_tracks(req, &tracks, CandidateSource::Videos)),
            Err(err) => errors.push(err),
        }
    }

    let mut cands = pool.cands;
    let best = if cands
        .first()
        .is_some_and(|c| c.confidence >= MatchConfidence::Weak)
    {
        Some(cands.remove(0))
    } else {
        None
    };
    cands.truncate(3);
    let confidence = best.as_ref().map(|b| b.confidence).unwrap_or_default();
    let error = (best.is_none() && !errors.is_empty()).then(|| errors.join("; "));
    TrackResolution {
        request: req.clone(),
        best,
        confidence,
        alternatives: cands,
        searched,
        error,
    }
}

/// Resolve one request with YouTube Music search. Blocking, like
/// [`InnerTubeClient::search`].
pub fn resolve_track_request(client: &InnerTubeClient, req: &TrackRequest) -> TrackResolution {
    resolve_track_request_with(client, req)
}

/// Concurrent resolutions in [`resolve_track_requests`].
pub const RESOLVE_CONCURRENCY: usize = 4;

/// Resolve many requests with up to [`RESOLVE_CONCURRENCY`] in flight.
/// Blocking; output order matches input order.
pub fn resolve_track_requests(
    client: &InnerTubeClient,
    reqs: &[TrackRequest],
) -> Vec<TrackResolution> {
    resolve_track_requests_with(client, reqs, RESOLVE_CONCURRENCY)
}

pub fn resolve_track_requests_with<S: TrackSource + Sync + ?Sized>(
    source: &S,
    reqs: &[TrackRequest],
    concurrency: usize,
) -> Vec<TrackResolution> {
    let workers = concurrency.clamp(1, 8).min(reqs.len().max(1));
    if workers <= 1 {
        return reqs
            .iter()
            .map(|r| resolve_track_request_with(source, r))
            .collect();
    }
    let next = AtomicUsize::new(0);
    let collected: Vec<Vec<(usize, TrackResolution)>> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                scope.spawn(|| {
                    let mut local = Vec::new();
                    loop {
                        let idx = next.fetch_add(1, Ordering::SeqCst);
                        if idx >= reqs.len() {
                            break;
                        }
                        local.push((idx, resolve_track_request_with(source, &reqs[idx])));
                    }
                    local
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().unwrap_or_default())
            .collect()
    });
    let mut results: Vec<Option<TrackResolution>> = vec![None; reqs.len()];
    for (idx, res) in collected.into_iter().flatten() {
        results[idx] = Some(res);
    }
    results
        .into_iter()
        .zip(reqs)
        .map(|(res, req)| {
            res.unwrap_or_else(|| TrackResolution {
                request: req.clone(),
                best: None,
                confidence: MatchConfidence::None,
                alternatives: Vec::new(),
                searched: Vec::new(),
                error: Some("resolver worker panicked".to_string()),
            })
        })
        .collect()
}

/// Artist-scoped search, independent of the resolver: find the artist page,
/// take their tracks, and (with `title_query`, when the page doesn't have
/// it) add songs-search hits credited to them, best title match first.
/// Every returned track is credited to the artist.
pub fn search_artist_tracks_with<S: TrackSource + ?Sized>(
    source: &S,
    artist: &str,
    title_query: Option<&str>,
) -> Result<ArtistTrackSearch, String> {
    let artist = artist.trim();
    if artist.is_empty() {
        return Err("artist is required".to_string());
    }
    let title_query = non_empty(title_query);
    let mut searched = vec![format!("artists: {artist}")];
    let artists = source.search_artists(artist)?;
    let page = pick_artist(artist, &artists).cloned();

    let mut tracks: Vec<Track> = Vec::new();
    if let Some(page) = &page {
        searched.push(format!("artist page: {} ({})", page.title, page.browse_id));
        tracks = source.artist_tracks(page, title_query)?;
    }
    let found_title = title_query.is_some_and(|t| title_in_tracks(&tracks, t));
    if page.is_none() || (title_query.is_some() && !found_title) {
        let q = match title_query {
            Some(t) => format!("{artist} {t}"),
            None => artist.to_string(),
        };
        searched.push(format!("songs: {q}"));
        let mut seen: HashSet<String> = tracks.iter().map(|t| t.video_id.clone()).collect();
        match source.search_songs(&q) {
            Ok(found) => {
                for t in found {
                    if seen.insert(t.video_id.clone()) {
                        tracks.push(t);
                    }
                }
            }
            // Keep the artist-page tracks we already have.
            Err(err) if !tracks.is_empty() => searched.push(format!("songs search failed: {err}")),
            Err(err) => return Err(err),
        }
    }

    let req_keys =
        requested_artist_keys(page.as_ref().map(|p| p.title.as_str()).unwrap_or(artist));
    let page_id = page.as_ref().map(|p| p.browse_id.as_str());
    tracks.retain(|t| {
        page_id.is_some_and(|id| t.artist_browse_id.as_deref() == Some(id))
            || match_artist(&req_keys, &artist_keys(&t.artist)) == ArtistMatch::Match
            || match_artist(&req_keys, &parse_title(&t.title).feat_keys) == ArtistMatch::Match
    });

    if let Some(title) = title_query {
        let req = TrackRequest::from_artist_title(artist, title);
        tracks = rank_tracks(&req, &tracks, CandidateSource::ArtistPage)
            .into_iter()
            .map(|c| c.track)
            .collect();
    }

    Ok(ArtistTrackSearch {
        artist: page,
        tracks,
        searched,
    })
}

impl InnerTubeClient {
    /// Artist-scoped search (for an MCP `artist` filter on search).
    pub fn search_artist_tracks(
        &self,
        artist: &str,
        title_query: Option<&str>,
    ) -> Result<ArtistTrackSearch, String> {
        search_artist_tracks_with(self, artist, title_query)
    }

    /// Same as [`resolve_track_request`].
    pub fn resolve_track(&self, req: &TrackRequest) -> TrackResolution {
        resolve_track_request_with(self, req)
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::MusicProvider;
    use std::collections::HashMap;
    use std::sync::Mutex;

    fn t(id: &str, title: &str, artist: &str) -> Track {
        Track {
            provider: MusicProvider::YouTubeMusic,
            video_id: id.to_string(),
            title: title.to_string(),
            artist: artist.to_string(),
            artist_browse_id: None,
            album: None,
            album_browse_id: None,
            duration_text: None,
            duration_secs: Some(200.0),
            thumbnail_url: None,
            playlist_id: None,
            set_video_id: None,
            is_liked: false,
        }
    }

    fn ta(id: &str, title: &str, artist: &str, artist_id: &str) -> Track {
        let mut track = t(id, title, artist);
        track.artist_browse_id = Some(artist_id.to_string());
        track
    }

    fn artist_summary(id: &str, name: &str) -> BrowseSummary {
        BrowseSummary {
            provider: MusicProvider::YouTubeMusic,
            browse_id: id.to_string(),
            title: name.to_string(),
            subtitle: "Artist".to_string(),
            kind: BrowseKind::Artist,
            thumbnail_url: None,
            playlist_id: None,
            artist_browse_id: None,
            artist_name: None,
        }
    }

    fn ranked(req: &TrackRequest, tracks: &[Track]) -> Vec<TrackCandidate> {
        rank_tracks(req, tracks, CandidateSource::Songs)
    }

    fn find<'a>(cands: &'a [TrackCandidate], id: &str) -> &'a TrackCandidate {
        cands.iter().find(|c| c.video_id == id).expect("candidate")
    }

    fn assert_wins(req: &TrackRequest, tracks: &[Track], right: &str, wrong: &str) {
        let list = ranked(req, tracks);
        assert_eq!(list[0].video_id, right, "ranked: {list:#?}");
        assert_eq!(list[0].confidence, MatchConfidence::Exact, "{:#?}", list[0]);
        let w = find(&list, wrong);
        assert!(
            w.confidence <= MatchConfidence::Weak,
            "wrong pick should be weak/none: {w:#?}"
        );
    }

    // --- real misses, structured -------------------------------------------

    #[test]
    fn holy_other_yr_love() {
        let req = TrackRequest::from_artist_title("Holy Other", "Yr Love");
        let tracks = [
            t("wrong", "Lord, You're Holy", "Helen Baylor"),
            t("right", "Yr Love", "Holy Other"),
        ];
        assert_wins(&req, &tracks, "right", "wrong");
        assert_eq!(
            find(&ranked(&req, &tracks), "wrong").confidence,
            MatchConfidence::None
        );
    }

    #[test]
    fn badbadnotgood_time_moves_slow() {
        let tracks = [
            t("wrong", "TIME MOVING SLOW", "¥$"),
            t(
                "right",
                "Time Moves Slow (feat. Sam Herring)",
                "BADBADNOTGOOD",
            ),
        ];
        assert_wins(
            &TrackRequest::from_artist_title("BADBADNOTGOOD", "Time Moves Slow"),
            &tracks,
            "right",
            "wrong",
        );
    }

    #[test]
    fn vince_staples_norf_norf() {
        let tracks = [
            t(
                "wrong",
                "Hive",
                "Earl Sweatshirt, Vince Staples & Casey Veggies",
            ),
            t("right", "Norf Norf", "Vince Staples"),
        ];
        let req = TrackRequest::from_artist_title("Vince Staples", "Norf Norf");
        assert_wins(&req, &tracks, "right", "wrong");
        assert_eq!(
            find(&ranked(&req, &tracks), "wrong").confidence,
            MatchConfidence::None
        );
    }

    #[test]
    fn graham_central_station_hair() {
        let req = TrackRequest::from_artist_title("Graham Central Station", "Hair");
        let tracks = [
            t("wrong", "Hair", "Stanley Clarke"),
            t("right", "Hair", "Larry Graham & Graham Central Station"),
        ];
        assert_wins(&req, &tracks, "right", "wrong");
        assert_eq!(
            find(&ranked(&req, &tracks), "wrong").confidence,
            MatchConfidence::Weak
        );
    }

    #[test]
    fn teebs_why_not() {
        let tracks = [
            t("wrong1", "Never Catch Me", "Flying Lotus"),
            t("wrong2", "Why Not Me", "Flying Lotus"),
            t("right", "Why Not", "Teebs"),
        ];
        let req = TrackRequest::from_artist_title("Teebs", "Why Not");
        assert_wins(&req, &tracks, "right", "wrong2");
        assert_eq!(
            find(&ranked(&req, &tracks), "wrong1").confidence,
            MatchConfidence::None
        );
    }

    #[test]
    fn harrison_recently() {
        let tracks = [
            t("wrong", "Just Go Away", "Blondie"),
            t("wrong2", "Recently", "George Harrison Tribute Band"),
            t("right", "Recently", "Harrison"),
        ];
        let req = TrackRequest::from_artist_title("Harrison", "Recently");
        assert_wins(&req, &tracks, "right", "wrong");
        assert!(find(&ranked(&req, &tracks), "wrong2").confidence <= MatchConfidence::Weak);
    }

    #[test]
    fn harto_falion_pray4me_diacritics_and_collab() {
        let tracks = [
            t("wrong", "Forever Young", "Toby Anbake"),
            t("right", "pray4me", "evilgiane & Harto Falion"),
        ];
        assert_wins(
            &TrackRequest::from_artist_title("Harto Falión", "pray4me"),
            &tracks,
            "right",
            "wrong",
        );
    }

    // --- real misses, free text ----------------------------------------------

    #[test]
    fn free_text_splits_by_candidate_artist() {
        let tracks = [
            t(
                "wrong",
                "Hive",
                "Earl Sweatshirt, Vince Staples & Casey Veggies",
            ),
            t("right", "Norf Norf", "Vince Staples"),
        ];
        assert_wins(
            &TrackRequest::from_query("Vince Staples Norf Norf"),
            &tracks,
            "right",
            "wrong",
        );

        let tracks = [
            t("wrong", "Hair", "Stanley Clarke"),
            t("right", "Hair", "Graham Central Station"),
        ];
        assert_wins(
            &TrackRequest::from_query("Hair Graham Central Station"),
            &tracks,
            "right",
            "wrong",
        );
        assert_wins(
            &TrackRequest::from_query("Hair by Graham Central Station"),
            &tracks,
            "right",
            "wrong",
        );
        assert_wins(
            &TrackRequest::from_query("Holy Other - Yr Love"),
            &[
                t("wrong", "Lord, You're Holy", "Helen Baylor"),
                t("right", "Yr Love", "Holy Other"),
            ],
            "right",
            "wrong",
        );
    }

    #[test]
    fn free_text_without_artist_span_is_capped_at_weak() {
        let list = ranked(
            &TrackRequest::from_query("BADBADNOTGOOD Time Moves Slow"),
            &[t("x", "TIME MOVING SLOW", "¥$")],
        );
        assert!(list[0].confidence <= MatchConfidence::Weak, "{list:#?}");

        let list = ranked(
            &TrackRequest::from_query("Holy Other Yr Love"),
            &[t("y", "Lord, You're Holy", "Helen Baylor")],
        );
        assert_eq!(list[0].confidence, MatchConfidence::None, "{list:#?}");

        let list = ranked(
            &TrackRequest::from_query("Harto Falión evilgiane pray4me"),
            &[t("z", "Forever Young", "Toby Anbake")],
        );
        assert_eq!(list[0].confidence, MatchConfidence::None, "{list:#?}");
    }

    // --- versions, covers, noise ---------------------------------------------

    #[test]
    fn remaster_and_official_noise_is_exact() {
        let req = TrackRequest::from_artist_title("The Beatles", "Let It Be");
        for title in [
            "Let It Be - Remastered 2009",
            "Let It Be (Remastered 2015)",
            "Let It Be - 2011 Remaster",
            "Let It Be [Official Video]",
            "Let It Be (Official Audio) [Explicit]",
            "Let It Be (Single Version)",
            "Let It Be (Original Mix)",
        ] {
            let list = ranked(&req, &[t("a", title, "Beatles")]);
            assert_eq!(
                list[0].confidence,
                MatchConfidence::Exact,
                "{title}: {list:#?}"
            );
        }
    }

    #[test]
    fn covers_karaoke_and_slowed_lose_to_original() {
        let req = TrackRequest::from_artist_title("Sly & The Family Stone", "Thank You");
        let tracks = [
            t(
                "karaoke",
                "Thank You (Karaoke Version)",
                "Karaoke Hits Band",
            ),
            t("cover", "Thank You", "Funk Tribute Players"),
            t(
                "slowed",
                "Thank You (Slowed + Reverb)",
                "Sly & The Family Stone",
            ),
            t(
                "live",
                "Thank You (Live at Woodstock)",
                "Sly & The Family Stone",
            ),
            t("right", "Thank You", "Sly & The Family Stone"),
        ];
        let list = ranked(&req, &tracks);
        assert_eq!(list[0].video_id, "right", "{list:#?}");
        assert_eq!(list[0].confidence, MatchConfidence::Exact);
        assert_eq!(find(&list, "slowed").confidence, MatchConfidence::Version);
        assert_eq!(find(&list, "live").confidence, MatchConfidence::Version);
        assert!(find(&list, "karaoke").confidence <= MatchConfidence::Weak);
        assert!(find(&list, "cover").confidence <= MatchConfidence::Weak);
    }

    #[test]
    fn requested_version_is_exact() {
        let req = TrackRequest::from_artist_title("Teebs", "Why Not (Live)");
        let tracks = [
            t("studio", "Why Not", "Teebs"),
            t("live", "Why Not - Live", "Teebs"),
        ];
        let list = ranked(&req, &tracks);
        assert_eq!(list[0].video_id, "live", "{list:#?}");
        assert_eq!(list[0].confidence, MatchConfidence::Exact);

        let mut req = TrackRequest::from_artist_title("Teebs", "Why Not");
        req.allow_versions = true;
        let list = ranked(&req, &[t("remix", "Why Not (Remix)", "Teebs")]);
        assert_eq!(list[0].confidence, MatchConfidence::Exact);
    }

    #[test]
    fn sped_up_and_nightcore_in_title_are_versions() {
        let req = TrackRequest::from_artist_title("Vince Staples", "Norf Norf");
        let list = ranked(&req, &[t("a", "Norf Norf sped up", "Vince Staples")]);
        assert_eq!(list[0].confidence, MatchConfidence::Version, "{list:#?}");
        let list = ranked(&req, &[t("b", "Norf Norf (Nightcore)", "Nightcore Hub")]);
        assert!(list[0].confidence <= MatchConfidence::Weak);
    }

    #[test]
    fn video_titles_with_artist_dash_title() {
        let req = TrackRequest::from_artist_title("Vince Staples", "Norf Norf");
        let list = rank_tracks(
            &req,
            &[t(
                "v",
                "Vince Staples - Norf Norf (Official Music Video)",
                "VinceStaplesVEVO",
            )],
            CandidateSource::Videos,
        );
        assert_eq!(list[0].confidence, MatchConfidence::Exact, "{list:#?}");
    }

    #[test]
    fn upload_with_artist_only_in_title_is_weak() {
        let tracks = [
            t("upload", "weird fishes - radiohead", "Aiden Kroll"),
            t("right", "Weird Fishes / Arpeggi", "Radiohead"),
        ];
        assert_wins(&TrackRequest::from_query("Radiohead Weird Fishes"), &tracks, "right", "upload");
        assert_wins(
            &TrackRequest::from_artist_title("Radiohead", "Weird Fishes"),
            &tracks,
            "right",
            "upload",
        );
        let list = ranked(
            &TrackRequest::from_artist_title("Radiohead", "Weird Fishes"),
            &[t("u2", "Radiohead - Weird Fishes", "Some Fan")],
        );
        assert_eq!(list[0].confidence, MatchConfidence::Weak, "{list:#?}");
    }

    #[test]
    fn the_prefix_and_ampersand_tolerance() {
        let req = TrackRequest::from_artist_title("Beatles", "Me & My Monkey");
        let list = ranked(&req, &[t("a", "Me and My Monkey", "The Beatles")]);
        assert_eq!(list[0].confidence, MatchConfidence::Exact, "{list:#?}");
    }

    #[test]
    fn request_mentions_version_detects_markers() {
        assert!(request_mentions_version(&TrackRequest::from_artist_title("Teebs", "Why Not (Live)")));
        assert!(request_mentions_version(&TrackRequest::from_query("Teebs Why Not remix")));
        assert!(!request_mentions_version(&TrackRequest::from_artist_title("Teebs", "Why Not")));
        assert!(!request_mentions_version(&TrackRequest::from_query("Live Forever Oasis")));
    }

    #[test]
    fn titles_ending_in_version_words_still_match() {
        for (artist, title) in [
            ("Oasis", "Long Live"),
            ("Tom Misch", "Let Me Live"),
            ("Steely Dan", "Grand Piano"),
            ("Bruce Springsteen", "Take Cover"),
            ("Herbie Hancock", "Jam Session"),
        ] {
            let req = TrackRequest::from_artist_title(artist, title);
            let list = ranked(&req, &[t("a", title, artist)]);
            assert_eq!(list[0].confidence, MatchConfidence::Exact, "{title}: {list:#?}");
            let q = TrackRequest::from_query(format!("{artist} {title}"));
            let list = ranked(&q, &[t("a", title, artist)]);
            assert_eq!(list[0].confidence, MatchConfidence::Exact, "query {title}: {list:#?}");
        }
        // ...while a trailing version word can still ask for that version.
        let q = TrackRequest::from_query("Teebs Why Not live");
        let list = ranked(&q, &[t("studio", "Why Not", "Teebs"), t("live", "Why Not - Live", "Teebs")]);
        assert_eq!(list[0].video_id, "live", "{list:#?}");
        assert_eq!(list[0].confidence, MatchConfidence::Exact);
        assert_eq!(find(&list, "studio").confidence, MatchConfidence::Version);
    }

    #[test]
    fn canonical_qualified_versions_are_noise() {
        let req = TrackRequest::from_artist_title("The Kinks", "Lola");
        for title in [
            "Lola (Remastered Version)",
            "Lola (Mono Version)",
            "Lola (Stereo Mix)",
            "Lola (Radio Edit)",
            "Lola (Explicit Version)",
            "Lola (Album Version)",
            "Lola (Single Edit)",
            "Lola - 2014 Remastered Version",
        ] {
            let list = ranked(&req, &[t("a", title, "The Kinks")]);
            assert_eq!(list[0].confidence, MatchConfidence::Exact, "{title}: {list:#?}");
        }
        for title in ["Lola (Live Version)", "Lola (Extended Mix)", "Lola (Edit)", "Lola (Club Mix)"] {
            let list = ranked(&req, &[t("a", title, "The Kinks")]);
            assert_eq!(list[0].confidence, MatchConfidence::Version, "{title}: {list:#?}");
        }
    }

    #[test]
    fn requested_artist_is_compared_whole() {
        let cases = [
            ("Earth, Wind & Fire", "September", "Earth, Wind & Fire"),
            ("The The", "This Is the Day", "The The"),
            ("Simon & Garfunkel", "The Boxer", "Simon & Garfunkel"),
        ];
        for (artist, title, credit) in cases {
            let req = TrackRequest::from_artist_title(artist, title);
            let list = ranked(&req, &[t("a", title, credit)]);
            assert_eq!(list[0].confidence, MatchConfidence::Exact, "{artist}: {list:#?}");
        }
        // Parts of a group name are not the group.
        let req = TrackRequest::from_artist_title("Simon & Garfunkel", "The Boxer");
        let list = ranked(&req, &[t("a", "The Boxer", "Garfunkel")]);
        assert!(list[0].confidence <= MatchConfidence::Weak, "{list:#?}");
        let req = TrackRequest::from_artist_title("Earth, Wind & Fire", "September");
        let list = ranked(&req, &[t("a", "September", "Wind")]);
        assert!(list[0].confidence <= MatchConfidence::Weak, "{list:#?}");
        // Requested collab: the primary artist is enough.
        let req = TrackRequest::from_artist_title("Vince Staples feat. Kilo Kish", "Norf Norf");
        let list = ranked(&req, &[t("a", "Norf Norf", "Vince Staples")]);
        assert_eq!(list[0].confidence, MatchConfidence::Exact, "{list:#?}");
        let req = TrackRequest::from_artist_title("Earl Sweatshirt & Vince Staples", "Hive");
        let list = ranked(&req, &[t("a", "Hive", "Earl Sweatshirt, Vince Staples & Casey Veggies")]);
        assert_eq!(list[0].confidence, MatchConfidence::Exact, "{list:#?}");
    }

    #[test]
    fn artist_plus_query_treats_query_as_title() {
        let req = TrackRequest {
            artist: Some("Teebs".into()),
            query: Some("Why Not".into()),
            ..Default::default()
        };
        let n = req.normalized();
        assert_eq!(n.title.as_deref(), Some("Why Not"));
        assert!(n.query.is_none());
        let mut fake = Fake::default();
        fake.songs.insert(
            "Teebs Why Not".into(),
            vec![t("wrong", "Why Not Me", "Flying Lotus"), t("right", "Why Not", "Teebs")],
        );
        let res = resolve_track_request_with(&fake, &req);
        assert_eq!(res.best.unwrap().video_id, "right");
        assert_eq!(res.confidence, MatchConfidence::Exact);
    }

    #[test]
    fn partial_artist_is_weak() {
        let req = TrackRequest::from_artist_title("Harrison", "Recently");
        let list = ranked(&req, &[t("a", "Recently", "George Harrison")]);
        assert_eq!(list[0].confidence, MatchConfidence::Weak, "{list:#?}");
    }

    #[test]
    fn confidence_serializes_lowercase() {
        for (c, s) in [
            (MatchConfidence::Exact, "\"exact\""),
            (MatchConfidence::Version, "\"version\""),
            (MatchConfidence::Weak, "\"weak\""),
            (MatchConfidence::None, "\"none\""),
        ] {
            assert_eq!(serde_json::to_string(&c).unwrap(), s);
        }
        let req: TrackRequest = serde_json::from_str(r#"{"query":"x"}"#).unwrap();
        assert!(!req.allow_versions);
    }

    // --- resolver with a fake source -----------------------------------------

    #[derive(Default)]
    struct Fake {
        songs: HashMap<String, Vec<Track>>,
        videos: HashMap<String, Vec<Track>>,
        artists: HashMap<String, Vec<BrowseSummary>>,
        pages: HashMap<String, Vec<Track>>,
        calls: Mutex<Vec<String>>,
    }

    impl Fake {
        fn log(&self, call: String) {
            self.calls.lock().unwrap().push(call);
        }
        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl TrackSource for Fake {
        fn search_songs(&self, q: &str) -> Result<Vec<Track>, String> {
            self.log(format!("songs:{q}"));
            Ok(self.songs.get(q).cloned().unwrap_or_default())
        }
        fn search_videos(&self, q: &str) -> Result<Vec<Track>, String> {
            self.log(format!("videos:{q}"));
            Ok(self.videos.get(q).cloned().unwrap_or_default())
        }
        fn search_artists(&self, q: &str) -> Result<Vec<BrowseSummary>, String> {
            self.log(format!("artists:{q}"));
            Ok(self.artists.get(q).cloned().unwrap_or_default())
        }
        fn artist_tracks(&self, a: &BrowseSummary, _: Option<&str>) -> Result<Vec<Track>, String> {
            self.log(format!("page:{}", a.browse_id));
            Ok(self.pages.get(&a.browse_id).cloned().unwrap_or_default())
        }
    }

    #[test]
    fn resolver_stops_after_exact_songs_hit() {
        let mut fake = Fake::default();
        fake.songs.insert(
            "Vince Staples Norf Norf".into(),
            vec![
                t("wrong", "Hive", "Earl Sweatshirt"),
                t("right", "Norf Norf", "Vince Staples"),
            ],
        );
        let res = resolve_track_request_with(
            &fake,
            &TrackRequest::from_artist_title("Vince Staples", "Norf Norf"),
        );
        assert_eq!(res.best.as_ref().unwrap().video_id, "right");
        assert_eq!(res.confidence, MatchConfidence::Exact);
        assert_eq!(res.searched, vec!["songs: Vince Staples Norf Norf"]);
        assert_eq!(res.alternatives.len(), 1);
    }

    #[test]
    fn resolver_falls_back_to_artist_page() {
        let mut fake = Fake::default();
        fake.songs.insert(
            "Holy Other Yr Love".into(),
            vec![t("wrong", "Lord, You're Holy", "Helen Baylor")],
        );
        fake.artists.insert(
            "Holy Other".into(),
            vec![
                artist_summary("UCx", "Holy Others Choir"),
                artist_summary("UChoV", "Holy Other"),
            ],
        );
        fake.pages.insert(
            "UChoV".into(),
            vec![
                t("tw", "Touch", "Holy Other"),
                t("right", "Yr Love", "Holy Other"),
            ],
        );
        let res = resolve_track_request_with(
            &fake,
            &TrackRequest::from_artist_title("Holy Other", "Yr Love"),
        );
        let best = res.best.as_ref().unwrap();
        assert_eq!(best.video_id, "right", "{res:#?}");
        assert_eq!(res.confidence, MatchConfidence::Exact);
        assert_eq!(best.source, CandidateSource::ArtistPage);
        assert_eq!(
            fake.calls(),
            vec![
                "songs:Holy Other Yr Love",
                "artists:Holy Other",
                "page:UChoV"
            ]
        );
    }

    #[test]
    fn resolver_free_text_uses_artist_search_split() {
        let mut fake = Fake::default();
        fake.songs.insert(
            "Teebs Why Not".into(),
            vec![t("wrong", "Why Not Me", "Flying Lotus")],
        );
        fake.artists.insert(
            "Teebs Why Not".into(),
            vec![artist_summary("UCteebs", "Teebs")],
        );
        fake.pages
            .insert("UCteebs".into(), vec![t("right", "Why Not", "Teebs")]);
        let res = resolve_track_request_with(&fake, &TrackRequest::from_query("Teebs Why Not"));
        assert_eq!(res.best.as_ref().unwrap().video_id, "right", "{res:#?}");
        assert_eq!(res.confidence, MatchConfidence::Exact);
    }

    #[test]
    fn resolver_free_text_uses_credit_from_songs() {
        let mut fake = Fake::default();
        fake.songs.insert(
            "Harrison Recently".into(),
            vec![
                t("wrong", "Just Go Away", "Blondie"),
                ta("other", "Vitamin C", "Harrison", "UCharr"),
            ],
        );
        fake.pages
            .insert("UCharr".into(), vec![t("right", "Recently", "Harrison")]);
        let res = resolve_track_request_with(&fake, &TrackRequest::from_query("Harrison Recently"));
        assert_eq!(res.best.as_ref().unwrap().video_id, "right", "{res:#?}");
        assert!(!fake.calls().iter().any(|c| c.starts_with("artists:")));
    }

    #[test]
    fn resolver_reports_none_when_nothing_plausible() {
        let mut fake = Fake::default();
        fake.songs.insert(
            "Harto Falión pray4me".into(),
            vec![t("wrong", "Forever Young", "Toby Anbake")],
        );
        let res = resolve_track_request_with(
            &fake,
            &TrackRequest::from_artist_title("Harto Falión", "pray4me"),
        );
        assert!(res.best.is_none(), "{res:#?}");
        assert_eq!(res.confidence, MatchConfidence::None);
        assert_eq!(res.alternatives.len(), 1);
        let searches = fake
            .calls()
            .iter()
            .filter(|c| !c.starts_with("page:"))
            .count();
        assert!(searches <= 3, "{:?}", fake.calls());
    }

    #[test]
    fn batch_preserves_order() {
        let mut fake = Fake::default();
        fake.songs.insert("Aa x".into(), vec![t("1", "x", "Aa")]);
        fake.songs.insert("Bb y".into(), vec![t("2", "y", "Bb")]);
        fake.songs.insert("Cc z".into(), vec![t("3", "z", "Cc")]);
        let reqs = vec![
            TrackRequest::from_artist_title("Aa", "x"),
            TrackRequest::from_artist_title("Bb", "y"),
            TrackRequest::from_artist_title("Cc", "z"),
        ];
        let out = resolve_track_requests_with(&fake, &reqs, 3);
        let ids: Vec<&str> = out
            .iter()
            .map(|r| r.best.as_ref().unwrap().video_id.as_str())
            .collect();
        assert_eq!(ids, vec!["1", "2", "3"]);
    }

    #[test]
    fn resolver_skips_videos_once_a_version_is_found() {
        let mut fake = Fake::default();
        fake.songs.insert(
            "Teebs Why Not".into(),
            vec![t("live", "Why Not (Live)", "Teebs")],
        );
        fake.artists.insert("Teebs".into(), vec![artist_summary("UCteebs", "Teebs")]);
        let res = resolve_track_request_with(&fake, &TrackRequest::from_artist_title("Teebs", "Why Not"));
        assert_eq!(res.confidence, MatchConfidence::Version);
        assert!(!fake.calls().iter().any(|c| c.starts_with("videos:")), "{:?}", fake.calls());
    }

    struct FailingSongs(Fake);

    impl TrackSource for FailingSongs {
        fn search_songs(&self, _q: &str) -> Result<Vec<Track>, String> {
            Err("rate limited".to_string())
        }
        fn search_videos(&self, q: &str) -> Result<Vec<Track>, String> {
            self.0.search_videos(q)
        }
        fn search_artists(&self, q: &str) -> Result<Vec<BrowseSummary>, String> {
            self.0.search_artists(q)
        }
        fn artist_tracks(&self, a: &BrowseSummary, h: Option<&str>) -> Result<Vec<Track>, String> {
            self.0.artist_tracks(a, h)
        }
    }

    #[test]
    fn artist_scoped_search_keeps_page_tracks_when_songs_search_fails() {
        let mut fake = Fake::default();
        fake.artists.insert("Teebs".into(), vec![artist_summary("UCteebs", "Teebs")]);
        fake.pages.insert("UCteebs".into(), vec![t("a", "Arthur's Birthday", "Teebs")]);
        let out = search_artist_tracks_with(&FailingSongs(fake), "Teebs", Some("Why Not")).unwrap();
        assert_eq!(out.tracks.len(), 1);
        assert!(out.searched.iter().any(|s| s.contains("rate limited")));
        assert!(search_artist_tracks_with(&FailingSongs(Fake::default()), "Teebs", Some("x")).is_err());
    }

    #[test]
    fn artist_scoped_search_filters_to_artist() {
        let mut fake = Fake::default();
        fake.artists
            .insert("Teebs".into(), vec![artist_summary("UCteebs", "Teebs")]);
        fake.pages
            .insert("UCteebs".into(), vec![t("a", "Arthur's Birthday", "Teebs")]);
        fake.songs.insert(
            "Teebs Why Not".into(),
            vec![
                t("fl", "Why Not Me", "Flying Lotus"),
                t("right", "Why Not", "Teebs"),
            ],
        );
        let out = search_artist_tracks_with(&fake, "Teebs", Some("Why Not")).unwrap();
        assert_eq!(out.tracks[0].video_id, "right");
        assert!(out.tracks.iter().all(|t| t.artist == "Teebs"));
    }
}
