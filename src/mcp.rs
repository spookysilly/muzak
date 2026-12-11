use std::io::{self, BufRead, Write};
use std::process::ExitCode;

use serde_json::{Value, json};

const DEFAULT_PROTOCOL_VERSION: &str = "2024-11-05";
const SERVER_INSTRUCTIONS: &str = "Controls the live Muzak desktop app across both YouTube Music and Spotify (provider switching, playback, choosing the Mac's audio output (speakers, headphones, AirPods) via list_outputs/set_outputs, 10-band equalizer, search, track matching via resolve_tracks (returns exact/version/weak/none confidence; queue_modify only queues confident text matches and returns the rest in 'unmatched'), artist-scoped search (search with artist), single and batch queue management via queue_modify set/add_many/play_next_many (pass expected_revision from queue_get), library, creating and managing playlists, listening history, persistent listening signals (get_session_signals), pre-aggregated DJ taste profiles (get_taste_profile), collections, likes, navigation, and OpenCode themes). Automatically launches the Muzak app if it is not running, while playlist tools can also run standalone when the app is not open.";

const KNOWN_TOOLS: &[&str] = &[
    "get_status",
    "set_provider",
    "playback_control",
    "search",
    "resolve_tracks",
    "play_track",
    "queue_get",
    "queue_modify",
    "get_home",
    "get_library",
    "get_liked_songs",
    "get_playlists",
    "create_playlist",
    "add_to_playlist",
    "remove_from_playlist",
    "get_history",
    "get_session_signals",
    "get_taste_profile",
    "open_collection",
    "like_track",
    "list_themes",
    "set_theme",
    "navigate",
    "get_eq",
    "set_eq",
    "set_audio_quality",
    "list_outputs",
    "set_outputs",
];

pub fn run_stdio_server() -> ExitCode {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = stdin.lock();
    let mut writer = stdout.lock();
    let mut line = String::new();

    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => return ExitCode::SUCCESS,
            Ok(_) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Some(response) = handle_message(trimmed) else {
                    continue;
                };
                if let Err(err) = write_response(&mut writer, &response) {
                    if err.kind() == io::ErrorKind::BrokenPipe {
                        return ExitCode::SUCCESS;
                    }
                    eprintln!("muzak mcp: stdout write error: {err}");
                    return ExitCode::FAILURE;
                }
            }
            Err(err) => {
                eprintln!("muzak mcp: stdin read error: {err}");
                return ExitCode::FAILURE;
            }
        }
    }
}

fn write_response(writer: &mut impl Write, response: &Value) -> io::Result<()> {
    let serialized = serde_json::to_string(response).map_err(io::Error::other)?;
    writeln!(writer, "{serialized}")?;
    writer.flush()
}

fn handle_message(line: &str) -> Option<Value> {
    let value = match serde_json::from_str::<Value>(line) {
        Ok(value) => value,
        Err(err) => {
            return Some(error_response(
                Value::Null,
                -32700,
                format!("Parse error: {err}"),
            ));
        }
    };

    let Some(obj) = value.as_object() else {
        return Some(error_response(
            Value::Null,
            -32600,
            "Invalid Request: expected JSON object",
        ));
    };

    let maybe_id = obj.get("id").cloned();

    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        // Notifications omit "id"; still report malformed requests unless it's a valid notification.
        return Some(error_response(
            maybe_id.unwrap_or(Value::Null),
            -32600,
            "Invalid Request: jsonrpc must be \"2.0\"",
        ));
    }

    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        return Some(error_response(
            maybe_id.unwrap_or(Value::Null),
            -32600,
            "Invalid Request: missing or invalid 'method'",
        ));
    };

    // Valid notifications omit "id" and must never receive a response.
    let id = maybe_id?;

    let params = obj.get("params");
    match method {
        "initialize" => Some(success_response(id, handle_initialize(params))),
        "ping" => Some(success_response(id, json!({}))),
        "resources/list" => Some(success_response(id, json!({ "resources": [] }))),
        "prompts/list" => Some(success_response(id, json!({ "prompts": [] }))),
        "tools/list" => Some(success_response(id, json!({ "tools": tool_definitions() }))),
        "tools/call" => match handle_tools_call(params) {
            Ok(result) => Some(success_response(id, result)),
            Err((code, message)) => Some(error_response(id, code, message)),
        },
        _ => Some(error_response(
            id,
            -32601,
            format!("Method not found: {method}"),
        )),
    }
}

const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &[
    "2025-11-25",
    "2025-06-18",
    "2025-03-26",
    "2024-11-05",
];

fn handle_initialize(params: Option<&Value>) -> Value {
    let requested = params
        .and_then(|p| p.get("protocolVersion"))
        .and_then(Value::as_str)
        .map(str::trim);
    let protocol_version = requested
        .and_then(|v| SUPPORTED_PROTOCOL_VERSIONS.iter().copied().find(|s| *s == v))
        .unwrap_or(DEFAULT_PROTOCOL_VERSION);

    json!({
        "protocolVersion": protocol_version,
        "capabilities": {
            "tools": {
                "listChanged": false,
            }
        },
        "serverInfo": {
            "name": "muzak",
            "version": env!("CARGO_PKG_VERSION"),
        },
        "instructions": SERVER_INSTRUCTIONS,
    })
}

fn handle_tools_call(params: Option<&Value>) -> Result<Value, (i64, String)> {
    let Some(params_obj) = params.and_then(Value::as_object) else {
        return Err((-32602, "Invalid params: expected JSON object".to_string()));
    };

    let Some(name) = params_obj.get("name").and_then(Value::as_str) else {
        return Err((
            -32602,
            "Invalid params: missing required string 'name'".to_string(),
        ));
    };

    let arguments = match params_obj.get("arguments") {
        None | Some(Value::Null) => json!({}),
        Some(val @ Value::Object(_)) => val.clone(),
        Some(_) => {
            return Err((
                -32602,
                "Invalid params: 'arguments' must be a JSON object".to_string(),
            ));
        }
    };

    if !KNOWN_TOOLS.contains(&name) {
        return Err((-32602, format!("Unknown tool: {name}")));
    }

    let result = if force_standalone_playlist_tools() {
        match crate::ipc::try_execute_standalone_playlist_tool(name, &arguments) {
            Some(res) => res,
            None => crate::ipc::send_request(name, arguments),
        }
    } else if is_playlist_tool(name) {
        match crate::ipc::try_send_request_if_running(name, arguments.clone()) {
            Some(res) => res,
            None => match crate::ipc::try_execute_standalone_playlist_tool(name, &arguments) {
                Some(res) => res,
                None => crate::ipc::send_request(name, arguments),
            },
        }
    } else {
        crate::ipc::send_request(name, arguments)
    };

    match result {
        Ok(val) => {
            let text = serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string());
            Ok(json!({
                "content": [
                    {
                        "type": "text",
                        "text": text,
                    }
                ],
                "isError": false,
            }))
        }
        Err(err) => Ok(json!({
            "content": [
                {
                    "type": "text",
                    "text": err,
                }
            ],
            "isError": true,
        })),
    }
}

fn is_playlist_tool(name: &str) -> bool {
    matches!(
        name,
        "get_playlists" | "create_playlist" | "add_to_playlist" | "remove_from_playlist"
    )
}

fn force_standalone_playlist_tools() -> bool {
    ["MUZAK_MCP_STANDALONE", "YOUTUBE_RUNE_MCP_STANDALONE"]
        .into_iter()
        .any(|var| {
            std::env::var(var).is_ok_and(|val| {
                let trimmed = val.trim();
                trimmed == "1" || trimmed.eq_ignore_ascii_case("true")
            })
        })
}

fn success_response(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn error_response(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into(),
        }
    })
}

fn provider_property_schema() -> Value {
    json!({
        "type": "string",
        "enum": ["youtube_music", "spotify"],
        "description": "Optional music provider to target; when omitted, automatically pools across all connected services."
    })
}

fn expected_revision_property_schema() -> Value {
    json!({
        "type": "integer",
        "minimum": 0,
        "description": "Optimistic concurrency guard: pass the 'revision' from your last queue_get (or previous queue write). If the queue changed since (the user, radio or another agent job edited it), the call is rejected without changes and the error includes the current revision, length, index and now playing; re-read with queue_get and retry. Radio/autoplay appending tracks (for example ~1s after a play_track) also changes the revision, so a quick re-read and retry is normal."
    })
}

fn source_label_property_schema() -> Value {
    json!({
        "type": "string",
        "maxLength": crate::session_signals::MAX_AGENT_LABEL_LEN,
        "description": "Short label for who is writing (for example 'dj' or 'discovery-rebuild'). Tracks you add show source 'agent:<label>' in queue_get, and queue replacements are logged with it in get_session_signals. Defaults to 'agent'. Alias: 'agent'."
    })
}

fn replace_current_property_schema() -> Value {
    json!({
        "type": "boolean",
        "default": false,
        "description": "Allow this write to replace, remove or interrupt the currently playing (or paused) track. Without it, 'set' keeps the playing track and places the new tracks around it (response kept_current: true), 'remove' of the playing index is rejected, and 'clear' with include_current keeps the playing track."
    })
}

fn tool_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "get_status",
            "description": "Get live Muzak app status snapshot (is_authenticated, youtube_music_authenticated, active_provider, spotify_authenticated, connected_providers, now_playing including now_playing.provider, playback including playback.codec and playback.bitrate_kbps, queue_len, queue_index, queue_revision, active_tab, theme_id, theme_name, theme_mode, audio_quality, eq, active_outputs).",
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        }),
        json!({
            "name": "set_provider",
            "description": "Switch the active music provider between YouTube Music and Spotify.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "provider": {
                        "type": "string",
                        "enum": ["youtube_music", "spotify"],
                        "description": "Music provider to make active."
                    }
                },
                "required": ["provider"]
            }
        }),
        json!({
            "name": "playback_control",
            "description": "Control playback state, track skipping, seeking, volume, or mute across YouTube Music and Spotify.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["play", "pause", "toggle", "next", "previous", "stop", "seek", "set_volume", "set_mute"],
                        "description": "Playback action to execute."
                    },
                    "position_secs": {
                        "type": "number",
                        "minimum": 0,
                        "description": "Seek position in seconds (used with action 'seek')."
                    },
                    "volume": {
                        "type": "number",
                        "minimum": 0,
                        "maximum": 1,
                        "description": "Output volume from 0 to 1 (used with action 'set_volume')."
                    },
                    "muted": {
                        "type": "boolean",
                        "description": "Mute state (used with action 'set_mute')."
                    }
                },
                "required": ["action"]
            }
        }),
        json!({
            "name": "search",
            "description": "Search YouTube Music and Spotify for songs, albums, artists, or playlists (automatically pools across all connected services when provider is omitted). Results are raw search hits, not verified matches. Pass 'artist' to get only that artist's tracks (YouTube Music; query then narrows by title and is optional). To turn 'Artist - Title' ideas into tracks, use resolve_tracks instead.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Search query string. Required unless 'artist' is given; with 'artist' it is a title to look for."
                    },
                    "artist": {
                        "type": "string",
                        "description": "Artist-scoped search: return tracks credited to this exact artist (from their artist page plus credited song hits), best title match first when query is given. Returns {artist, tracks, searched}. YouTube Music only."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 100,
                        "default": 30,
                        "description": "With 'artist': maximum tracks to return."
                    },
                    "filter": {
                        "type": "string",
                        "enum": ["all", "songs", "albums", "artists", "playlists"],
                        "default": "all",
                        "description": "Category filter for search results."
                    },
                    "show_in_ui": {
                        "type": "boolean",
                        "default": true,
                        "description": "Show search results in the app UI."
                    },
                    "provider": provider_property_schema()
                }
            }
        }),
        json!({
            "name": "resolve_tracks",
            "description": "Match 'artist + title' ideas to real tracks before queueing. Each item is a string ('Artist Title') or {artist, title, album?, query?, allow_versions?}; {artist, title} is more reliable than free text. Returns per item: confidence ('exact' = right artist and title; 'version' = right song but a live/remix/cover/edit/slowed version you didn't ask for; 'weak' = partial, e.g. different artist or similar title; 'none' = nothing plausible), best {video_id, title, artists, album, duration_secs, confidence, score, reasons, source}, up to 3 alternatives, and the searches tried; plus a summary count per confidence. Queue the best video_id of exact (or acceptable version) items; treat weak/none as not found. Max 25 items per call.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tracks": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 25,
                        "items": {
                            "type": ["object", "string"],
                            "properties": {
                                "artist": { "type": "string", "description": "Artist name." },
                                "title": { "type": "string", "description": "Track title." },
                                "album": { "type": "string", "description": "Optional album, used as a tie-breaker." },
                                "query": { "type": "string", "description": "Free text when artist/title are unknown (also accepted as a plain string item)." },
                                "allow_versions": { "type": "boolean", "description": "Treat live/remix/cover/edit versions as exact for this item." }
                            }
                        },
                        "description": "1-25 items: plain strings or {artist, title, album?, query?, allow_versions?} objects."
                    },
                    "allow_versions": {
                        "type": "boolean",
                        "default": false,
                        "description": "Default allow_versions for every item."
                    },
                    "provider": {
                        "type": "string",
                        "enum": ["youtube_music", "spotify"],
                        "description": "Service to resolve on. Defaults to YouTube Music, or Spotify when it is the only connected service (Spotify matching uses song search only)."
                    }
                },
                "required": ["tracks"]
            }
        }),
        json!({
            "name": "play_track",
            "description": "Immediately play a track by YouTube Music video_id, Spotify track ID/URI/URL, or by text ({artist, title} or query), matched like resolve_tracks: only an 'exact' match (or 'version' with allow_versions) plays; otherwise nothing changes and the response has played: false with 'unmatched' {request, confidence, best, alternatives}. Pass allow_weak: true to play the best weak match anyway. This is an explicit 'play now': it replaces the whole queue and the playing track (no replace_current needed). To add without interrupting, use queue_modify play_next_many or add_many instead. Returns revision, queue_len and previous_queue_len.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "video_id": {
                        "type": "string",
                        "description": "Specific YouTube Music video ID or Spotify track ID/URI/URL to play."
                    },
                    "query": {
                        "type": "string",
                        "description": "Search text for the song to play (video_id, query, or artist + title)."
                    },
                    "artist": {
                        "type": "string",
                        "description": "Artist name (with title); more reliable than query."
                    },
                    "title": {
                        "type": "string",
                        "description": "Track title (with artist)."
                    },
                    "album": {
                        "type": "string",
                        "description": "Optional album tie-breaker."
                    },
                    "allow_versions": {
                        "type": "boolean",
                        "default": false,
                        "description": "Accept a live/remix/cover/edit version as the match."
                    },
                    "allow_weak": {
                        "type": "boolean",
                        "default": false,
                        "description": "Play the best weak match instead of returning it in 'unmatched'."
                    },
                    "populate_radio": {
                        "type": "boolean",
                        "default": true,
                        "description": "Load the Up Next radio queue after starting playback."
                    },
                    "provider": provider_property_schema(),
                    "expected_revision": expected_revision_property_schema(),
                    "source_label": source_label_property_schema()
                }
            }
        }),
        json!({
            "name": "queue_get",
            "description": "Return the current playback queue: revision (pass it as expected_revision on your next queue write), queue_index, queue_len, current_protected (true when a track is playing or paused, so writes keep it unless replace_current is set), and tracks with index, is_current, provider, video_id, title, artist, album, duration, is_liked, queued_by ('user', 'mcp', 'radio'), source (who added it: 'user', 'liked', 'history', 'playlist', 'album', 'artist', 'search', 'home', 'clipboard', 'radio', 'agent' or 'agent:<label>') and added_at_ms. The revision changes on every content or order change from any source; moving to the next/previous track does not change it.",
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        }),
        json!({
            "name": "queue_modify",
            "description": "Modify the playback queue by adding one or many tracks (add, add_many), inserting tracks up next (play_next_many), replacing the queue atomically (set), playing a queue index, removing an item, moving an item (move), or clearing tracks. Text items (query, plain strings, or {artist, title}) are run through the same matcher as resolve_tracks: only 'exact' matches (and 'version' when the item asks for a version or allow_versions is set) are queued, each reported in 'matched' {index, video_id, title, artists, confidence}; weaker items are NOT queued and come back in 'unmatched' {index, request, confidence, best, alternatives} (pass allow_weak: true to queue weak matches, flagged weak: true). If nothing matched, the queue is left unchanged (queue_unchanged: true). video_id items are trusted as given; 'failed' lists invalid items and real errors. Prefer resolve_tracks first, or pass {artist, title}. Every action accepts expected_revision (from your last queue_get; rejected without changes if the queue changed), source_label (recorded as source 'agent:<label>'), and replace_current. The currently playing track is protected: unless replace_current is true, 'set' keeps it playing and places the new tracks around it (kept_current: true), 'remove' of its index is rejected, and 'clear' with include_current keeps it. Every response includes the new revision.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["add", "add_many", "play_next_many", "set", "play_index", "remove", "move", "clear"],
                        "description": "Queue action to perform."
                    },
                    "video_id": {
                        "type": "string",
                        "description": "YouTube Music video ID or Spotify track ID/URI/URL to enqueue (for action 'add')."
                    },
                    "query": {
                        "type": "string",
                        "description": "Search text for a song to enqueue (for action 'add'); matched with confidence like resolve_tracks."
                    },
                    "artist": {
                        "type": "string",
                        "description": "For action 'add' without video_id: artist name (with title), more reliable than query."
                    },
                    "title": {
                        "type": "string",
                        "description": "For action 'add' without video_id: track title (with artist)."
                    },
                    "album": {
                        "type": "string",
                        "description": "For action 'add': optional album tie-breaker."
                    },
                    "allow_versions": {
                        "type": "boolean",
                        "default": false,
                        "description": "Queue live/remix/cover/edit versions of text items too (default for every item in 'tracks')."
                    },
                    "allow_weak": {
                        "type": "boolean",
                        "default": false,
                        "description": "Queue 'weak' text matches instead of returning them in 'unmatched' (flagged weak: true). Default for every item in 'tracks'."
                    },
                    "provider": {
                        "type": "string",
                        "enum": ["youtube_music", "spotify"],
                        "description": "Optional music provider; when omitted on action 'add' with query, automatically pools across all connected services; for video_id, inferred from Spotify URIs/URLs or defaults to active_provider; also acts as fallback provider for items in 'tracks'."
                    },
                    "tracks": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 50,
                        "items": {
                            "type": ["object", "string"],
                            "properties": {
                                "video_id": {
                                    "type": "string",
                                    "description": "YouTube Music video ID or Spotify track ID/URI/URL."
                                },
                                "query": {
                                    "type": "string",
                                    "description": "Search text for a song when video_id is omitted (a plain string item works too). Matched with confidence; see 'unmatched'."
                                },
                                "allow_versions": {
                                    "type": "boolean",
                                    "description": "Per-item override of allow_versions."
                                },
                                "allow_weak": {
                                    "type": "boolean",
                                    "description": "Per-item override of allow_weak."
                                },
                                "provider": {
                                    "type": "string",
                                    "enum": ["youtube_music", "spotify"],
                                    "description": "Optional music provider for this track (falls back to top-level provider or inferred from Spotify URI/URL)."
                                },
                                "title": {
                                    "type": "string",
                                    "description": "Track title. With video_id and artist: builds the track directly without lookup. Without video_id: {artist, title} is resolved with confidence."
                                },
                                "artist": {
                                    "type": "string",
                                    "description": "Track artist. With video_id and title: builds the track directly without lookup. Without video_id: {artist, title} is resolved with confidence."
                                },
                                "album": {
                                    "type": "string",
                                    "description": "Optional album title."
                                },
                                "duration": {
                                    "type": "string",
                                    "description": "Optional formatted duration string (for example '3:45')."
                                },
                                "duration_secs": {
                                    "type": "number",
                                    "minimum": 0,
                                    "description": "Optional track duration in seconds."
                                },
                                "thumbnail_url": {
                                    "type": "string",
                                    "description": "Optional artwork thumbnail URL."
                                }
                            }
                        },
                        "description": "Batch of 1-50 items for 'add_many', 'play_next_many' and 'set': {video_id} (trusted), {artist, title, album?}, {query}, or a plain search string. Matched order is preserved."
                    },
                    "play_now": {
                        "type": "boolean",
                        "description": "Start playing immediately after updating the queue (defaults to true for 'set' and false for 'add_many' and 'play_next_many'). On 'set' this only applies when nothing is playing or replace_current is true. An explicit true on add_many/play_next_many interrupts the playing track but keeps it in the queue."
                    },
                    "start_index": {
                        "type": "integer",
                        "minimum": 0,
                        "default": 0,
                        "description": "Zero-based index in the new queue to start playback from on action 'set'. When the playing track is kept, it is placed at this position and the tracks from here on follow it."
                    },
                    "index": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Zero-based queue index (for actions 'play_index' and 'remove'; also accepted as the source index for 'move')."
                    },
                    "from": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "For action 'move': zero-based index of the entry to move."
                    },
                    "to": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "For action 'move': zero-based destination index in the current queue. The playing track keeps playing; queue_index follows it."
                    },
                    "include_current": {
                        "type": "boolean",
                        "default": false,
                        "description": "For action 'clear': if true, clears the entire queue (a playing or paused track is kept unless replace_current is true; when nothing is playing, playback stops); if false, clears upcoming tracks only."
                    },
                    "expected_revision": expected_revision_property_schema(),
                    "source_label": source_label_property_schema(),
                    "agent": {
                        "type": "string",
                        "description": "Alias for source_label."
                    },
                    "replace_current": replace_current_property_schema()
                },
                "required": ["action"]
            }
        }),
        json!({
            "name": "get_home",
            "description": "Fetch the Home feed from YouTube Music and Spotify (automatically pools across all connected services when provider is omitted).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "show_in_ui": {
                        "type": "boolean",
                        "default": false,
                        "description": "Switch the app window to the Home tab."
                    },
                    "refresh": {
                        "type": "boolean",
                        "default": false,
                        "description": "Force a fresh provider fetch."
                    },
                    "provider": provider_property_schema()
                }
            }
        }),
        json!({
            "name": "get_library",
            "description": "Fetch the user's full library (liked_songs, playlists, albums, artists, and true full counts) across YouTube Music and Spotify (automatically pools across all connected services when provider is omitted).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional maximum number of items to return per library section; when omitted, returns full arrays. True full totals are always included in counts."
                    },
                    "refresh": {
                        "type": "boolean",
                        "default": false,
                        "description": "Force a fresh provider fetch."
                    },
                    "provider": provider_property_schema()
                }
            }
        }),
        json!({
            "name": "get_liked_songs",
            "description": "Fetch tracks from the user's Liked Songs library across YouTube Music and Spotify (automatically pools across all connected services when provider is omitted).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "default": 50,
                        "description": "Maximum number of liked songs to return."
                    },
                    "refresh": {
                        "type": "boolean",
                        "default": false,
                        "description": "Force a fresh provider fetch."
                    },
                    "provider": provider_property_schema()
                }
            }
        }),
        json!({
            "name": "get_playlists",
            "description": "Fetch playlists from the user's YouTube Music and Spotify library (automatically pools across all connected services when provider is omitted). Each returned playlist includes id, browse_id, title, service, and track_count.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "refresh": {
                        "type": "boolean",
                        "default": false,
                        "description": "Force a fresh provider fetch."
                    },
                    "provider": provider_property_schema()
                }
            }
        }),
        json!({
            "name": "create_playlist",
            "description": "Create a new playlist on YouTube Music or Spotify with optional description, privacy setting, and initial track_ids. Automatically selects a connected service when service is omitted (prefers YouTube Music if authenticated, otherwise Spotify).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "title": {
                        "type": "string",
                        "description": "Title for the new playlist."
                    },
                    "description": {
                        "type": "string",
                        "description": "Optional playlist description."
                    },
                    "privacy": {
                        "type": "string",
                        "enum": ["private", "unlisted", "public"],
                        "default": "private",
                        "description": "Playlist privacy level (Spotify maps 'unlisted' to 'private')."
                    },
                    "service": {
                        "type": "string",
                        "enum": ["youtube", "youtube_music", "spotify"],
                        "description": "Optional target service ('youtube', 'youtube_music', or 'spotify'); when omitted, automatically selects an authenticated service."
                    },
                    "track_ids": {
                        "type": "array",
                        "items": {
                            "type": "string"
                        },
                        "description": "Optional list of YouTube video IDs or Spotify track IDs/URIs/URLs to add immediately."
                    }
                },
                "required": ["title"]
            }
        }),
        json!({
            "name": "add_to_playlist",
            "description": "Add one or more tracks to an existing YouTube Music or Spotify playlist.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "playlist_id": {
                        "type": "string",
                        "description": "Target playlist ID (accepts VLPL..., PL..., spotify:playlist:..., or Spotify playlist URL)."
                    },
                    "track_ids": {
                        "type": "array",
                        "minItems": 1,
                        "items": {
                            "type": "string"
                        },
                        "description": "YouTube video IDs or Spotify track IDs/URIs/URLs to add."
                    },
                    "service": {
                        "type": "string",
                        "enum": ["youtube", "youtube_music", "spotify"],
                        "description": "Optional target service ('youtube', 'youtube_music', or 'spotify'); inferred automatically from playlist_id if omitted."
                    }
                },
                "required": ["playlist_id", "track_ids"]
            }
        }),
        json!({
            "name": "remove_from_playlist",
            "description": "Remove one or more tracks from an existing YouTube Music or Spotify playlist.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "playlist_id": {
                        "type": "string",
                        "description": "Target playlist ID (accepts VLPL..., PL..., spotify:playlist:..., or Spotify playlist URL)."
                    },
                    "track_ids": {
                        "type": "array",
                        "minItems": 1,
                        "items": {
                            "type": "string"
                        },
                        "description": "YouTube video IDs or Spotify track IDs/URIs/URLs to remove."
                    },
                    "set_video_ids": {
                        "type": "array",
                        "items": {
                            "type": "string"
                        },
                        "description": "Optional YouTube Music set_video_id values matching track_ids in order."
                    },
                    "service": {
                        "type": "string",
                        "enum": ["youtube", "youtube_music", "spotify"],
                        "description": "Optional target service ('youtube', 'youtube_music', or 'spotify'); inferred automatically from playlist_id if omitted."
                    }
                },
                "required": ["playlist_id", "track_ids"]
            }
        }),
        json!({
            "name": "get_history",
            "description": "Fetch the user's listening history grouped by date section, merging recent local plays with YouTube Music and Spotify account history (automatically pools across all connected services when provider is omitted).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "default": 50,
                        "description": "Maximum total number of history tracks to return across sections."
                    },
                    "refresh": {
                        "type": "boolean",
                        "default": false,
                        "description": "Force a fresh provider history fetch when signed in."
                    },
                    "provider": provider_property_schema()
                }
            }
        }),
        json!({
            "name": "get_session_signals",
            "description": "Fetch timestamped listening signals persisted in SQLite across app restarts (likes/unlikes, early/mid skips, full completions, replays, queue removals, and queue_replaced events) with cumulative summary counts, queued_by provenance ('user', 'mcp', 'radio'), scope ('session' vs 'all'), and incremental since_id or since_ms cursors for DJ and queue-steering workflows. A queue_replaced signal is logged whenever the whole queue is replaced (set, playing from Liked Songs/history/a playlist/an album, play_track, clear); it has reason ('set', 'play_tracks', 'play_track', 'clear', 'clear_upcoming'), track (the first/current track of the new queue, or null) and queue_change {source (for example 'liked', 'history', 'user' or 'agent:<label>'), new_len, prev_len, revision}, so you can see who swapped the queue and when.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "scope": {
                        "type": "string",
                        "enum": ["session", "all"],
                        "default": "session",
                        "description": "Query scope: 'session' returns signals from the current app session; 'all' returns SQLite-persisted history across restarts."
                    },
                    "since_id": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Only return signals with id greater than this cursor (pass the previous response's cursor for incremental polling)."
                    },
                    "since_ms": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Only return signals with timestamp_ms greater than or equal to this Unix epoch millisecond timestamp."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 200,
                        "default": 50,
                        "description": "Maximum number of matching signals to return (1-200; returns the most recent matching entries in chronological order)."
                    },
                    "kinds": {
                        "type": "array",
                        "items": {
                            "type": "string",
                            "enum": ["liked", "unliked", "completed", "skipped_early", "skipped_mid", "replayed", "queue_removed", "queue_replaced"]
                        },
                        "description": "Optional filter limiting returned signals to specific event kinds."
                    }
                }
            }
        }),
        json!({
            "name": "get_taste_profile",
            "description": "Return a pre-aggregated DJ listening taste profile computed from SQLite-persisted listening signals across restarts, including top_tracks, top_artists, hard_vetoes, recent_cooldown, time_of_day buckets (morning, afternoon, evening, late_night), and mcp_feedback acceptance metrics.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "days": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 365,
                        "default": 30,
                        "description": "Lookback window in days for aggregating listening signals (1-365)."
                    },
                    "cooldown_hours": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 168,
                        "default": 48,
                        "description": "Recent play cooldown window in hours for recent_cooldown tracks (1-168)."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 100,
                        "default": 20,
                        "description": "Maximum number of entries to return per ranked list (1-100)."
                    },
                    "provider": provider_property_schema()
                }
            }
        }),
        json!({
            "name": "open_collection",
            "description": "Open an album, playlist, or artist collection by browse_id (YouTube Music browse ID or Spotify URI/URL/ID) and optionally start playback. With play: true this explicitly replaces the whole queue and the playing track; expected_revision guards it. Returns revision.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "browse_id": {
                        "type": "string",
                        "description": "Album, playlist, or artist browse ID (YouTube Music browse ID, spotify:<kind>:<id> URI, Spotify URL, or raw Spotify ID)."
                    },
                    "kind": {
                        "type": "string",
                        "enum": ["album", "playlist", "artist"],
                        "description": "Collection kind fallback for raw Spotify collection IDs (inferred automatically from spotify:<kind>:<id> URIs or URLs; defaults to playlist)."
                    },
                    "provider": {
                        "type": "string",
                        "enum": ["youtube_music", "spotify"],
                        "description": "Optional music provider for browse_id; inferred automatically from Spotify URIs/URLs, otherwise defaults to active_provider."
                    },
                    "play": {
                        "type": "boolean",
                        "default": false,
                        "description": "Immediately play starting from track_index."
                    },
                    "track_index": {
                        "type": "integer",
                        "minimum": 0,
                        "default": 0,
                        "description": "Zero-based track index to start playing when play is true."
                    },
                    "expected_revision": expected_revision_property_schema(),
                    "source_label": source_label_property_schema()
                },
                "required": ["browse_id"]
            }
        }),
        json!({
            "name": "like_track",
            "description": "Like or remove a like on a track (defaults to the currently playing track and its provider when video_id is omitted).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "liked": {
                        "type": "boolean",
                        "description": "True to like the track, false to remove the like."
                    },
                    "video_id": {
                        "type": "string",
                        "description": "Target YouTube Music video ID or Spotify track ID/URI/URL; defaults to the currently playing track."
                    },
                    "provider": {
                        "type": "string",
                        "enum": ["youtube_music", "spotify"],
                        "description": "Music provider for video_id; defaults to active_provider (when video_id is omitted, uses the currently playing track's provider)."
                    }
                },
                "required": ["liked"]
            }
        }),
        json!({
            "name": "list_themes",
            "description": "List all 47 OpenCode themes (id, name) plus current_theme_id, current_theme_name, and current_theme_mode.",
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        }),
        json!({
            "name": "set_theme",
            "description": "Update the app's OpenCode theme and/or appearance mode.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "theme_id": {
                        "type": "string",
                        "description": "Case-insensitive match by theme id or name."
                    },
                    "mode": {
                        "type": "string",
                        "enum": ["dark", "light", "system"],
                        "description": "Theme appearance mode."
                    }
                }
            }
        }),
        json!({
            "name": "navigate",
            "description": "Navigate the Muzak app window to a specific tab, optionally switching the active provider first.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tab": {
                        "type": "string",
                        "enum": ["home", "search", "liked_songs", "playlists", "albums", "artists", "history", "queue"],
                        "description": "Target navigation tab."
                    },
                    "provider": {
                        "type": "string",
                        "enum": ["youtube_music", "spotify"],
                        "description": "Optional music provider to switch to before navigating; defaults to active_provider."
                    }
                },
                "required": ["tab"]
            }
        }),
        json!({
            "name": "get_eq",
            "description": "Get the current 10-band equalizer state (enabled, preset, preset_label, bands, band_labels, frequencies_hz, preamp_db, available_presets).",
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        }),
        json!({
            "name": "set_eq",
            "description": "Update the 10-band equalizer enabled state, preset, 10-band gains (-12 to +12 dB), single band_index + gain_db, preamp_db, or reset to flat.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "enabled": {
                        "type": "boolean",
                        "description": "Enable or bypass the equalizer (applied last so it can override auto-enable)."
                    },
                    "preset": {
                        "type": "string",
                        "enum": ["flat", "bass_boost", "electronic", "vocal", "acoustic", "late_night", "treble_boost"],
                        "description": "Equalizer preset name."
                    },
                    "bands": {
                        "type": "array",
                        "minItems": 10,
                        "maxItems": 10,
                        "items": {
                            "type": "number",
                            "minimum": -12,
                            "maximum": 12
                        },
                        "description": "All 10 band gains in dB for [32, 64, 125, 250, 500, 1k, 2k, 4k, 8k, 16k] Hz (-12 to +12 dB)."
                    },
                    "band_index": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 9,
                        "description": "Zero-based band index (0=32Hz .. 9=16kHz) for single-band adjustment (requires gain_db)."
                    },
                    "gain_db": {
                        "type": "number",
                        "minimum": -12,
                        "maximum": 12,
                        "description": "Gain in dB (-12 to +12) for the band selected by band_index."
                    },
                    "preamp_db": {
                        "type": "number",
                        "minimum": -12,
                        "maximum": 12,
                        "description": "Preamp gain in dB (-12 to +12)."
                    },
                    "reset": {
                        "type": "boolean",
                        "description": "Reset all bands and preamp to 0 dB (flat) before applying other fields."
                    }
                }
            }
        }),
        json!({
            "name": "set_audio_quality",
            "description": "Set the preferred streaming audio quality tier (best, high, or standard) for YouTube Music and Spotify.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "quality": {
                        "type": "string",
                        "enum": ["best", "high", "standard"],
                        "description": "Preferred streaming audio quality tier."
                    }
                },
                "required": ["quality"]
            }
        }),
        json!({
            "name": "list_outputs",
            "description": "List the Mac's audio outputs (built-in speakers, wired headphones, AirPods, Bluetooth and USB devices) and which one macOS is playing to. If macOS is playing to an AirPlay/HomePod speaker chosen in Control Center it is listed as active but not selectable.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "refresh": {
                        "type": "boolean",
                        "default": false,
                        "description": "Re-read the device list from CoreAudio before returning results."
                    }
                }
            }
        }),
        json!({
            "name": "set_outputs",
            "description": "Play through one local output by making it the macOS default output (YouTube and Spotify both follow it). AirPlay, HomePod and multi-room are chosen in the macOS Control Center sound menu instead.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "output": {
                        "type": "string",
                        "description": "Output ID from list_outputs or a case-insensitive device name (for example \"AirPods\" or \"MacBook Pro Speakers\")."
                    }
                },
                "required": ["output"]
            }
        }),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_definitions_match_known_tools_and_multi_provider_schema() {
        let defs = tool_definitions();
        let names: Vec<&str> = defs
            .iter()
            .map(|d| d["name"].as_str().expect("tool name"))
            .collect();
        assert_eq!(names, KNOWN_TOOLS);

        assert!(SERVER_INSTRUCTIONS.contains("YouTube Music"));
        assert!(SERVER_INSTRUCTIONS.contains("Spotify"));
        assert!(SERVER_INSTRUCTIONS.contains("playlists"));
        assert!(SERVER_INSTRUCTIONS.contains("get_session_signals"));
        assert!(SERVER_INSTRUCTIONS.contains("get_taste_profile"));
        assert!(SERVER_INSTRUCTIONS.contains("queue_modify"));

        let get_status = defs.iter().find(|d| d["name"] == "get_status").unwrap();
        let status_desc = get_status["description"].as_str().unwrap();
        assert!(status_desc.contains("is_authenticated"));
        assert!(status_desc.contains("youtube_music_authenticated"));
        assert!(status_desc.contains("active_provider"));
        assert!(status_desc.contains("spotify_authenticated"));
        assert!(status_desc.contains("connected_providers"));
        assert!(status_desc.contains("now_playing.provider"));
        assert!(status_desc.contains("audio_quality"));
        assert!(status_desc.contains("playback.codec"));
        assert!(status_desc.contains("playback.bitrate_kbps"));

        let provider_schema = provider_property_schema();
        assert_eq!(
            provider_schema["description"].as_str().unwrap(),
            "Optional music provider to target; when omitted, automatically pools across all connected services."
        );

        let set_provider = defs.iter().find(|d| d["name"] == "set_provider").unwrap();
        assert_eq!(
            set_provider["inputSchema"]["properties"]["provider"]["enum"],
            json!(["youtube_music", "spotify"])
        );
        assert_eq!(set_provider["inputSchema"]["required"], json!(["provider"]));

        for tool_name in [
            "search",
            "play_track",
            "queue_modify",
            "get_home",
            "get_library",
            "get_liked_songs",
            "get_playlists",
            "get_history",
            "get_taste_profile",
            "open_collection",
            "like_track",
            "navigate",
        ] {
            let def = defs.iter().find(|d| d["name"] == tool_name).unwrap();
            assert_eq!(
                def["inputSchema"]["properties"]["provider"]["enum"],
                json!(["youtube_music", "spotify"]),
                "missing provider enum on {tool_name}"
            );
        }

        let open_collection = defs.iter().find(|d| d["name"] == "open_collection").unwrap();
        assert_eq!(
            open_collection["inputSchema"]["properties"]["kind"]["enum"],
            json!(["album", "playlist", "artist"])
        );

        let navigate = defs.iter().find(|d| d["name"] == "navigate").unwrap();
        assert_eq!(
            navigate["inputSchema"]["properties"]["tab"]["enum"],
            json!([
                "home",
                "search",
                "liked_songs",
                "playlists",
                "albums",
                "artists",
                "history",
                "queue"
            ])
        );

        let get_library = defs.iter().find(|d| d["name"] == "get_library").unwrap();
        assert_eq!(
            get_library["inputSchema"]["properties"]["limit"]["type"],
            json!("integer")
        );
        assert_eq!(
            get_library["inputSchema"]["properties"]["limit"]["minimum"],
            json!(1)
        );
        assert_eq!(
            get_library["inputSchema"]["properties"]["refresh"]["type"],
            json!("boolean")
        );

        assert!(defs.iter().any(|d| d["name"] == "list_themes"));
        assert!(defs.iter().any(|d| d["name"] == "set_theme"));

        let get_playlists = defs.iter().find(|d| d["name"] == "get_playlists").unwrap();
        let playlists_desc = get_playlists["description"].as_str().unwrap();
        assert!(playlists_desc.contains("id"));
        assert!(playlists_desc.contains("browse_id"));
        assert!(playlists_desc.contains("title"));
        assert!(playlists_desc.contains("service"));
        assert!(playlists_desc.contains("track_count"));

        let create_playlist = defs.iter().find(|d| d["name"] == "create_playlist").unwrap();
        assert_eq!(create_playlist["inputSchema"]["required"], json!(["title"]));
        assert_eq!(
            create_playlist["inputSchema"]["properties"]["privacy"]["enum"],
            json!(["private", "unlisted", "public"])
        );
        assert_eq!(
            create_playlist["inputSchema"]["properties"]["privacy"]["default"],
            json!("private")
        );
        assert_eq!(
            create_playlist["inputSchema"]["properties"]["service"]["enum"],
            json!(["youtube", "youtube_music", "spotify"])
        );
        assert_eq!(
            create_playlist["inputSchema"]["properties"]["track_ids"]["type"],
            json!("array")
        );
        assert_eq!(
            create_playlist["inputSchema"]["properties"]["track_ids"]["items"]["type"],
            json!("string")
        );

        for tool_name in ["add_to_playlist", "remove_from_playlist"] {
            let def = defs.iter().find(|d| d["name"] == tool_name).unwrap();
            assert_eq!(
                def["inputSchema"]["required"],
                json!(["playlist_id", "track_ids"]),
                "unexpected required fields on {tool_name}"
            );
            assert_eq!(
                def["inputSchema"]["properties"]["service"]["enum"],
                json!(["youtube", "youtube_music", "spotify"]),
                "missing service enum on {tool_name}"
            );
            assert_eq!(
                def["inputSchema"]["properties"]["track_ids"]["type"],
                json!("array"),
                "track_ids should be array on {tool_name}"
            );
            assert_eq!(
                def["inputSchema"]["properties"]["track_ids"]["minItems"],
                json!(1),
                "track_ids should require minItems: 1 on {tool_name}"
            );
        }

        let remove_from_playlist = defs
            .iter()
            .find(|d| d["name"] == "remove_from_playlist")
            .unwrap();
        assert_eq!(
            remove_from_playlist["inputSchema"]["properties"]["set_video_ids"]["type"],
            json!("array")
        );
        assert_eq!(
            remove_from_playlist["inputSchema"]["properties"]["set_video_ids"]["items"]["type"],
            json!("string")
        );

        let set_audio_quality = defs
            .iter()
            .find(|d| d["name"] == "set_audio_quality")
            .unwrap();
        assert_eq!(
            set_audio_quality["inputSchema"]["properties"]["quality"]["enum"],
            json!(["best", "high", "standard"])
        );
        assert_eq!(
            set_audio_quality["inputSchema"]["required"],
            json!(["quality"])
        );

        assert!(SERVER_INSTRUCTIONS.contains("list_outputs"));
        assert!(!SERVER_INSTRUCTIONS.contains("set_sync_offset"));
        assert!(status_desc.contains("active_outputs"));
        assert!(!status_desc.contains("sync_offset_ms"));

        let list_outputs = defs.iter().find(|d| d["name"] == "list_outputs").unwrap();
        assert_eq!(
            list_outputs["inputSchema"]["properties"]["refresh"]["type"],
            json!("boolean")
        );
        assert_eq!(
            list_outputs["inputSchema"]["properties"]["refresh"]["default"],
            json!(false)
        );

        let set_outputs = defs.iter().find(|d| d["name"] == "set_outputs").unwrap();
        assert_eq!(
            set_outputs["inputSchema"]["properties"]["output"]["type"],
            json!("string")
        );
        assert_eq!(set_outputs["inputSchema"]["required"], json!(["output"]));
        assert!(set_outputs["inputSchema"]["properties"]["all_home"].is_null());

        let queue_modify = defs.iter().find(|d| d["name"] == "queue_modify").unwrap();
        assert_eq!(
            queue_modify["inputSchema"]["properties"]["action"]["enum"],
            json!([
                "add",
                "add_many",
                "play_next_many",
                "set",
                "play_index",
                "remove",
                "move",
                "clear"
            ])
        );
        assert_eq!(
            queue_modify["inputSchema"]["properties"]["tracks"]["type"],
            json!("array")
        );
        assert_eq!(
            queue_modify["inputSchema"]["properties"]["tracks"]["minItems"],
            json!(1)
        );
        assert_eq!(
            queue_modify["inputSchema"]["properties"]["tracks"]["maxItems"],
            json!(50)
        );
        let track_item_props = &queue_modify["inputSchema"]["properties"]["tracks"]["items"]["properties"];
        for field in [
            "video_id",
            "query",
            "provider",
            "title",
            "artist",
            "album",
            "duration",
            "duration_secs",
            "thumbnail_url",
        ] {
            assert!(
                !track_item_props[field].is_null(),
                "missing tracks item property '{field}'"
            );
        }
        assert_eq!(
            queue_modify["inputSchema"]["properties"]["play_now"]["type"],
            json!("boolean")
        );
        assert_eq!(
            queue_modify["inputSchema"]["properties"]["start_index"]["type"],
            json!("integer")
        );
        assert_eq!(
            queue_modify["inputSchema"]["properties"]["start_index"]["minimum"],
            json!(0)
        );
        assert_eq!(
            queue_modify["inputSchema"]["properties"]["start_index"]["default"],
            json!(0)
        );

        let get_session_signals = defs
            .iter()
            .find(|d| d["name"] == "get_session_signals")
            .unwrap();
        assert_eq!(
            get_session_signals["inputSchema"]["properties"]["scope"]["type"],
            json!("string")
        );
        assert_eq!(
            get_session_signals["inputSchema"]["properties"]["scope"]["enum"],
            json!(["session", "all"])
        );
        assert_eq!(
            get_session_signals["inputSchema"]["properties"]["scope"]["default"],
            json!("session")
        );
        assert_eq!(
            get_session_signals["inputSchema"]["properties"]["since_id"]["type"],
            json!("integer")
        );
        assert_eq!(
            get_session_signals["inputSchema"]["properties"]["since_id"]["minimum"],
            json!(0)
        );
        assert_eq!(
            get_session_signals["inputSchema"]["properties"]["since_ms"]["type"],
            json!("integer")
        );
        assert_eq!(
            get_session_signals["inputSchema"]["properties"]["since_ms"]["minimum"],
            json!(0)
        );
        assert_eq!(
            get_session_signals["inputSchema"]["properties"]["limit"]["type"],
            json!("integer")
        );
        assert_eq!(
            get_session_signals["inputSchema"]["properties"]["limit"]["minimum"],
            json!(1)
        );
        assert_eq!(
            get_session_signals["inputSchema"]["properties"]["limit"]["maximum"],
            json!(200)
        );
        assert_eq!(
            get_session_signals["inputSchema"]["properties"]["limit"]["default"],
            json!(50)
        );
        assert_eq!(
            get_session_signals["inputSchema"]["properties"]["kinds"]["type"],
            json!("array")
        );
        assert_eq!(
            get_session_signals["inputSchema"]["properties"]["kinds"]["items"]["type"],
            json!("string")
        );
        assert_eq!(
            get_session_signals["inputSchema"]["properties"]["kinds"]["items"]["enum"],
            json!([
                "liked",
                "unliked",
                "completed",
                "skipped_early",
                "skipped_mid",
                "replayed",
                "queue_removed",
                "queue_replaced"
            ])
        );
        assert!(get_session_signals["inputSchema"]["required"].is_null());

        let get_taste_profile = defs
            .iter()
            .find(|d| d["name"] == "get_taste_profile")
            .unwrap();
        assert_eq!(
            get_taste_profile["inputSchema"]["properties"]["days"]["type"],
            json!("integer")
        );
        assert_eq!(
            get_taste_profile["inputSchema"]["properties"]["days"]["minimum"],
            json!(1)
        );
        assert_eq!(
            get_taste_profile["inputSchema"]["properties"]["days"]["maximum"],
            json!(365)
        );
        assert_eq!(
            get_taste_profile["inputSchema"]["properties"]["days"]["default"],
            json!(30)
        );
        assert_eq!(
            get_taste_profile["inputSchema"]["properties"]["cooldown_hours"]["type"],
            json!("integer")
        );
        assert_eq!(
            get_taste_profile["inputSchema"]["properties"]["cooldown_hours"]["minimum"],
            json!(1)
        );
        assert_eq!(
            get_taste_profile["inputSchema"]["properties"]["cooldown_hours"]["maximum"],
            json!(168)
        );
        assert_eq!(
            get_taste_profile["inputSchema"]["properties"]["cooldown_hours"]["default"],
            json!(48)
        );
        assert_eq!(
            get_taste_profile["inputSchema"]["properties"]["limit"]["type"],
            json!("integer")
        );
        assert_eq!(
            get_taste_profile["inputSchema"]["properties"]["limit"]["minimum"],
            json!(1)
        );
        assert_eq!(
            get_taste_profile["inputSchema"]["properties"]["limit"]["maximum"],
            json!(100)
        );
        assert_eq!(
            get_taste_profile["inputSchema"]["properties"]["limit"]["default"],
            json!(20)
        );
        assert!(get_taste_profile["inputSchema"]["required"].is_null());
    }

    #[test]
    fn resolve_tracks_and_search_artist_schema() {
        let defs = tool_definitions();
        assert!(SERVER_INSTRUCTIONS.contains("resolve_tracks"));
        let resolve = defs.iter().find(|d| d["name"] == "resolve_tracks").unwrap();
        let schema = &resolve["inputSchema"];
        assert_eq!(schema["required"], json!(["tracks"]));
        assert_eq!(schema["properties"]["tracks"]["maxItems"], json!(25));
        for key in ["artist", "title", "album", "query", "allow_versions"] {
            assert!(schema["properties"]["tracks"]["items"]["properties"][key].is_object(), "{key}");
        }
        let desc = resolve["description"].as_str().unwrap();
        for word in ["exact", "version", "weak", "none"] {
            assert!(desc.contains(word), "{word}");
        }

        let search = defs.iter().find(|d| d["name"] == "search").unwrap();
        assert_eq!(search["inputSchema"]["properties"]["artist"]["type"], json!("string"));
        assert!(search["inputSchema"]["required"].is_null());

        assert_eq!(
            schema["properties"]["tracks"]["items"]["type"],
            json!(["object", "string"])
        );
        let play_track = defs.iter().find(|d| d["name"] == "play_track").unwrap();
        for key in ["artist", "title", "allow_weak", "allow_versions"] {
            assert!(play_track["inputSchema"]["properties"][key].is_object(), "{key}");
        }
        let queue_modify = defs.iter().find(|d| d["name"] == "queue_modify").unwrap();
        let props = &queue_modify["inputSchema"]["properties"];
        assert_eq!(props["tracks"]["items"]["type"], json!(["object", "string"]));
        assert!(props["expected_revision"]["description"].as_str().unwrap().contains("Radio"));
        assert_eq!(props["allow_weak"]["type"], json!("boolean"));
        assert_eq!(props["allow_versions"]["type"], json!("boolean"));
        assert_eq!(props["tracks"]["items"]["properties"]["allow_weak"]["type"], json!("boolean"));
        let qdesc = queue_modify["description"].as_str().unwrap();
        assert!(qdesc.contains("unmatched") && qdesc.contains("resolve_tracks"));
    }

    #[test]
    fn jsonrpc_tools_list_roundtrip_exposes_playlist_and_output_tools() {
        let req = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "method": "tools/list",
            "params": {}
        });
        let resp = handle_message(&req.to_string()).expect("tools/list should return a response");
        assert_eq!(resp["jsonrpc"], json!("2.0"));
        assert_eq!(resp["id"], json!(42));
        let tools = resp["result"]["tools"]
            .as_array()
            .expect("result.tools should be an array");
        let names: Vec<&str> = tools
            .iter()
            .map(|t| t["name"].as_str().expect("tool name"))
            .collect();
        assert_eq!(names, KNOWN_TOOLS);
        assert!(names.contains(&"get_session_signals"));
        assert!(names.contains(&"get_taste_profile"));
        assert!(names.contains(&"create_playlist"));
        assert!(names.contains(&"add_to_playlist"));
        assert!(names.contains(&"remove_from_playlist"));
        assert!(names.contains(&"list_outputs"));
        assert!(names.contains(&"set_outputs"));
        assert!(!names.contains(&"set_output_volume"));
        assert!(!names.contains(&"set_sync_offset"));
    }

    #[test]
    fn jsonrpc_initialize_reports_muzak_server_info() {
        let req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05"
            }
        });
        let resp = handle_message(&req.to_string()).expect("initialize should return a response");
        assert_eq!(resp["jsonrpc"], json!("2.0"));
        assert_eq!(resp["id"], json!(1));
        assert_eq!(resp["result"]["serverInfo"]["name"], json!("muzak"));
        assert_eq!(
            resp["result"]["serverInfo"]["version"],
            json!(env!("CARGO_PKG_VERSION"))
        );
        let instructions = resp["result"]["instructions"]
            .as_str()
            .expect("result.instructions should be a string");
        assert!(instructions.contains("Muzak"));
        assert!(instructions.contains("YouTube Music"));
    }

    #[test]
    fn queue_write_tools_expose_revision_provenance_and_protection_params() {
        let defs = tool_definitions();
        let find = |name: &str| defs.iter().find(|d| d["name"] == name).unwrap().clone();
        let queue_modify = find("queue_modify");
        let props = &queue_modify["inputSchema"]["properties"];
        assert_eq!(props["expected_revision"]["type"], json!("integer"));
        assert_eq!(props["expected_revision"]["minimum"], json!(0));
        assert_eq!(props["source_label"]["type"], json!("string"));
        assert_eq!(props["agent"]["type"], json!("string"));
        assert_eq!(props["replace_current"]["type"], json!("boolean"));
        assert_eq!(props["replace_current"]["default"], json!(false));
        assert_eq!(props["from"]["type"], json!("integer"));
        assert_eq!(props["to"]["type"], json!("integer"));
        assert_eq!(queue_modify["inputSchema"]["required"], json!(["action"]));
        let desc = queue_modify["description"].as_str().unwrap();
        assert!(desc.contains("expected_revision"));
        assert!(desc.contains("replace_current"));

        for name in ["play_track", "open_collection"] {
            let def = find(name);
            let props = &def["inputSchema"]["properties"];
            assert_eq!(props["expected_revision"]["type"], json!("integer"), "{name}");
            assert_eq!(props["source_label"]["type"], json!("string"), "{name}");
        }
        let queue_get = find("queue_get");
        let desc = queue_get["description"].as_str().unwrap();
        for field in ["revision", "source", "added_at_ms", "current_protected"] {
            assert!(desc.contains(field), "queue_get description mentions {field}");
        }
        let status = find("get_status");
        assert!(status["description"].as_str().unwrap().contains("queue_revision"));
    }

}
