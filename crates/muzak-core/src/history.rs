use std::collections::HashSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::models::{HistorySection, MusicProvider, Track};

pub const MAX_LOCAL_HISTORY: usize = 200;

const SECS_PER_DAY: u64 = 86_400;
const SECS_PER_TWO_DAYS: u64 = 172_800;
const SECS_PER_WEEK: u64 = 604_800;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LocalPlayEntry {
    pub played_at_epoch_secs: u64,
    pub track: Track,
}

pub fn history_path() -> PathBuf {
    let home = std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join(".config")
        .join("youtube-rune")
        .join("history.json")
}

pub fn history_path_in(dir: &Path) -> PathBuf {
    dir.join("history.json")
}

pub fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn load_local_history() -> Vec<LocalPlayEntry> {
    load_local_history_from(&history_path())
}

pub fn load_local_history_from(path: &Path) -> Vec<LocalPlayEntry> {
    let Ok(raw) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(parsed) = serde_json::from_str::<Vec<LocalPlayEntry>>(&raw) else {
        return Vec::new();
    };

    let mut seen = HashSet::new();
    let mut entries = Vec::with_capacity(parsed.len().min(MAX_LOCAL_HISTORY));
    for mut entry in parsed {
        let video_id = entry.track.video_id.trim().to_string();
        if video_id.is_empty() {
            continue;
        }
        entry.track.video_id = video_id.clone();
        if seen.insert((entry.track.provider, video_id)) {
            entries.push(entry);
            if entries.len() >= MAX_LOCAL_HISTORY {
                break;
            }
        }
    }
    entries
}

pub fn save_local_history(entries: &[LocalPlayEntry]) -> Result<(), String> {
    save_local_history_to(&history_path(), entries)
}

pub fn save_local_history_to(path: &Path, entries: &[LocalPlayEntry]) -> Result<(), String> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|err| {
            format!(
                "Failed to create config directory {}: {err}",
                parent.display()
            )
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(parent, fs::Permissions::from_mode(0o700)).map_err(|err| {
                format!(
                    "Failed to set permissions on config directory {}: {err}",
                    parent.display()
                )
            })?;
        }
    }

    let capped = &entries[..entries.len().min(MAX_LOCAL_HISTORY)];
    let json = serde_json::to_string_pretty(capped)
        .map_err(|err| format!("Failed to serialize history: {err}"))?;

    static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = path.with_extension(format!("tmp.{}.{seq}", std::process::id()));

    #[cfg(unix)]
    {
        use std::io::Write as _;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp_path)
            .map_err(|err| format!("Failed to open {}: {err}", tmp_path.display()))?;
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|err| {
                let _ = fs::remove_file(&tmp_path);
                format!(
                    "Failed to set permissions on {}: {err}",
                    tmp_path.display()
                )
            })?;
        if let Err(err) = file
            .write_all(json.as_bytes())
            .and_then(|()| file.sync_all())
        {
            drop(file);
            let _ = fs::remove_file(&tmp_path);
            return Err(format!("Failed to write {}: {err}", tmp_path.display()));
        }
    }

    #[cfg(not(unix))]
    {
        use std::io::Write as _;

        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .map_err(|err| format!("Failed to open {}: {err}", tmp_path.display()))?;
        if let Err(err) = file
            .write_all(json.as_bytes())
            .and_then(|()| file.sync_all())
        {
            drop(file);
            let _ = fs::remove_file(&tmp_path);
            return Err(format!("Failed to write {}: {err}", tmp_path.display()));
        }
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("Failed to commit {}: {err}", path.display()));
    }

    Ok(())
}

pub fn clear_local_history() -> Result<(), String> {
    clear_local_history_at(&history_path())
}

pub fn clear_local_history_at(path: &Path) -> Result<(), String> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("Failed to remove {}: {err}", path.display())),
    }
}

pub fn record_local_play(entries: &mut Vec<LocalPlayEntry>, mut track: Track, now_epoch_secs: u64) {
    let trimmed_id = track.video_id.trim();
    if trimmed_id.is_empty() {
        return;
    }
    if trimmed_id.len() != track.video_id.len() {
        track.video_id = trimmed_id.to_string();
    }

    let mut previous_track: Option<Track> = None;
    entries.retain(|existing| {
        if existing.track.provider == track.provider
            && existing.track.video_id.trim() == track.video_id
        {
            if previous_track.is_none() {
                previous_track = Some(existing.track.clone());
            }
            false
        } else {
            true
        }
    });

    if let Some(prev) = previous_track {
        backfill_track_metadata(&mut track, prev);
    }

    entries.insert(
        0,
        LocalPlayEntry {
            played_at_epoch_secs: now_epoch_secs,
            track,
        },
    );
    entries.truncate(MAX_LOCAL_HISTORY);
}

fn backfill_track_metadata(track: &mut Track, fallback: Track) {
    if track.title.trim().is_empty() && !fallback.title.trim().is_empty() {
        track.title = fallback.title;
    }
    if track.artist.trim().is_empty() && !fallback.artist.trim().is_empty() {
        track.artist = fallback.artist;
    }
    merge_opt_string(&mut track.artist_browse_id, fallback.artist_browse_id);
    merge_opt_string(&mut track.album, fallback.album);
    merge_opt_string(&mut track.album_browse_id, fallback.album_browse_id);
    merge_opt_string(&mut track.duration_text, fallback.duration_text);
    if track.duration_secs.is_none() {
        track.duration_secs = fallback.duration_secs;
    }
    merge_opt_string(&mut track.thumbnail_url, fallback.thumbnail_url);
    merge_opt_string(&mut track.playlist_id, fallback.playlist_id);
}

fn merge_opt_string(current: &mut Option<String>, fallback: Option<String>) {
    if current.as_deref().is_none_or(|s| s.trim().is_empty())
        && fallback.as_deref().is_some_and(|s| !s.trim().is_empty())
    {
        *current = fallback;
    }
}

pub fn sync_like_in_local_history(
    entries: &mut [LocalPlayEntry],
    provider: MusicProvider,
    video_id: &str,
    liked: bool,
) -> bool {
    let mut changed = false;
    for entry in entries.iter_mut() {
        if entry.track.provider == provider
            && entry.track.video_id == video_id
            && entry.track.is_liked != liked
        {
            entry.track.is_liked = liked;
            changed = true;
        }
    }
    changed
}

pub fn merge_history_sections(
    local: &[LocalPlayEntry],
    cloud: &[HistorySection],
    now_epoch_secs: u64,
) -> Vec<HistorySection> {
    let mut today = Vec::new();
    let mut yesterday = Vec::new();
    let mut this_week = Vec::new();
    let mut earlier = Vec::new();
    let mut seen_local = HashSet::new();

    for entry in local {
        let video_id = entry.track.video_id.trim();
        if video_id.is_empty() || !seen_local.insert((entry.track.provider, video_id.to_string())) {
            continue;
        }
        let age = now_epoch_secs.saturating_sub(entry.played_at_epoch_secs);
        if age < SECS_PER_DAY {
            today.push(entry.track.clone());
        } else if age < SECS_PER_TWO_DAYS {
            yesterday.push(entry.track.clone());
        } else if age < SECS_PER_WEEK {
            this_week.push(entry.track.clone());
        } else {
            earlier.push(entry.track.clone());
        }
    }

    let mut sections: Vec<HistorySection> = cloud
        .iter()
        .filter_map(|section| {
            let tracks = collapse_consecutive_tracks(
                section
                    .tracks
                    .iter()
                    .filter(|track| !track.video_id.trim().is_empty())
                    .cloned(),
            );
            if tracks.is_empty() {
                None
            } else {
                Some(HistorySection {
                    title: section.title.clone(),
                    tracks,
                })
            }
        })
        .collect();

    if sections.is_empty() {
        let mut out = Vec::new();
        for (title, tracks) in [
            ("Today", today),
            ("Yesterday", yesterday),
            ("This week", this_week),
            ("Earlier", earlier),
        ] {
            let tracks = collapse_consecutive_tracks(tracks);
            if !tracks.is_empty() {
                out.push(HistorySection {
                    title: title.to_string(),
                    tracks,
                });
            }
        }
        return out;
    }

    for (bucket_title, bucket_tracks) in [
        ("Today", today),
        ("Yesterday", yesterday),
        ("This week", this_week),
    ] {
        if bucket_tracks.is_empty() {
            continue;
        }

        if let Some(section) = sections
            .iter_mut()
            .find(|s| s.title.trim().eq_ignore_ascii_case(bucket_title))
        {
            let mut merged = bucket_tracks;
            let local_positions: std::collections::HashMap<(MusicProvider, String), usize> = merged
                .iter()
                .enumerate()
                .map(|(idx, track)| ((track.provider, track.video_id.trim().to_string()), idx))
                .collect();
            for track in section.tracks.drain(..) {
                let key = (track.provider, track.video_id.trim().to_string());
                if let Some(&local_idx) = local_positions.get(&key) {
                    backfill_track_metadata(&mut merged[local_idx], track);
                } else {
                    merged.push(track);
                }
            }
            section.tracks = collapse_consecutive_tracks(merged);
        } else {
            let insert_idx = natural_insert_index(&sections, bucket_title);
            sections.insert(
                insert_idx,
                HistorySection {
                    title: bucket_title.to_string(),
                    tracks: collapse_consecutive_tracks(bucket_tracks),
                },
            );
        }
    }

    if !earlier.is_empty() {
        let existing_ids: HashSet<(MusicProvider, String)> = sections
            .iter()
            .flat_map(|section| section.tracks.iter())
            .map(|track| (track.provider, track.video_id.trim().to_string()))
            .collect();
        let remaining_earlier: Vec<Track> = earlier
            .into_iter()
            .filter(|track| {
                !existing_ids.contains(&(track.provider, track.video_id.trim().to_string()))
            })
            .collect();

        if !remaining_earlier.is_empty() {
            if let Some(section) = sections
                .iter_mut()
                .find(|s| s.title.trim().eq_ignore_ascii_case("Earlier"))
            {
                let mut merged = remaining_earlier;
                merged.append(&mut section.tracks);
                section.tracks = collapse_consecutive_tracks(merged);
            } else {
                sections.push(HistorySection {
                    title: "Earlier".to_string(),
                    tracks: collapse_consecutive_tracks(remaining_earlier),
                });
            }
        }
    }

    sections.retain(|section| !section.tracks.is_empty());
    sections
}

fn natural_insert_index(sections: &[HistorySection], bucket_title: &str) -> usize {
    let find_after = |title: &str| {
        sections
            .iter()
            .position(|s| s.title.trim().eq_ignore_ascii_case(title))
            .map(|idx| idx + 1)
    };

    if bucket_title.eq_ignore_ascii_case("Today") {
        0
    } else if bucket_title.eq_ignore_ascii_case("Yesterday") {
        find_after("Today").unwrap_or(0)
    } else if bucket_title.eq_ignore_ascii_case("This week") {
        let after_today = find_after("Today").unwrap_or(0);
        let after_yesterday = find_after("Yesterday").unwrap_or(0);
        after_today.max(after_yesterday)
    } else {
        sections.len()
    }
}

fn collapse_consecutive_tracks(tracks: impl IntoIterator<Item = Track>) -> Vec<Track> {
    let mut out: Vec<Track> = Vec::new();
    for track in tracks {
        if out.last().is_some_and(|prev| {
            prev.provider == track.provider && prev.video_id.trim() == track.video_id.trim()
        }) {
            continue;
        }
        out.push(track);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_track(id: &str, title: &str, artist: &str) -> Track {
        sample_track_with_provider(MusicProvider::YouTubeMusic, id, title, artist)
    }

    fn sample_track_with_provider(
        provider: MusicProvider,
        id: &str,
        title: &str,
        artist: &str,
    ) -> Track {
        Track {
            provider,
            video_id: id.to_string(),
            title: title.to_string(),
            artist: artist.to_string(),
            artist_browse_id: None,
            album: Some(format!("Album {id}")),
            album_browse_id: None,
            duration_text: Some("3:30".to_string()),
            duration_secs: Some(210.0),
            thumbnail_url: Some(format!("https://img.example/{id}.jpg")),
            playlist_id: Some(format!("PL_{id}")),
            set_video_id: None,
            is_liked: false,
        }
    }

    #[test]
    fn record_local_play_deduplicates_moves_to_top_and_preserves_metadata() {
        let mut entries = Vec::new();
        record_local_play(&mut entries, sample_track("v1", "First", "Artist 1"), 100);
        record_local_play(&mut entries, sample_track("v2", "Second", "Artist 2"), 200);

        // Re-play v1 with missing optional fields and updated title/like state.
        let sparse_v1 = Track {
            provider: MusicProvider::YouTubeMusic,
            video_id: "v1".to_string(),
            title: "First (Remastered)".to_string(),
            artist: "".to_string(),
            artist_browse_id: None,
            album: None,
            album_browse_id: None,
            duration_text: None,
            duration_secs: None,
            thumbnail_url: None,
            playlist_id: None,
            set_video_id: None,
            is_liked: true,
        };
        record_local_play(&mut entries, sparse_v1, 300);

        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].played_at_epoch_secs, 300);
        assert_eq!(entries[0].track.video_id, "v1");
        assert_eq!(entries[0].track.title, "First (Remastered)");
        assert_eq!(entries[0].track.artist, "Artist 1");
        assert_eq!(entries[0].track.album.as_deref(), Some("Album v1"));
        assert_eq!(entries[0].track.duration_text.as_deref(), Some("3:30"));
        assert_eq!(entries[0].track.duration_secs, Some(210.0));
        assert_eq!(
            entries[0].track.thumbnail_url.as_deref(),
            Some("https://img.example/v1.jpg")
        );
        assert_eq!(entries[0].track.playlist_id.as_deref(), Some("PL_v1"));
        assert!(entries[0].track.is_liked);

        assert_eq!(entries[1].track.video_id, "v2");
        assert_eq!(entries[1].played_at_epoch_secs, 200);
    }

    #[test]
    fn record_local_play_ignores_empty_video_id_and_enforces_lru_cap() {
        let mut entries = Vec::new();
        record_local_play(&mut entries, sample_track("   ", "Blank", "Nobody"), 100);
        assert!(entries.is_empty());

        for i in 0..(MAX_LOCAL_HISTORY + 25) {
            let id = format!("v{i}");
            record_local_play(&mut entries, sample_track(&id, &id, "Artist"), i as u64);
        }

        assert_eq!(entries.len(), MAX_LOCAL_HISTORY);
        assert_eq!(
            entries[0].track.video_id,
            format!("v{}", MAX_LOCAL_HISTORY + 24)
        );
        assert_eq!(entries[MAX_LOCAL_HISTORY - 1].track.video_id, "v25");
    }

    #[test]
    fn sync_like_in_local_history_reports_actual_changes() {
        let mut entries = vec![
            LocalPlayEntry {
                played_at_epoch_secs: 100,
                track: sample_track("v1", "One", "A"),
            },
            LocalPlayEntry {
                played_at_epoch_secs: 101,
                track: sample_track_with_provider(MusicProvider::Spotify, "v1", "One Spotify", "A"),
            },
        ];

        assert!(!sync_like_in_local_history(
            &mut entries,
            MusicProvider::YouTubeMusic,
            "v1",
            false
        ));
        assert!(sync_like_in_local_history(
            &mut entries,
            MusicProvider::YouTubeMusic,
            "v1",
            true
        ));
        assert!(entries[0].track.is_liked);
        assert!(!entries[1].track.is_liked);
        assert!(!sync_like_in_local_history(
            &mut entries,
            MusicProvider::YouTubeMusic,
            "v1",
            true
        ));
        assert!(!sync_like_in_local_history(
            &mut entries,
            MusicProvider::YouTubeMusic,
            "missing",
            true
        ));
        assert!(sync_like_in_local_history(
            &mut entries,
            MusicProvider::Spotify,
            "v1",
            true
        ));
        assert!(entries[1].track.is_liked);
    }

    #[test]
    fn merge_history_sections_local_only_buckets_chronologically() {
        let now = 2_000_000;
        let local = vec![
            LocalPlayEntry {
                played_at_epoch_secs: now - 100,
                track: sample_track("t1", "Today Track", "A"),
            },
            LocalPlayEntry {
                played_at_epoch_secs: now - 90_000,
                track: sample_track("y1", "Yesterday Track", "B"),
            },
            LocalPlayEntry {
                played_at_epoch_secs: now - 300_000,
                track: sample_track("w1", "Week Track", "C"),
            },
            LocalPlayEntry {
                played_at_epoch_secs: now - 700_000,
                track: sample_track("e1", "Earlier Track", "D"),
            },
        ];

        let merged = merge_history_sections(&local, &[], now);
        assert_eq!(merged.len(), 4);
        assert_eq!(merged[0].title, "Today");
        assert_eq!(merged[0].tracks[0].video_id, "t1");
        assert_eq!(merged[1].title, "Yesterday");
        assert_eq!(merged[1].tracks[0].video_id, "y1");
        assert_eq!(merged[2].title, "This week");
        assert_eq!(merged[2].tracks[0].video_id, "w1");
        assert_eq!(merged[3].title, "Earlier");
        assert_eq!(merged[3].tracks[0].video_id, "e1");
    }

    #[test]
    fn merge_history_sections_merges_into_existing_today_and_deduplicates() {
        let now = 2_000_000;
        let local = vec![
            LocalPlayEntry {
                played_at_epoch_secs: now - 10,
                track: sample_track("t_new", "New Local", "A"),
            },
            LocalPlayEntry {
                played_at_epoch_secs: now - 20,
                track: sample_track("t_dup", "Dup Local", "B"),
            },
        ];
        let cloud = vec![
            HistorySection {
                title: "today".to_string(),
                tracks: vec![
                    sample_track("c1", "Cloud 1", "C"),
                    sample_track("t_dup", "Dup Cloud", "B"),
                    sample_track("c1", "Cloud 1 Again", "C"),
                    sample_track("c2", "Cloud 2", "D"),
                ],
            },
            HistorySection {
                title: "Yesterday".to_string(),
                tracks: vec![sample_track("y1", "Cloud Yesterday", "E")],
            },
        ];

        let merged = merge_history_sections(&local, &cloud, now);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].title, "today");
        let today_ids: Vec<&str> = merged[0]
            .tracks
            .iter()
            .map(|t| t.video_id.as_str())
            .collect();
        // Filtering t_dup out of [c1, t_dup, c1, c2] yields [c1, c1, c2], which collapses to [c1, c2].
        assert_eq!(today_ids, vec!["t_new", "t_dup", "c1", "c2"]);
        assert_eq!(merged[1].title, "Yesterday");
    }

    #[test]
    fn merge_history_sections_prepends_today_and_orders_missing_buckets() {
        let now = 2_000_000;
        let local = vec![
            LocalPlayEntry {
                played_at_epoch_secs: now - 30,
                track: sample_track("t1", "Today", "A"),
            },
            LocalPlayEntry {
                played_at_epoch_secs: now - 200_000,
                track: sample_track("w1", "This Week", "B"),
            },
            LocalPlayEntry {
                played_at_epoch_secs: now - 800_000,
                track: sample_track("y_cloud", "Already In Cloud", "C"),
            },
            LocalPlayEntry {
                played_at_epoch_secs: now - 900_000,
                track: sample_track("e_local", "Only Local Earlier", "D"),
            },
        ];
        let cloud = vec![
            HistorySection {
                title: "Yesterday".to_string(),
                tracks: vec![sample_track("y_cloud", "Yesterday Cloud", "C")],
            },
            HistorySection {
                title: "Last week".to_string(),
                tracks: vec![sample_track("lw1", "Last Week Cloud", "E")],
            },
        ];

        let merged = merge_history_sections(&local, &cloud, now);
        let titles: Vec<&str> = merged.iter().map(|s| s.title.as_str()).collect();
        assert_eq!(
            titles,
            vec!["Today", "Yesterday", "This week", "Last week", "Earlier"]
        );
        assert_eq!(merged[0].tracks[0].video_id, "t1");
        assert_eq!(merged[1].tracks[0].video_id, "y_cloud");
        assert_eq!(merged[2].tracks[0].video_id, "w1");
        assert_eq!(merged[3].tracks[0].video_id, "lw1");
        assert_eq!(merged[4].tracks.len(), 1);
        assert_eq!(merged[4].tracks[0].video_id, "e_local");
    }

    #[test]
    fn merge_history_sections_handles_empty_and_blank_sections() {
        assert!(merge_history_sections(&[], &[], 1_000).is_empty());

        let cloud = vec![HistorySection {
            title: "Today".to_string(),
            tracks: vec![sample_track("   ", "Invalid", "None")],
        }];
        assert!(merge_history_sections(&[], &cloud, 1_000).is_empty());
    }

    #[test]
    fn save_load_and_clear_round_trip_dedupes_and_caps() {
        let dir = std::env::temp_dir().join(format!(
            "youtube-rune-history-test-{}-{}",
            std::process::id(),
            now_epoch_secs()
        ));
        let path = dir.join("history.json");

        let entries = vec![
            LocalPlayEntry {
                played_at_epoch_secs: 500,
                track: sample_track("v1", "One", "A"),
            },
            LocalPlayEntry {
                played_at_epoch_secs: 400,
                track: sample_track("v1", "One Dup", "A"),
            },
            LocalPlayEntry {
                played_at_epoch_secs: 300,
                track: sample_track(" ", "Blank", "B"),
            },
            LocalPlayEntry {
                played_at_epoch_secs: 200,
                track: sample_track("v2", "Two", "C"),
            },
        ];

        save_local_history_to(&path, &entries).expect("save should succeed");
        let loaded = load_local_history_from(&path);
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].track.video_id, "v1");
        assert_eq!(loaded[0].played_at_epoch_secs, 500);
        assert_eq!(loaded[1].track.video_id, "v2");

        clear_local_history_at(&path).expect("clear should succeed");
        clear_local_history_at(&path).expect("clear missing file should succeed");
        assert!(load_local_history_from(&path).is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_history_json_defaults_provider_and_mixed_providers_do_not_collide() {
        let dir = std::env::temp_dir().join(format!(
            "youtube-rune-history-legacy-test-{}-{}",
            std::process::id(),
            now_epoch_secs()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join("history.json");

        let legacy_json = r#"[
            {
                "played_at_epoch_secs": 1000,
                "track": {
                    "video_id": "shared_id",
                    "title": "Legacy YT Song",
                    "artist": "YT Artist",
                    "album": null,
                    "duration_text": "3:00",
                    "duration_secs": 180.0,
                    "thumbnail_url": null,
                    "playlist_id": null,
                    "is_liked": false
                }
            },
            {
                "played_at_epoch_secs": 900,
                "track": {
                    "provider": "spotify",
                    "video_id": "shared_id",
                    "title": "Spotify Song",
                    "artist": "Spotify Artist",
                    "album": null,
                    "duration_text": "3:15",
                    "duration_secs": 195.0,
                    "thumbnail_url": null,
                    "playlist_id": null,
                    "is_liked": true
                }
            }
        ]"#;
        fs::write(&path, legacy_json).expect("write legacy history");

        let mut loaded = load_local_history_from(&path);
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].track.provider, MusicProvider::YouTubeMusic);
        assert_eq!(loaded[0].track.video_id, "shared_id");
        assert_eq!(loaded[1].track.provider, MusicProvider::Spotify);
        assert_eq!(loaded[1].track.video_id, "shared_id");

        // Re-recording the Spotify track does not evict the YouTube Music track with the same ID.
        record_local_play(
            &mut loaded,
            sample_track_with_provider(MusicProvider::Spotify, "shared_id", "Spotify V2", "Sp"),
            1500,
        );
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].track.provider, MusicProvider::Spotify);
        assert_eq!(loaded[0].track.title, "Spotify V2");
        assert_eq!(loaded[1].track.provider, MusicProvider::YouTubeMusic);
        assert_eq!(loaded[1].track.title, "Legacy YT Song");

        // Merging local Spotify + YT tracks with cloud YT history keeps both providers distinct.
        let cloud = vec![HistorySection {
            title: "Today".to_string(),
            tracks: vec![sample_track("shared_id", "Cloud YT Song", "YT Artist")],
        }];
        let merged = merge_history_sections(&loaded, &cloud, 1600);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].tracks.len(), 2);
        assert_eq!(merged[0].tracks[0].provider, MusicProvider::Spotify);
        assert_eq!(merged[0].tracks[1].provider, MusicProvider::YouTubeMusic);

        let _ = fs::remove_dir_all(&dir);
    }
}
