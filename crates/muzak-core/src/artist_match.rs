use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::models::{BrowseKind, MusicProvider, SearchFilter, SearchResults, ShelfItem, Track};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SearchLikedMatches {
    pub heading: String,
    pub tracks: Vec<Track>,
}

fn is_combining_diacritic(ch: char) -> bool {
    matches!(
        ch,
        '\u{0300}'..='\u{036F}'
            | '\u{1AB0}'..='\u{1AFF}'
            | '\u{1DC0}'..='\u{1DFF}'
            | '\u{20D0}'..='\u{20FF}'
            | '\u{FE20}'..='\u{FE2F}'
    )
}

fn fold_latin_lower(ch: char) -> Option<&'static str> {
    match ch {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' => Some("a"),
        'æ' => Some("ae"),
        'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' => Some("c"),
        'ď' | 'đ' | 'ð' => Some("d"),
        'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' => Some("e"),
        'ĝ' | 'ğ' | 'ġ' | 'ģ' => Some("g"),
        'ĥ' | 'ħ' => Some("h"),
        'ì' | 'í' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' => Some("i"),
        'ĳ' => Some("ij"),
        'ĵ' => Some("j"),
        'ķ' => Some("k"),
        'ĺ' | 'ļ' | 'ľ' | 'ŀ' | 'ł' => Some("l"),
        'ñ' | 'ń' | 'ņ' | 'ň' => Some("n"),
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ŏ' | 'ő' => Some("o"),
        'œ' => Some("oe"),
        'ŕ' | 'ŗ' | 'ř' => Some("r"),
        'ś' | 'ŝ' | 'ş' | 'š' | 'ș' => Some("s"),
        'ß' => Some("ss"),
        'ţ' | 'ť' | 'ŧ' | 'ț' => Some("t"),
        'þ' => Some("th"),
        'ù' | 'ú' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' => Some("u"),
        'ŵ' => Some("w"),
        'ý' | 'ÿ' | 'ŷ' => Some("y"),
        'ź' | 'ż' | 'ž' => Some("z"),
        _ => None,
    }
}

pub fn normalize_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut pending_space = false;
    for ch in raw.chars() {
        if is_combining_diacritic(ch) {
            continue;
        }
        if ch.is_alphanumeric() {
            if pending_space && !out.is_empty() {
                out.push(' ');
            }
            pending_space = false;
            for lower in ch.to_lowercase() {
                if is_combining_diacritic(lower) {
                    continue;
                }
                if let Some(folded) = fold_latin_lower(lower) {
                    out.push_str(folded);
                } else {
                    out.push(lower);
                }
            }
        } else if !out.is_empty() {
            pending_space = true;
        }
    }
    out
}

pub fn artist_key_matches_query(key: &str, norm_query: &str) -> bool {
    let q_len = norm_query.chars().count();
    if q_len < 2 || key.is_empty() {
        return false;
    }
    if q_len == 2 {
        return key == norm_query || key.split_whitespace().any(|word| word == norm_query);
    }
    key == norm_query
        || key.starts_with(norm_query)
        || key
            .split_whitespace()
            .any(|word| word.starts_with(norm_query))
}

pub(crate) fn split_bracketed_groups_tagged(raw: &str) -> Vec<(&str, bool)> {
    let mut groups = Vec::new();
    let mut start = 0usize;
    let bytes = raw.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let open = bytes[i];
        if open == b'(' || open == b'[' {
            let close = if open == b'(' { ')' } else { ']' };
            if let Some(rel_end) = raw[i + 1..].find(close) {
                let end = i + 1 + rel_end;
                let before = raw[start..i].trim();
                if !before.is_empty() {
                    groups.push((before, false));
                }
                let inside = raw[i + 1..end].trim();
                if !inside.is_empty() {
                    groups.push((inside, true));
                }
                i = end + 1;
                start = i;
                continue;
            }
        }
        i += 1;
    }
    let tail = raw[start..].trim();
    if !tail.is_empty() {
        groups.push((tail, false));
    }
    groups
}

fn trim_credit_segment(seg: &str) -> &str {
    seg.trim_matches(|ch: char| ch.is_whitespace() || matches!(ch, ',' | ';' | '·' | '•'))
}

fn split_strong_keywords(piece: &str, strip_leading_with: bool) -> Vec<String> {
    let tokens: Vec<&str> = piece.split_whitespace().collect();
    if tokens.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    let mut idx = 0usize;
    while idx < tokens.len() {
        let tok = tokens[idx];
        let lower = tok.to_ascii_lowercase();
        let trimmed_kw = lower.trim_end_matches(':');
        let is_feat_kw = matches!(trimmed_kw, "feat." | "feat" | "ft." | "ft" | "featuring");
        let is_leading_kw = is_feat_kw || (strip_leading_with && trimmed_kw == "with");

        if current.is_empty() && is_leading_kw {
            idx += 1;
            continue;
        }
        if !current.is_empty() && idx + 1 < tokens.len() && is_feat_kw {
            let joined = current.join(" ");
            let trimmed = trim_credit_segment(&joined);
            if !trimmed.is_empty() {
                out.push(trimmed.to_string());
            }
            current.clear();
            idx += 1;
            continue;
        }
        current.push(tok);
        idx += 1;
    }
    if !current.is_empty() {
        let joined = current.join(" ");
        let trimmed = trim_credit_segment(&joined);
        if !trimmed.is_empty() {
            out.push(trimmed.to_string());
        }
    }
    out
}

fn split_spaced_slash(piece: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let chars: Vec<(usize, char)> = piece.char_indices().collect();
    for pos in 0..chars.len() {
        let (byte_idx, ch) = chars[pos];
        if ch == '/'
            && pos > 0
            && pos + 1 < chars.len()
            && chars[pos - 1].1.is_whitespace()
            && chars[pos + 1].1.is_whitespace()
        {
            let seg = piece[start..byte_idx].trim();
            if !seg.is_empty() {
                out.push(seg);
            }
            start = byte_idx + ch.len_utf8();
        }
    }
    let tail = piece[start..].trim();
    if !tail.is_empty() {
        out.push(tail);
    }
    out
}

fn split_weak_keywords(piece: &str) -> Vec<String> {
    let tokens: Vec<&str> = piece.split_whitespace().collect();
    if tokens.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    let mut idx = 0usize;
    while idx < tokens.len() {
        let tok = tokens[idx];
        let lower = tok.to_ascii_lowercase();
        let trimmed_kw = lower.trim_end_matches(':');
        let is_infix_kw = matches!(trimmed_kw, "x" | "vs." | "vs" | "with");

        if !current.is_empty() && idx + 1 < tokens.len() && is_infix_kw {
            let joined = current.join(" ");
            let trimmed = joined.trim();
            if !trimmed.is_empty() {
                out.push(trimmed.to_string());
            }
            current.clear();
            idx += 1;
            continue;
        }
        current.push(tok);
        idx += 1;
    }
    if !current.is_empty() {
        let joined = current.join(" ");
        let trimmed = joined.trim();
        if !trimmed.is_empty() {
            out.push(trimmed.to_string());
        }
    }
    out
}

fn split_weak_separators(piece: &str) -> Vec<String> {
    let mut out = Vec::new();
    for part in piece.split(['&', '×']) {
        for slash_part in split_spaced_slash(part) {
            for kw_part in split_weak_keywords(slash_part) {
                let trimmed = kw_part.trim();
                if !trimmed.is_empty() {
                    out.push(trimmed.to_string());
                }
            }
        }
    }
    out
}

struct StagedArtistCredits {
    strong_no_comma: Vec<String>,
    strong_with_comma: Vec<String>,
    weak: Vec<String>,
}

fn staged_artist_credits(raw: &str) -> StagedArtistCredits {
    let mut strong_no_comma_tagged: Vec<(String, bool)> = Vec::new();
    for (group, is_bracketed) in split_bracketed_groups_tagged(raw) {
        for seg in group.split(['·', '•', ';']) {
            let trimmed = seg.trim();
            if trimmed.is_empty() {
                continue;
            }
            for credit in split_strong_keywords(trimmed, is_bracketed) {
                if !credit.is_empty() {
                    strong_no_comma_tagged.push((credit, is_bracketed));
                }
            }
        }
    }

    let mut strong_with_comma = Vec::new();
    for (seg, is_bracketed) in &strong_no_comma_tagged {
        for comma_piece in seg.split(',') {
            let trimmed = comma_piece.trim();
            if trimmed.is_empty() {
                continue;
            }
            for credit in split_strong_keywords(trimmed, *is_bracketed) {
                if !credit.is_empty() {
                    strong_with_comma.push(credit);
                }
            }
        }
    }

    let mut weak = Vec::new();
    for seg in &strong_with_comma {
        for credit in split_weak_separators(seg) {
            if !credit.is_empty() {
                weak.push(credit);
            }
        }
    }

    StagedArtistCredits {
        strong_no_comma: strong_no_comma_tagged
            .into_iter()
            .map(|(s, _)| s)
            .collect(),
        strong_with_comma,
        weak,
    }
}

/// Split a credit string ("A, B & C feat. D") into display-cased artist
/// names, without normalizing them.
pub fn split_artist_credits(raw: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for credit in staged_artist_credits(raw).weak {
        let trimmed = credit.trim();
        if !trimmed.is_empty() && !out.iter().any(|seen| seen == trimmed) {
            out.push(trimmed.to_string());
        }
    }
    if out.is_empty() && !raw.trim().is_empty() {
        out.push(raw.trim().to_string());
    }
    out
}

pub fn artist_match_keys(raw: &str) -> Vec<String> {
    let mut keys = Vec::new();
    let mut push_unique = |candidate: &str| {
        let norm = normalize_text(candidate);
        if !norm.is_empty() && !keys.contains(&norm) {
            keys.push(norm);
        }
    };

    push_unique(raw);
    let staged = staged_artist_credits(raw);
    for seg in &staged.strong_no_comma {
        push_unique(seg);
    }
    for seg in &staged.strong_with_comma {
        push_unique(seg);
    }
    for seg in &staged.weak {
        push_unique(seg);
    }
    keys
}

pub fn track_matches_artist_exact(
    track: &Track,
    artist_browse_id: Option<(MusicProvider, &str)>,
    artist_name: &str,
) -> bool {
    if let Some((target_provider, raw_target_id)) = artist_browse_id {
        let target_id = raw_target_id.trim();
        if !target_id.is_empty()
            && track.provider == target_provider
            && track
                .artist_browse_id
                .as_deref()
                .map(str::trim)
                .is_some_and(|track_id| !track_id.is_empty() && track_id == target_id)
        {
            return true;
        }
    }

    let trimmed_name = artist_name.trim();
    if trimmed_name.chars().count() < 2 {
        return false;
    }
    let target_norm = normalize_text(trimmed_name);
    if target_norm.chars().count() < 2 {
        return false;
    }

    artist_match_keys(&track.artist)
        .iter()
        .any(|key| key == &target_norm)
}

pub fn canonical_video_id(track: &Track) -> &str {
    let trimmed = track.video_id.trim();
    if track.provider == MusicProvider::Spotify {
        trimmed.strip_prefix("spotify:track:").unwrap_or(trimmed)
    } else {
        trimmed
    }
}

pub fn dedupe_tracks_preserving_order<'a>(tracks: impl IntoIterator<Item = &'a Track>) -> Vec<Track> {
    let mut out = Vec::new();
    let mut seen_video_ids: HashSet<(MusicProvider, String)> = HashSet::new();
    let mut seen_title_artist: HashSet<(String, String)> = HashSet::new();

    for track in tracks {
        let vid = canonical_video_id(track);
        if !vid.is_empty() && !seen_video_ids.insert((track.provider, vid.to_string())) {
            continue;
        }
        let norm_title = normalize_text(&track.title);
        let norm_artist = normalize_text(&track.artist);
        if !norm_title.is_empty() && !seen_title_artist.insert((norm_title, norm_artist)) {
            continue;
        }
        out.push(track.clone());
    }
    out
}

fn unique_matching_credit(
    candidates: &[String],
    norm_query: &str,
    exact_only: bool,
) -> Option<(String, String)> {
    let mut matched: Option<(String, String)> = None;
    for candidate in candidates {
        let display = candidate.trim();
        let norm = normalize_text(display);
        if norm.is_empty() {
            continue;
        }
        let is_match = if exact_only {
            norm == norm_query
        } else {
            artist_key_matches_query(&norm, norm_query)
        };
        if !is_match {
            continue;
        }
        match &matched {
            None => matched = Some((norm, display.to_string())),
            Some((existing_norm, _)) if *existing_norm == norm => {}
            Some(_) => return None,
        }
    }
    matched
}

fn shared_credit_across_staged(
    staged_list: &[StagedArtistCredits],
    picker: impl Fn(&StagedArtistCredits) -> Option<(String, String)>,
) -> Option<String> {
    let mut shared_norm: Option<String> = None;
    let mut display_name: Option<String> = None;
    for staged in staged_list {
        let (norm, display) = picker(staged)?;
        match &shared_norm {
            None => {
                shared_norm = Some(norm);
                display_name = Some(display);
            }
            Some(existing) if *existing == norm => {}
            Some(_) => return None,
        }
    }
    display_name
}

pub fn single_matching_artist_name(tracks: &[Track], norm_query: &str) -> Option<String> {
    if tracks.is_empty() {
        return None;
    }
    let staged_list: Vec<StagedArtistCredits> = tracks
        .iter()
        .map(|track| staged_artist_credits(&track.artist))
        .collect();
    let is_multi_word_query = norm_query.contains(' ');

    if let Some(name) = shared_credit_across_staged(&staged_list, |s| {
        unique_matching_credit(&s.strong_no_comma, norm_query, true)
    }) {
        return Some(name);
    }
    if is_multi_word_query
        && let Some(name) = shared_credit_across_staged(&staged_list, |s| {
            unique_matching_credit(&s.strong_with_comma, norm_query, true)
        })
    {
        return Some(name);
    }
    if let Some(name) = shared_credit_across_staged(&staged_list, |s| {
        unique_matching_credit(&s.strong_no_comma, norm_query, false)
    }) {
        return Some(name);
    }
    if let Some(name) = shared_credit_across_staged(&staged_list, |s| {
        unique_matching_credit(&s.strong_with_comma, norm_query, false)
    }) {
        return Some(name);
    }

    shared_credit_across_staged(&staged_list, |s| {
        unique_matching_credit(&s.strong_no_comma, norm_query, true)
            .or_else(|| {
                is_multi_word_query
                    .then(|| unique_matching_credit(&s.strong_with_comma, norm_query, true))
                    .flatten()
            })
            .or_else(|| unique_matching_credit(&s.strong_no_comma, norm_query, false))
            .or_else(|| unique_matching_credit(&s.strong_with_comma, norm_query, false))
            .or_else(|| unique_matching_credit(&s.weak, norm_query, false))
    })
}

pub fn liked_songs_for_artist(
    liked_songs: &[Track],
    artist_browse_id: Option<(MusicProvider, &str)>,
    artist_name: &str,
) -> Vec<Track> {
    dedupe_tracks_preserving_order(
        liked_songs
            .iter()
            .filter(|track| track_matches_artist_exact(track, artist_browse_id, artist_name)),
    )
}

pub fn liked_matches_for_search(
    liked_songs: &[Track],
    results: &SearchResults,
) -> Option<SearchLikedMatches> {
    if !matches!(results.filter, SearchFilter::All | SearchFilter::Songs) {
        return None;
    }
    let trimmed_query = results.query.trim();
    if trimmed_query.chars().count() < 2 {
        return None;
    }
    let norm_query = normalize_text(trimmed_query);
    if norm_query.chars().count() < 2 {
        return None;
    }

    let top_artist: Option<(MusicProvider, &str, &str)> = match &results.top_result {
        Some(ShelfItem::Browse(b))
            if b.kind == BrowseKind::Artist && !b.title.trim().is_empty() =>
        {
            Some((b.provider, b.browse_id.as_str(), b.title.as_str()))
        }
        None => results.artists.first().and_then(|a| {
            let norm_title = normalize_text(&a.title);
            if !norm_title.is_empty() && artist_key_matches_query(&norm_title, &norm_query) {
                Some((a.provider, a.browse_id.as_str(), a.title.as_str()))
            } else {
                None
            }
        }),
        Some(_) => None,
    };

    let tracks = dedupe_tracks_preserving_order(liked_songs.iter().filter(|track| {
        let matched_top_artist =
            top_artist.is_some_and(|(artist_provider, artist_id, artist_name)| {
                track_matches_artist_exact(track, Some((artist_provider, artist_id)), artist_name)
            });
        if matched_top_artist {
            return true;
        }
        artist_match_keys(&track.artist)
            .iter()
            .any(|key| artist_key_matches_query(key, &norm_query))
    }));

    if tracks.is_empty() {
        return None;
    }

    let heading = if let Some((artist_provider, artist_id, artist_name)) = top_artist
        && tracks.iter().all(|track| {
            track_matches_artist_exact(track, Some((artist_provider, artist_id)), artist_name)
        }) {
        format!("Liked by {}", artist_name.trim())
    } else if let Some(single_artist) = single_matching_artist_name(&tracks, &norm_query) {
        format!("Liked by {single_artist}")
    } else {
        "Liked Songs".to_string()
    };

    Some(SearchLikedMatches { heading, tracks })
}

pub fn is_track_in_list(track: &Track, list: &[Track]) -> bool {
    let track_vid = canonical_video_id(track);
    let track_title = normalize_text(&track.title);
    let track_artist = normalize_text(&track.artist);
    list.iter().any(|candidate| {
        let cand_vid = canonical_video_id(candidate);
        if track.provider == candidate.provider
            && !track_vid.is_empty()
            && !cand_vid.is_empty()
            && track_vid == cand_vid
        {
            return true;
        }
        !track_title.is_empty()
            && normalize_text(&candidate.title) == track_title
            && normalize_text(&candidate.artist) == track_artist
    })
}
