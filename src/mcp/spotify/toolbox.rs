//! Tool definitions and dispatch for the Spotify MCP surface.

use proxy_node_server::mcp_protocol::{ToolCallRequest, ToolCallResult, ToolDefinition};
use serde_json::{json, Value};

use crate::ToolCallResultExt as _;

use super::auth::{list_spotify_accounts, resolve_spotify_token, SpotifyAuthError};
use super::client::SpotifyClient;
use super::local_app;

fn tool(name: &str, description: &str, input_schema: Value) -> ToolDefinition {
    ToolDefinition {
        name: name.to_string(),
        title: None,
        description: description.to_string(),
        input_schema,
        output_schema: None,
        annotations: Value::Null,
    }
}

pub fn tools() -> Vec<ToolDefinition> {
    vec![
        tool(
            "spotify_list_accounts",
            "List connected Spotify OAuth accounts and check whether the local macOS Spotify desktop app fallback is installed.",
            json!({
                "type": "object",
                "properties": {}
            }),
        ),
        tool(
            "spotify_playback_state",
            "Inspect current Spotify playback state including active track/episode, progress, device, shuffle, and repeat. Falls back to the local macOS Spotify app when no OAuth account is connected.",
            json!({
                "type": "object",
                "properties": {
                    "account": { "type": "string", "description": "Optional Spotify account selector (id, email, or display name)." },
                    "market": { "type": "string", "description": "Optional ISO 3166-1 alpha-2 country code (e.g. 'US')." },
                    "use_local_app": { "type": "boolean", "description": "Force controlling/inspecting the local macOS Spotify desktop app." }
                }
            }),
        ),
        tool(
            "spotify_play",
            "Start or resume Spotify playback. Optionally play a context URI (album, playlist, artist) or specific track URIs, or resume on a target device. Falls back to the local macOS Spotify app when no OAuth account is connected.",
            json!({
                "type": "object",
                "properties": {
                    "account": { "type": "string", "description": "Optional Spotify account selector." },
                    "device_id": { "type": "string", "description": "Optional target Spotify Connect device ID." },
                    "context_uri": { "type": "string", "description": "Spotify URI of album, artist, or playlist to play (e.g. 'spotify:playlist:...')." },
                    "uris": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Specific Spotify track/episode URIs to play."
                    },
                    "offset_position": { "type": "integer", "minimum": 0, "description": "0-based track offset within context_uri." },
                    "offset_uri": { "type": "string", "description": "Specific track URI to start at within context_uri." },
                    "position_ms": { "type": "integer", "minimum": 0, "description": "Start position in milliseconds." },
                    "use_local_app": { "type": "boolean", "description": "Force controlling the local macOS Spotify desktop app." }
                }
            }),
        ),
        tool(
            "spotify_pause",
            "Pause Spotify playback on the active or specified device. Falls back to the local macOS Spotify app when no OAuth account is connected.",
            json!({
                "type": "object",
                "properties": {
                    "account": { "type": "string", "description": "Optional Spotify account selector." },
                    "device_id": { "type": "string", "description": "Optional target device ID." },
                    "use_local_app": { "type": "boolean", "description": "Force controlling the local macOS Spotify desktop app." }
                }
            }),
        ),
        tool(
            "spotify_next",
            "Skip to the next track in Spotify playback. Falls back to the local macOS Spotify app when no OAuth account is connected.",
            json!({
                "type": "object",
                "properties": {
                    "account": { "type": "string", "description": "Optional Spotify account selector." },
                    "device_id": { "type": "string", "description": "Optional target device ID." },
                    "use_local_app": { "type": "boolean", "description": "Force controlling the local macOS Spotify desktop app." }
                }
            }),
        ),
        tool(
            "spotify_previous",
            "Skip to the previous track in Spotify playback. Falls back to the local macOS Spotify app when no OAuth account is connected.",
            json!({
                "type": "object",
                "properties": {
                    "account": { "type": "string", "description": "Optional Spotify account selector." },
                    "device_id": { "type": "string", "description": "Optional target device ID." },
                    "use_local_app": { "type": "boolean", "description": "Force controlling the local macOS Spotify desktop app." }
                }
            }),
        ),
        tool(
            "spotify_seek",
            "Seek to a position in milliseconds within the currently playing track. Falls back to the local macOS Spotify app when no OAuth account is connected.",
            json!({
                "type": "object",
                "properties": {
                    "position_ms": { "type": "integer", "minimum": 0, "description": "Target playback position in milliseconds." },
                    "account": { "type": "string", "description": "Optional Spotify account selector." },
                    "device_id": { "type": "string", "description": "Optional target device ID." },
                    "use_local_app": { "type": "boolean", "description": "Force controlling the local macOS Spotify desktop app." }
                },
                "required": ["position_ms"]
            }),
        ),
        tool(
            "spotify_volume",
            "Set Spotify playback volume (0 to 100 percent). Falls back to the local macOS Spotify app when no OAuth account is connected.",
            json!({
                "type": "object",
                "properties": {
                    "volume_percent": { "type": "integer", "minimum": 0, "maximum": 100, "description": "Volume percentage (0-100)." },
                    "account": { "type": "string", "description": "Optional Spotify account selector." },
                    "device_id": { "type": "string", "description": "Optional target device ID." },
                    "use_local_app": { "type": "boolean", "description": "Force controlling the local macOS Spotify desktop app." }
                },
                "required": ["volume_percent"]
            }),
        ),
        tool(
            "spotify_shuffle",
            "Toggle shuffle mode on or off for Spotify playback. Falls back to the local macOS Spotify app when no OAuth account is connected.",
            json!({
                "type": "object",
                "properties": {
                    "state": { "type": "boolean", "description": "true to enable shuffle, false to disable." },
                    "account": { "type": "string", "description": "Optional Spotify account selector." },
                    "device_id": { "type": "string", "description": "Optional target device ID." },
                    "use_local_app": { "type": "boolean", "description": "Force controlling the local macOS Spotify desktop app." }
                },
                "required": ["state"]
            }),
        ),
        tool(
            "spotify_repeat",
            "Set Spotify repeat mode ('track', 'context', or 'off'). Falls back to the local macOS Spotify app when no OAuth account is connected.",
            json!({
                "type": "object",
                "properties": {
                    "state": { "type": "string", "enum": ["track", "context", "off"], "description": "Repeat mode." },
                    "account": { "type": "string", "description": "Optional Spotify account selector." },
                    "device_id": { "type": "string", "description": "Optional target device ID." },
                    "use_local_app": { "type": "boolean", "description": "Force controlling the local macOS Spotify desktop app." }
                },
                "required": ["state"]
            }),
        ),
        tool(
            "spotify_list_devices",
            "List available Spotify Connect playback devices for the connected account.",
            json!({
                "type": "object",
                "properties": {
                    "account": { "type": "string", "description": "Optional Spotify account selector." }
                }
            }),
        ),
        tool(
            "spotify_transfer_playback",
            "Transfer active Spotify playback to another Spotify Connect device.",
            json!({
                "type": "object",
                "properties": {
                    "device_id": { "type": "string", "description": "Target Spotify Connect device ID from spotify_list_devices." },
                    "play": { "type": "boolean", "description": "If true, ensure playback starts on the new device; if false, keep current playback state." },
                    "account": { "type": "string", "description": "Optional Spotify account selector." }
                },
                "required": ["device_id"]
            }),
        ),
        tool(
            "spotify_search",
            "Search the Spotify catalog for tracks, albums, artists, playlists, shows, or episodes.",
            json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Search query (supports Spotify filters like artist:, album:, year:, genre:)." },
                    "types": {
                        "type": "array",
                        "items": { "type": "string", "enum": ["track", "album", "artist", "playlist", "show", "episode"] },
                        "description": "Catalog types to search. Defaults to ['track']."
                    },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 50, "default": 10 },
                    "offset": { "type": "integer", "minimum": 0, "default": 0 },
                    "market": { "type": "string", "description": "Optional ISO 3166-1 alpha-2 country code." },
                    "account": { "type": "string", "description": "Optional Spotify account selector." }
                },
                "required": ["query"]
            }),
        ),
        tool(
            "spotify_get_queue",
            "Inspect the currently playing item and upcoming Spotify playback queue.",
            json!({
                "type": "object",
                "properties": {
                    "account": { "type": "string", "description": "Optional Spotify account selector." }
                }
            }),
        ),
        tool(
            "spotify_add_to_queue",
            "Add a track or episode URI to the end of the user's Spotify playback queue.",
            json!({
                "type": "object",
                "properties": {
                    "uri": { "type": "string", "description": "Spotify track or episode URI (e.g. 'spotify:track:...')." },
                    "device_id": { "type": "string", "description": "Optional target device ID." },
                    "account": { "type": "string", "description": "Optional Spotify account selector." }
                },
                "required": ["uri"]
            }),
        ),
        tool(
            "spotify_list_playlists",
            "List playlists owned or followed by the connected Spotify user.",
            json!({
                "type": "object",
                "properties": {
                    "limit": { "type": "integer", "minimum": 1, "maximum": 50, "default": 20 },
                    "offset": { "type": "integer", "minimum": 0, "default": 0 },
                    "account": { "type": "string", "description": "Optional Spotify account selector." }
                }
            }),
        ),
        tool(
            "spotify_get_playlist",
            "Get a Spotify playlist's metadata and paginated tracks.",
            json!({
                "type": "object",
                "properties": {
                    "playlist_id": { "type": "string", "description": "Playlist ID, Spotify URI, or open.spotify.com URL." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 100, "default": 50 },
                    "offset": { "type": "integer", "minimum": 0, "default": 0 },
                    "market": { "type": "string", "description": "Optional ISO 3166-1 alpha-2 country code." },
                    "account": { "type": "string", "description": "Optional Spotify account selector." }
                },
                "required": ["playlist_id"]
            }),
        ),
        tool(
            "spotify_create_playlist",
            "Create a new Spotify playlist for the connected user.",
            json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Playlist name." },
                    "description": { "type": "string", "description": "Optional playlist description." },
                    "public": { "type": "boolean", "description": "Whether the playlist is public (default false)." },
                    "collaborative": { "type": "boolean", "description": "Whether the playlist is collaborative (requires public=false)." },
                    "account": { "type": "string", "description": "Optional Spotify account selector." }
                },
                "required": ["name"]
            }),
        ),
        tool(
            "spotify_modify_playlist_tracks",
            "Add, remove, reorder, or replace tracks in a Spotify playlist.",
            json!({
                "type": "object",
                "properties": {
                    "playlist_id": { "type": "string", "description": "Playlist ID, Spotify URI, or open.spotify.com URL." },
                    "action": { "type": "string", "enum": ["add", "remove", "reorder", "replace"], "description": "Modification operation." },
                    "uris": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Track/episode URIs for add, remove, or replace."
                    },
                    "position": { "type": "integer", "minimum": 0, "description": "0-based insertion index for action='add'." },
                    "range_start": { "type": "integer", "minimum": 0, "description": "Start index for action='reorder'." },
                    "insert_before": { "type": "integer", "minimum": 0, "description": "Destination index for action='reorder'." },
                    "range_length": { "type": "integer", "minimum": 1, "description": "Number of items to move for action='reorder' (default 1)." },
                    "snapshot_id": { "type": "string", "description": "Optional playlist snapshot ID for optimistic concurrency." },
                    "account": { "type": "string", "description": "Optional Spotify account selector." }
                },
                "required": ["playlist_id", "action"]
            }),
        ),
        tool(
            "spotify_saved_tracks",
            "List tracks saved in the user's Spotify Liked Songs library.",
            json!({
                "type": "object",
                "properties": {
                    "limit": { "type": "integer", "minimum": 1, "maximum": 50, "default": 20 },
                    "offset": { "type": "integer", "minimum": 0, "default": 0 },
                    "market": { "type": "string", "description": "Optional ISO 3166-1 alpha-2 country code." },
                    "account": { "type": "string", "description": "Optional Spotify account selector." }
                }
            }),
        ),
        tool(
            "spotify_save_tracks",
            "Save one or more tracks to the user's Spotify Liked Songs library (up to 50 IDs/URIs).",
            json!({
                "type": "object",
                "properties": {
                    "ids": {
                        "type": "array",
                        "items": { "type": "string" },
                        "minItems": 1,
                        "maxItems": 50,
                        "description": "Spotify track IDs, URIs, or URLs to save."
                    },
                    "account": { "type": "string", "description": "Optional Spotify account selector." }
                },
                "required": ["ids"]
            }),
        ),
        tool(
            "spotify_remove_saved_tracks",
            "Remove one or more tracks from the user's Spotify Liked Songs library (up to 50 IDs/URIs).",
            json!({
                "type": "object",
                "properties": {
                    "ids": {
                        "type": "array",
                        "items": { "type": "string" },
                        "minItems": 1,
                        "maxItems": 50,
                        "description": "Spotify track IDs, URIs, or URLs to remove."
                    },
                    "account": { "type": "string", "description": "Optional Spotify account selector." }
                },
                "required": ["ids"]
            }),
        ),
        tool(
            "spotify_recently_played",
            "Get the user's recently played Spotify tracks.",
            json!({
                "type": "object",
                "properties": {
                    "limit": { "type": "integer", "minimum": 1, "maximum": 50, "default": 20 },
                    "after": { "type": "integer", "minimum": 0, "description": "Unix timestamp in milliseconds; return items played after this cursor." },
                    "before": { "type": "integer", "minimum": 0, "description": "Unix timestamp in milliseconds; return items played before this cursor." },
                    "account": { "type": "string", "description": "Optional Spotify account selector." }
                }
            }),
        ),
        tool(
            "spotify_top_items",
            "Get the user's top Spotify tracks or artists over short, medium, or long term.",
            json!({
                "type": "object",
                "properties": {
                    "type": { "type": "string", "enum": ["tracks", "artists"], "description": "Whether to return top 'tracks' or 'artists'." },
                    "time_range": { "type": "string", "enum": ["short_term", "medium_term", "long_term"], "default": "medium_term", "description": "short_term (~4 weeks), medium_term (~6 months), or long_term (years)." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 50, "default": 20 },
                    "offset": { "type": "integer", "minimum": 0, "default": 0 },
                    "account": { "type": "string", "description": "Optional Spotify account selector." }
                },
                "required": ["type"]
            }),
        ),
    ]
}

pub async fn handle_tool_call(call: &ToolCallRequest) -> ToolCallResult {
    let args = call.arguments.clone().unwrap_or_else(|| json!({}));
    let result = match call.name.as_str() {
        "spotify_list_accounts" => handle_list_accounts().await,
        "spotify_playback_state" => handle_playback_state(&args).await,
        "spotify_play" => handle_play(&args).await,
        "spotify_pause" => handle_pause(&args).await,
        "spotify_next" => handle_next(&args).await,
        "spotify_previous" => handle_previous(&args).await,
        "spotify_seek" => handle_seek(&args).await,
        "spotify_volume" => handle_volume(&args).await,
        "spotify_shuffle" => handle_shuffle(&args).await,
        "spotify_repeat" => handle_repeat(&args).await,
        "spotify_list_devices" => handle_list_devices(&args).await,
        "spotify_transfer_playback" => handle_transfer_playback(&args).await,
        "spotify_search" => handle_search(&args).await,
        "spotify_get_queue" => handle_get_queue(&args).await,
        "spotify_add_to_queue" => handle_add_to_queue(&args).await,
        "spotify_list_playlists" => handle_list_playlists(&args).await,
        "spotify_get_playlist" => handle_get_playlist(&args).await,
        "spotify_create_playlist" => handle_create_playlist(&args).await,
        "spotify_modify_playlist_tracks" => handle_modify_playlist_tracks(&args).await,
        "spotify_saved_tracks" => handle_saved_tracks(&args).await,
        "spotify_save_tracks" => handle_save_tracks(&args).await,
        "spotify_remove_saved_tracks" => handle_remove_saved_tracks(&args).await,
        "spotify_recently_played" => handle_recently_played(&args).await,
        "spotify_top_items" => handle_top_items(&args).await,
        other => Err(format!("Unknown Spotify tool: {other}")),
    };

    match result {
        Ok(value) => ToolCallResult::success(value),
        Err(message) => ToolCallResult::error(message),
    }
}

async fn handle_list_accounts() -> Result<Value, String> {
    let accounts = list_spotify_accounts()
        .await
        .map_err(|error| error.to_string())?;
    Ok(json!({
        "accounts": accounts,
        "local_app_installed": local_app::is_local_spotify_installed(),
        "env_token_configured": std::env::var("PROXY_SPOTIFY_ACCESS_TOKEN")
            .map(|value| !value.trim().is_empty())
            .unwrap_or(false),
    }))
}

async fn client_for(args: &Value) -> Result<SpotifyClient, SpotifyAuthError> {
    let auth = resolve_spotify_token(opt_str(args, "account")).await?;
    Ok(SpotifyClient::new(auth.access_token))
}

async fn client_required(args: &Value) -> Result<SpotifyClient, String> {
    client_for(args).await.map_err(|error| error.to_string())
}

fn force_local(args: &Value) -> bool {
    args.get("use_local_app")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

async fn handle_playback_state(args: &Value) -> Result<Value, String> {
    if force_local(args) {
        return local_app::playback_state().await;
    }
    match client_for(args).await {
        Ok(client) => client.playback_state(opt_str(args, "market")).await,
        Err(SpotifyAuthError::NotConnected(_)) if local_app::is_local_spotify_installed() => {
            local_app::playback_state().await
        }
        Err(error) => Err(error.to_string()),
    }
}

async fn handle_play(args: &Value) -> Result<Value, String> {
    let context_uri = opt_str(args, "context_uri");
    let uris = opt_string_array(args, "uris")?;
    let first_uri = uris
        .as_ref()
        .and_then(|list| list.first())
        .map(String::as_str);

    if force_local(args) {
        return local_app::play(first_uri, context_uri).await;
    }

    let offset = if let Some(uri) = opt_str(args, "offset_uri") {
        Some(json!({ "uri": uri }))
    } else {
        args.get("offset_position")
            .and_then(Value::as_u64)
            .map(|pos| json!({ "position": pos }))
    };
    let position_ms = args.get("position_ms").and_then(Value::as_u64);
    let device_id = opt_str(args, "device_id");

    match client_for(args).await {
        Ok(client) => {
            client
                .play(device_id, context_uri, uris, offset, position_ms)
                .await
        }
        Err(SpotifyAuthError::NotConnected(_)) if local_app::is_local_spotify_installed() => {
            local_app::play(first_uri, context_uri).await
        }
        Err(error) => Err(error.to_string()),
    }
}

async fn handle_pause(args: &Value) -> Result<Value, String> {
    if force_local(args) {
        return local_app::pause().await;
    }
    match client_for(args).await {
        Ok(client) => client.pause(opt_str(args, "device_id")).await,
        Err(SpotifyAuthError::NotConnected(_)) if local_app::is_local_spotify_installed() => {
            local_app::pause().await
        }
        Err(error) => Err(error.to_string()),
    }
}

async fn handle_next(args: &Value) -> Result<Value, String> {
    if force_local(args) {
        return local_app::next_track().await;
    }
    match client_for(args).await {
        Ok(client) => client.next_track(opt_str(args, "device_id")).await,
        Err(SpotifyAuthError::NotConnected(_)) if local_app::is_local_spotify_installed() => {
            local_app::next_track().await
        }
        Err(error) => Err(error.to_string()),
    }
}

async fn handle_previous(args: &Value) -> Result<Value, String> {
    if force_local(args) {
        return local_app::previous_track().await;
    }
    match client_for(args).await {
        Ok(client) => client.previous_track(opt_str(args, "device_id")).await,
        Err(SpotifyAuthError::NotConnected(_)) if local_app::is_local_spotify_installed() => {
            local_app::previous_track().await
        }
        Err(error) => Err(error.to_string()),
    }
}

async fn handle_seek(args: &Value) -> Result<Value, String> {
    let position_ms = require_u64(args, "position_ms")?;
    if force_local(args) {
        return local_app::seek(position_ms).await;
    }
    match client_for(args).await {
        Ok(client) => client.seek(position_ms, opt_str(args, "device_id")).await,
        Err(SpotifyAuthError::NotConnected(_)) if local_app::is_local_spotify_installed() => {
            local_app::seek(position_ms).await
        }
        Err(error) => Err(error.to_string()),
    }
}

async fn handle_volume(args: &Value) -> Result<Value, String> {
    let raw = require_u64(args, "volume_percent")?;
    if raw > 100 {
        return Err("'volume_percent' must be between 0 and 100.".to_string());
    }
    let volume = raw as u8;
    if force_local(args) {
        return local_app::set_volume(volume).await;
    }
    match client_for(args).await {
        Ok(client) => client.set_volume(volume, opt_str(args, "device_id")).await,
        Err(SpotifyAuthError::NotConnected(_)) if local_app::is_local_spotify_installed() => {
            local_app::set_volume(volume).await
        }
        Err(error) => Err(error.to_string()),
    }
}

async fn handle_shuffle(args: &Value) -> Result<Value, String> {
    let state = require_bool(args, "state")?;
    if force_local(args) {
        return local_app::set_shuffle(state).await;
    }
    match client_for(args).await {
        Ok(client) => client.set_shuffle(state, opt_str(args, "device_id")).await,
        Err(SpotifyAuthError::NotConnected(_)) if local_app::is_local_spotify_installed() => {
            local_app::set_shuffle(state).await
        }
        Err(error) => Err(error.to_string()),
    }
}

async fn handle_repeat(args: &Value) -> Result<Value, String> {
    let state = require_str(args, "state")?;
    if !matches!(state, "track" | "context" | "off") {
        return Err("'state' must be one of: track, context, off.".to_string());
    }
    if force_local(args) {
        return local_app::set_repeat(state).await;
    }
    match client_for(args).await {
        Ok(client) => client.set_repeat(state, opt_str(args, "device_id")).await,
        Err(SpotifyAuthError::NotConnected(_)) if local_app::is_local_spotify_installed() => {
            local_app::set_repeat(state).await
        }
        Err(error) => Err(error.to_string()),
    }
}

async fn handle_list_devices(args: &Value) -> Result<Value, String> {
    let client = client_required(args).await?;
    client.list_devices().await
}

async fn handle_transfer_playback(args: &Value) -> Result<Value, String> {
    let device_id = require_str(args, "device_id")?;
    let play = args.get("play").and_then(Value::as_bool);
    let client = client_required(args).await?;
    client.transfer_playback(device_id, play).await
}

async fn handle_search(args: &Value) -> Result<Value, String> {
    let query = require_str(args, "query")?;
    let types = opt_string_array(args, "types")?.unwrap_or_else(|| vec!["track".to_string()]);
    if types.is_empty() {
        return Err("'types' must contain at least one type.".to_string());
    }
    for kind in &types {
        if !matches!(
            kind.as_str(),
            "track" | "album" | "artist" | "playlist" | "show" | "episode"
        ) {
            return Err(format!(
                "Invalid search type '{kind}'. Expected track, album, artist, playlist, show, or episode."
            ));
        }
    }
    let limit = opt_u32(args, "limit", 10);
    let offset = opt_u32(args, "offset", 0);
    let market = opt_str(args, "market");
    let client = client_required(args).await?;
    client.search(query, &types, limit, offset, market).await
}

async fn handle_get_queue(args: &Value) -> Result<Value, String> {
    let client = client_required(args).await?;
    client.get_queue().await
}

async fn handle_add_to_queue(args: &Value) -> Result<Value, String> {
    let uri = require_str(args, "uri")?;
    let client = client_required(args).await?;
    client.add_to_queue(uri, opt_str(args, "device_id")).await
}

async fn handle_list_playlists(args: &Value) -> Result<Value, String> {
    let limit = opt_u32(args, "limit", 20);
    let offset = opt_u32(args, "offset", 0);
    let client = client_required(args).await?;
    client.list_playlists(limit, offset).await
}

async fn handle_get_playlist(args: &Value) -> Result<Value, String> {
    let playlist_id = require_str(args, "playlist_id")?;
    let limit = opt_u32(args, "limit", 50);
    let offset = opt_u32(args, "offset", 0);
    let market = opt_str(args, "market");
    let client = client_required(args).await?;
    client
        .get_playlist(playlist_id, limit, offset, market)
        .await
}

async fn handle_create_playlist(args: &Value) -> Result<Value, String> {
    let name = require_str(args, "name")?;
    let description = opt_str(args, "description");
    let public = args.get("public").and_then(Value::as_bool);
    let collaborative = args.get("collaborative").and_then(Value::as_bool);
    let client = client_required(args).await?;
    client
        .create_playlist(name, description, public, collaborative)
        .await
}

async fn handle_modify_playlist_tracks(args: &Value) -> Result<Value, String> {
    let playlist_id = require_str(args, "playlist_id")?;
    let action = require_str(args, "action")?;
    let uris = opt_string_array(args, "uris")?;
    let position = args
        .get("position")
        .and_then(Value::as_u64)
        .map(|v| v as u32);
    let range_start = args
        .get("range_start")
        .and_then(Value::as_u64)
        .map(|v| v as u32);
    let insert_before = args
        .get("insert_before")
        .and_then(Value::as_u64)
        .map(|v| v as u32);
    let range_length = args
        .get("range_length")
        .and_then(Value::as_u64)
        .map(|v| v as u32);
    let snapshot_id = opt_str(args, "snapshot_id");
    let client = client_required(args).await?;
    client
        .modify_playlist_tracks(
            playlist_id,
            action,
            uris,
            position,
            range_start,
            insert_before,
            range_length,
            snapshot_id,
        )
        .await
}

async fn handle_saved_tracks(args: &Value) -> Result<Value, String> {
    let limit = opt_u32(args, "limit", 20);
    let offset = opt_u32(args, "offset", 0);
    let market = opt_str(args, "market");
    let client = client_required(args).await?;
    client.saved_tracks(limit, offset, market).await
}

async fn handle_save_tracks(args: &Value) -> Result<Value, String> {
    let ids = opt_string_array(args, "ids")?
        .filter(|list| !list.is_empty())
        .ok_or_else(|| "Missing required non-empty array parameter 'ids'.".to_string())?;
    let client = client_required(args).await?;
    client.save_tracks(ids).await
}

async fn handle_remove_saved_tracks(args: &Value) -> Result<Value, String> {
    let ids = opt_string_array(args, "ids")?
        .filter(|list| !list.is_empty())
        .ok_or_else(|| "Missing required non-empty array parameter 'ids'.".to_string())?;
    let client = client_required(args).await?;
    client.remove_saved_tracks(ids).await
}

async fn handle_recently_played(args: &Value) -> Result<Value, String> {
    let limit = opt_u32(args, "limit", 20);
    let after = args.get("after").and_then(Value::as_u64);
    let before = args.get("before").and_then(Value::as_u64);
    let client = client_required(args).await?;
    client.recently_played(limit, after, before).await
}

async fn handle_top_items(args: &Value) -> Result<Value, String> {
    let item_type = require_str(args, "type")?;
    let time_range = opt_str(args, "time_range").unwrap_or("medium_term");
    if !matches!(time_range, "short_term" | "medium_term" | "long_term") {
        return Err("'time_range' must be short_term, medium_term, or long_term.".to_string());
    }
    let limit = opt_u32(args, "limit", 20);
    let offset = opt_u32(args, "offset", 0);
    let client = client_required(args).await?;
    client.top_items(item_type, time_range, limit, offset).await
}

fn opt_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn require_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    opt_str(args, key).ok_or_else(|| format!("Missing required string parameter '{key}'."))
}

fn require_u64(args: &Value, key: &str) -> Result<u64, String> {
    args.get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("Missing required non-negative integer parameter '{key}'."))
}

fn require_bool(args: &Value, key: &str) -> Result<bool, String> {
    args.get(key)
        .and_then(Value::as_bool)
        .ok_or_else(|| format!("Missing required boolean parameter '{key}'."))
}

fn opt_u32(args: &Value, key: &str, default: u32) -> u32 {
    args.get(key)
        .and_then(Value::as_u64)
        .map(|value| value.min(u32::MAX as u64) as u32)
        .unwrap_or(default)
}

fn opt_string_array(args: &Value, key: &str) -> Result<Option<Vec<String>>, String> {
    let Some(value) = args.get(key) else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let Some(array) = value.as_array() else {
        return Err(format!("Parameter '{key}' must be an array of strings."));
    };
    let mut out = Vec::with_capacity(array.len());
    for item in array {
        let Some(text) = item.as_str() else {
            return Err(format!("Every item in '{key}' must be a string."));
        };
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            out.push(trimmed.to_string());
        }
    }
    Ok(Some(out))
}
