use std::io::{self, BufRead, Write};
use std::process::ExitCode;

use serde_json::{Value, json};

const DEFAULT_PROTOCOL_VERSION: &str = "2024-11-05";
const SERVER_INSTRUCTIONS: &str = "Controls the live Muzak desktop app across both YouTube Music and Spotify (provider switching, playback, multi-room AirPlay 2 / HomePod and multi-AirPods audio output routing via list_outputs/set_outputs/set_output_volume/set_sync_offset, 10-band equalizer, search, single and batch queue management via queue_modify set/add_many/play_next_many, library, creating and managing playlists, listening history, persistent listening signals (get_session_signals), pre-aggregated DJ taste profiles (get_taste_profile), collections, likes, navigation, and OpenCode themes). Automatically launches the Muzak app if it is not running, while playlist tools can also run standalone when the app is not open.";

const KNOWN_TOOLS: &[&str] = &[
    "get_status",
    "set_provider",
    "playback_control",
    "search",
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
    "set_output_volume",
    "set_sync_offset",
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

fn tool_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "get_status",
            "description": "Get live Muzak app status snapshot (is_authenticated, youtube_music_authenticated, active_provider, spotify_authenticated, connected_providers, now_playing including now_playing.provider, playback including playback.codec and playback.bitrate_kbps, queue_len, queue_index, active_tab, theme_id, theme_name, theme_mode, audio_quality, eq, active_outputs, sync_offset_ms).",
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
            "description": "Search YouTube Music and Spotify for songs, albums, artists, or playlists (automatically pools across all connected services when provider is omitted).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Search query string."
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
                },
                "required": ["query"]
            }
        }),
        json!({
            "name": "play_track",
            "description": "Immediately play a track by YouTube Music video_id, Spotify track ID/URI/URL, or by searching with query (automatically pools across all connected services when provider is omitted).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "video_id": {
                        "type": "string",
                        "description": "Specific YouTube Music video ID or Spotify track ID/URI/URL to play."
                    },
                    "query": {
                        "type": "string",
                        "description": "Search query to find and immediately play the top matching song; provide either video_id or query."
                    },
                    "populate_radio": {
                        "type": "boolean",
                        "default": true,
                        "description": "Load the Up Next radio queue after starting playback."
                    },
                    "provider": provider_property_schema()
                }
            }
        }),
        json!({
            "name": "queue_get",
            "description": "Return the current playback queue tracks (including provider and queued_by) and active queue_index.",
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        }),
        json!({
            "name": "queue_modify",
            "description": "Modify the playback queue by adding one or many tracks (add, add_many), inserting tracks up next (play_next_many), replacing the queue atomically (set), playing a queue index, removing an item, or clearing tracks.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["add", "add_many", "play_next_many", "set", "play_index", "remove", "clear"],
                        "description": "Queue action to perform."
                    },
                    "video_id": {
                        "type": "string",
                        "description": "YouTube Music video ID or Spotify track ID/URI/URL to enqueue (for action 'add')."
                    },
                    "query": {
                        "type": "string",
                        "description": "Search query for a song to enqueue (for action 'add')."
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
                            "type": "object",
                            "properties": {
                                "video_id": {
                                    "type": "string",
                                    "description": "YouTube Music video ID or Spotify track ID/URI/URL."
                                },
                                "query": {
                                    "type": "string",
                                    "description": "Search query for a song when video_id is omitted."
                                },
                                "provider": {
                                    "type": "string",
                                    "enum": ["youtube_music", "spotify"],
                                    "description": "Optional music provider for this track (falls back to top-level provider or inferred from Spotify URI/URL)."
                                },
                                "title": {
                                    "type": "string",
                                    "description": "Track title; providing video_id, title, and artist constructs the track directly without network lookup."
                                },
                                "artist": {
                                    "type": "string",
                                    "description": "Track artist; providing video_id, title, and artist constructs the track directly without network lookup."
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
                        "description": "Batch of 1-50 track specifications (for actions 'add_many', 'play_next_many', and 'set')."
                    },
                    "play_now": {
                        "type": "boolean",
                        "description": "Start playing immediately after updating the queue (defaults to true for 'set' and false for 'add_many' and 'play_next_many')."
                    },
                    "start_index": {
                        "type": "integer",
                        "minimum": 0,
                        "default": 0,
                        "description": "Zero-based index in the new queue to start playback from on action 'set'."
                    },
                    "index": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Zero-based queue index (for actions 'play_index' and 'remove')."
                    },
                    "include_current": {
                        "type": "boolean",
                        "default": false,
                        "description": "For action 'clear': if true, clears the entire queue and stops playback; if false, clears upcoming tracks only."
                    }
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
            "description": "Fetch timestamped listening signals persisted in SQLite across app restarts (likes/unlikes, early/mid skips, full completions, replays, and queue removals) with cumulative summary counts, queued_by provenance ('user', 'mcp', 'radio'), scope ('session' vs 'all'), and incremental since_id or since_ms cursors for DJ and queue-steering workflows.",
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
                            "enum": ["liked", "unliked", "completed", "skipped_early", "skipped_mid", "replayed", "queue_removed"]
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
            "description": "Open an album, playlist, or artist collection by browse_id (YouTube Music browse ID or Spotify URI/URL/ID) and optionally start playback.",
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
                    }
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
            "description": "List available audio outputs (local speakers, AirPods, Bluetooth, external devices, and AirPlay 2 / HomePod speakers) with active state, per-speaker volume, sync_offset_ms, and discovery status.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "refresh": {
                        "type": "boolean",
                        "default": false,
                        "description": "Force a fresh mDNS and CoreAudio output discovery scan before returning results."
                    }
                }
            }
        }),
        json!({
            "name": "set_outputs",
            "description": "Route audio playback to one or more outputs simultaneously (including multi-room AirPlay 2 / HomePod speakers and multiple AirPods or local outputs). Provide at least one of outputs, all_home, or toggle.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "outputs": {
                        "type": "array",
                        "items": {
                            "type": "string"
                        },
                        "description": "Output IDs or case-insensitive speaker names to activate (for example [\"Living Room\", \"Office\", \"Kitchen\"]). Pass an empty array to reset to the system default output."
                    },
                    "all_home": {
                        "type": "boolean",
                        "description": "True to activate all discovered HomePod/AirPlay speakers, or false to deactivate all HomePod/AirPlay speakers."
                    },
                    "toggle": {
                        "type": "string",
                        "description": "Single output ID or case-insensitive speaker name to toggle on or off (cannot be combined with outputs or all_home)."
                    }
                }
            }
        }),
        json!({
            "name": "set_output_volume",
            "description": "Set the independent volume (0.0 to 1.0) for a specific audio output by ID or case-insensitive speaker name.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "output": {
                        "type": "string",
                        "description": "Target output ID or case-insensitive speaker name (for example \"Living Room\" or \"airplay:...\")."
                    },
                    "volume": {
                        "type": "number",
                        "minimum": 0.0,
                        "maximum": 1.0,
                        "description": "Output volume from 0.0 (silent) to 1.0 (full)."
                    }
                },
                "required": ["output", "volume"]
            }
        }),
        json!({
            "name": "set_sync_offset",
            "description": "Set the local-to-AirPlay audio sync offset in milliseconds (-500 to +500 ms) for fine-tuning multi-room alignment when playing to both local and AirPlay 2 / HomePod outputs.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "offset_ms": {
                        "type": "integer",
                        "minimum": -500,
                        "maximum": 500,
                        "description": "Sync offset in milliseconds (-500 to +500)."
                    }
                },
                "required": ["offset_ms"]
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

        assert!(SERVER_INSTRUCTIONS.contains("AirPlay 2"));
        assert!(SERVER_INSTRUCTIONS.contains("HomePod"));
        assert!(SERVER_INSTRUCTIONS.contains("list_outputs"));
        assert!(status_desc.contains("active_outputs"));
        assert!(status_desc.contains("sync_offset_ms"));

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
            set_outputs["inputSchema"]["properties"]["outputs"]["type"],
            json!("array")
        );
        assert_eq!(
            set_outputs["inputSchema"]["properties"]["outputs"]["items"]["type"],
            json!("string")
        );
        assert_eq!(
            set_outputs["inputSchema"]["properties"]["all_home"]["type"],
            json!("boolean")
        );
        assert_eq!(
            set_outputs["inputSchema"]["properties"]["toggle"]["type"],
            json!("string")
        );

        let set_output_volume = defs
            .iter()
            .find(|d| d["name"] == "set_output_volume")
            .unwrap();
        assert_eq!(
            set_output_volume["inputSchema"]["properties"]["output"]["type"],
            json!("string")
        );
        assert_eq!(
            set_output_volume["inputSchema"]["properties"]["volume"]["type"],
            json!("number")
        );
        assert_eq!(
            set_output_volume["inputSchema"]["properties"]["volume"]["minimum"],
            json!(0.0)
        );
        assert_eq!(
            set_output_volume["inputSchema"]["properties"]["volume"]["maximum"],
            json!(1.0)
        );
        assert_eq!(
            set_output_volume["inputSchema"]["required"],
            json!(["output", "volume"])
        );

        let set_sync_offset = defs
            .iter()
            .find(|d| d["name"] == "set_sync_offset")
            .unwrap();
        assert_eq!(
            set_sync_offset["inputSchema"]["properties"]["offset_ms"]["type"],
            json!("integer")
        );
        assert_eq!(
            set_sync_offset["inputSchema"]["properties"]["offset_ms"]["minimum"],
            json!(-500)
        );
        assert_eq!(
            set_sync_offset["inputSchema"]["properties"]["offset_ms"]["maximum"],
            json!(500)
        );
        assert_eq!(
            set_sync_offset["inputSchema"]["required"],
            json!(["offset_ms"])
        );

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
                "queue_removed"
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
        assert!(names.contains(&"set_output_volume"));
        assert!(names.contains(&"set_sync_offset"));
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
}
