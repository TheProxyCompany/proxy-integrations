//! Async Spotify Web API v1 client with compact response normalization.

use reqwest::{Client, Method, StatusCode};
use serde_json::{json, Map, Value};

const SPOTIFY_API_ROOT: &str = "https://api.spotify.com/v1";

pub struct SpotifyClient {
    http: Client,
    access_token: String,
}

impl SpotifyClient {
    pub fn new(access_token: String) -> Self {
        Self {
            http: Client::new(),
            access_token,
        }
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, String)],
        body: Option<Value>,
    ) -> Result<Option<Value>, String> {
        let url = format!("{SPOTIFY_API_ROOT}{path}");
        let mut req = self
            .http
            .request(method, &url)
            .bearer_auth(&self.access_token)
            .header("Accept", "application/json");

        if !query.is_empty() {
            req = req.query(query);
        }
        if let Some(json_body) = body {
            req = req.json(&json_body);
        }

        let response = req
            .send()
            .await
            .map_err(|error| format!("Spotify request failed: {error}"))?;
        let status = response.status();

        if status == StatusCode::NO_CONTENT {
            return Ok(None);
        }

        let retry_after = response
            .headers()
            .get("Retry-After")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let text = response
            .text()
            .await
            .map_err(|error| format!("Failed to read Spotify response body: {error}"))?;

        if !status.is_success() {
            return Err(format_api_error(status, &text, retry_after.as_deref()));
        }

        if text.trim().is_empty() {
            return Ok(None);
        }

        serde_json::from_str::<Value>(&text)
            .map(Some)
            .map_err(|error| format!("Failed to parse Spotify JSON response: {error}"))
    }

    pub async fn get_current_user(&self) -> Result<Value, String> {
        self.request(Method::GET, "/me", &[], None)
            .await?
            .ok_or_else(|| "Spotify /me returned an empty response".to_string())
    }

    pub async fn playback_state(&self, market: Option<&str>) -> Result<Value, String> {
        let mut query = vec![("additional_types", "track,episode".to_string())];
        if let Some(market) = market {
            query.push(("market", market.to_string()));
        }
        let Some(raw) = self
            .request(Method::GET, "/me/player", &query, None)
            .await?
        else {
            return Ok(json!({
                "source": "spotify_web_api",
                "active": false,
                "is_playing": false,
                "note": "No active Spotify playback session."
            }));
        };

        Ok(json!({
            "source": "spotify_web_api",
            "active": true,
            "is_playing": raw.get("is_playing").and_then(Value::as_bool).unwrap_or(false),
            "progress_ms": raw.get("progress_ms").and_then(Value::as_u64),
            "shuffle_state": raw.get("shuffle_state").and_then(Value::as_bool),
            "repeat_state": raw.get("repeat_state").and_then(Value::as_str),
            "currently_playing_type": raw.get("currently_playing_type").and_then(Value::as_str),
            "device": raw.get("device").map(compact_device).unwrap_or(Value::Null),
            "context": raw.get("context").map(compact_context).unwrap_or(Value::Null),
            "item": raw.get("item").map(compact_playable_item).unwrap_or(Value::Null),
        }))
    }

    pub async fn play(
        &self,
        device_id: Option<&str>,
        context_uri: Option<&str>,
        uris: Option<Vec<String>>,
        offset: Option<Value>,
        position_ms: Option<u64>,
    ) -> Result<Value, String> {
        let mut query = Vec::new();
        if let Some(device_id) = device_id {
            query.push(("device_id", device_id.to_string()));
        }
        let mut body = Map::new();
        if let Some(context_uri) = context_uri {
            body.insert(
                "context_uri".to_string(),
                Value::String(context_uri.to_string()),
            );
        }
        if let Some(uris) = uris {
            body.insert(
                "uris".to_string(),
                Value::Array(uris.into_iter().map(Value::String).collect()),
            );
        }
        if let Some(offset) = offset {
            body.insert("offset".to_string(), offset);
        }
        if let Some(position_ms) = position_ms {
            body.insert("position_ms".to_string(), Value::Number(position_ms.into()));
        }
        let payload = if body.is_empty() {
            None
        } else {
            Some(Value::Object(body))
        };
        self.request(Method::PUT, "/me/player/play", &query, payload)
            .await?;
        Ok(json!({ "ok": true, "source": "spotify_web_api", "action": "play" }))
    }

    pub async fn pause(&self, device_id: Option<&str>) -> Result<Value, String> {
        let query = device_query(device_id);
        self.request(Method::PUT, "/me/player/pause", &query, None)
            .await?;
        Ok(json!({ "ok": true, "source": "spotify_web_api", "action": "pause" }))
    }

    pub async fn next_track(&self, device_id: Option<&str>) -> Result<Value, String> {
        let query = device_query(device_id);
        self.request(Method::POST, "/me/player/next", &query, None)
            .await?;
        Ok(json!({ "ok": true, "source": "spotify_web_api", "action": "next" }))
    }

    pub async fn previous_track(&self, device_id: Option<&str>) -> Result<Value, String> {
        let query = device_query(device_id);
        self.request(Method::POST, "/me/player/previous", &query, None)
            .await?;
        Ok(json!({ "ok": true, "source": "spotify_web_api", "action": "previous" }))
    }

    pub async fn seek(&self, position_ms: u64, device_id: Option<&str>) -> Result<Value, String> {
        let mut query = vec![("position_ms", position_ms.to_string())];
        if let Some(device_id) = device_id {
            query.push(("device_id", device_id.to_string()));
        }
        self.request(Method::PUT, "/me/player/seek", &query, None)
            .await?;
        Ok(json!({
            "ok": true,
            "source": "spotify_web_api",
            "action": "seek",
            "position_ms": position_ms,
        }))
    }

    pub async fn set_volume(
        &self,
        volume_percent: u8,
        device_id: Option<&str>,
    ) -> Result<Value, String> {
        let clamped = volume_percent.min(100);
        let mut query = vec![("volume_percent", clamped.to_string())];
        if let Some(device_id) = device_id {
            query.push(("device_id", device_id.to_string()));
        }
        self.request(Method::PUT, "/me/player/volume", &query, None)
            .await?;
        Ok(json!({
            "ok": true,
            "source": "spotify_web_api",
            "action": "volume",
            "volume_percent": clamped,
        }))
    }

    pub async fn set_shuffle(&self, state: bool, device_id: Option<&str>) -> Result<Value, String> {
        let mut query = vec![("state", state.to_string())];
        if let Some(device_id) = device_id {
            query.push(("device_id", device_id.to_string()));
        }
        self.request(Method::PUT, "/me/player/shuffle", &query, None)
            .await?;
        Ok(json!({
            "ok": true,
            "source": "spotify_web_api",
            "action": "shuffle",
            "state": state,
        }))
    }

    pub async fn set_repeat(&self, state: &str, device_id: Option<&str>) -> Result<Value, String> {
        let mut query = vec![("state", state.to_string())];
        if let Some(device_id) = device_id {
            query.push(("device_id", device_id.to_string()));
        }
        self.request(Method::PUT, "/me/player/repeat", &query, None)
            .await?;
        Ok(json!({
            "ok": true,
            "source": "spotify_web_api",
            "action": "repeat",
            "state": state,
        }))
    }

    pub async fn list_devices(&self) -> Result<Value, String> {
        let raw = self
            .request(Method::GET, "/me/player/devices", &[], None)
            .await?
            .unwrap_or_else(|| json!({ "devices": [] }));
        let devices = raw
            .get("devices")
            .and_then(Value::as_array)
            .map(|items| items.iter().map(compact_device).collect::<Vec<_>>())
            .unwrap_or_default();
        Ok(json!({
            "source": "spotify_web_api",
            "devices": devices,
        }))
    }

    pub async fn transfer_playback(
        &self,
        device_id: &str,
        play: Option<bool>,
    ) -> Result<Value, String> {
        let mut body = json!({ "device_ids": [device_id] });
        if let Some(play) = play {
            body["play"] = Value::Bool(play);
        }
        self.request(Method::PUT, "/me/player", &[], Some(body))
            .await?;
        Ok(json!({
            "ok": true,
            "source": "spotify_web_api",
            "action": "transfer_playback",
            "device_id": device_id,
            "play": play,
        }))
    }

    pub async fn search(
        &self,
        query_text: &str,
        types: &[String],
        limit: u32,
        offset: u32,
        market: Option<&str>,
    ) -> Result<Value, String> {
        let mut query = vec![
            ("q", query_text.to_string()),
            ("type", types.join(",")),
            ("limit", limit.clamp(1, 50).to_string()),
            ("offset", offset.to_string()),
        ];
        if let Some(market) = market {
            query.push(("market", market.to_string()));
        }
        let raw = self
            .request(Method::GET, "/search", &query, None)
            .await?
            .unwrap_or_else(|| json!({}));

        let mut out = Map::new();
        out.insert("source".to_string(), json!("spotify_web_api"));
        out.insert("query".to_string(), json!(query_text));
        if let Some(tracks) = raw.get("tracks") {
            out.insert("tracks".to_string(), compact_paging(tracks, compact_track));
        }
        if let Some(albums) = raw.get("albums") {
            out.insert("albums".to_string(), compact_paging(albums, compact_album));
        }
        if let Some(artists) = raw.get("artists") {
            out.insert(
                "artists".to_string(),
                compact_paging(artists, compact_artist),
            );
        }
        if let Some(playlists) = raw.get("playlists") {
            out.insert(
                "playlists".to_string(),
                compact_paging(playlists, compact_playlist_summary),
            );
        }
        if let Some(shows) = raw.get("shows") {
            out.insert("shows".to_string(), compact_paging(shows, compact_show));
        }
        if let Some(episodes) = raw.get("episodes") {
            out.insert(
                "episodes".to_string(),
                compact_paging(episodes, compact_episode),
            );
        }
        Ok(Value::Object(out))
    }

    pub async fn get_queue(&self) -> Result<Value, String> {
        let raw = self
            .request(Method::GET, "/me/player/queue", &[], None)
            .await?
            .unwrap_or_else(|| json!({}));
        let queue = raw
            .get("queue")
            .and_then(Value::as_array)
            .map(|items| items.iter().map(compact_playable_item).collect::<Vec<_>>())
            .unwrap_or_default();
        Ok(json!({
            "source": "spotify_web_api",
            "currently_playing": raw.get("currently_playing").map(compact_playable_item).unwrap_or(Value::Null),
            "queue": queue,
        }))
    }

    pub async fn add_to_queue(&self, uri: &str, device_id: Option<&str>) -> Result<Value, String> {
        let mut query = vec![("uri", uri.to_string())];
        if let Some(device_id) = device_id {
            query.push(("device_id", device_id.to_string()));
        }
        self.request(Method::POST, "/me/player/queue", &query, None)
            .await?;
        Ok(json!({
            "ok": true,
            "source": "spotify_web_api",
            "action": "add_to_queue",
            "uri": uri,
        }))
    }

    pub async fn list_playlists(&self, limit: u32, offset: u32) -> Result<Value, String> {
        let query = vec![
            ("limit", limit.clamp(1, 50).to_string()),
            ("offset", offset.to_string()),
        ];
        let raw = self
            .request(Method::GET, "/me/playlists", &query, None)
            .await?
            .unwrap_or_else(|| json!({}));
        let mut result = compact_paging(&raw, compact_playlist_summary);
        if let Some(map) = result.as_object_mut() {
            map.insert("source".to_string(), json!("spotify_web_api"));
        }
        Ok(result)
    }

    pub async fn get_playlist(
        &self,
        playlist_id: &str,
        limit: u32,
        offset: u32,
        market: Option<&str>,
    ) -> Result<Value, String> {
        let id = strip_spotify_id(playlist_id, "playlist");
        let encoded_id = urlencoding::encode(&id);
        let mut meta_query = Vec::new();
        if let Some(market) = market {
            meta_query.push(("market", market.to_string()));
        }
        let meta = self
            .request(
                Method::GET,
                &format!("/playlists/{encoded_id}"),
                &meta_query,
                None,
            )
            .await?
            .unwrap_or_else(|| json!({}));

        let mut tracks_query = vec![
            ("limit", limit.clamp(1, 100).to_string()),
            ("offset", offset.to_string()),
        ];
        if let Some(market) = market {
            tracks_query.push(("market", market.to_string()));
        }
        let tracks_raw = self
            .request(
                Method::GET,
                &format!("/playlists/{encoded_id}/tracks"),
                &tracks_query,
                None,
            )
            .await?
            .unwrap_or_else(|| json!({}));

        let tracks = compact_paging(&tracks_raw, compact_playlist_track_item);
        Ok(json!({
            "source": "spotify_web_api",
            "playlist": compact_playlist_summary(&meta),
            "tracks": tracks,
        }))
    }

    pub async fn create_playlist(
        &self,
        name: &str,
        description: Option<&str>,
        public: Option<bool>,
        collaborative: Option<bool>,
    ) -> Result<Value, String> {
        let me = self.get_current_user().await?;
        let user_id = me
            .get("id")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| "Spotify /me response did not include a user id".to_string())?;
        let encoded_user = urlencoding::encode(user_id);

        let mut body = Map::new();
        body.insert("name".to_string(), Value::String(name.to_string()));
        if let Some(description) = description {
            body.insert(
                "description".to_string(),
                Value::String(description.to_string()),
            );
        }
        if let Some(public) = public {
            body.insert("public".to_string(), Value::Bool(public));
        }
        if let Some(collaborative) = collaborative {
            body.insert("collaborative".to_string(), Value::Bool(collaborative));
        }

        let created = self
            .request(
                Method::POST,
                &format!("/users/{encoded_user}/playlists"),
                &[],
                Some(Value::Object(body)),
            )
            .await?
            .unwrap_or_else(|| json!({}));

        Ok(json!({
            "ok": true,
            "source": "spotify_web_api",
            "playlist": compact_playlist_summary(&created),
        }))
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn modify_playlist_tracks(
        &self,
        playlist_id: &str,
        action: &str,
        uris: Option<Vec<String>>,
        position: Option<u32>,
        range_start: Option<u32>,
        insert_before: Option<u32>,
        range_length: Option<u32>,
        snapshot_id: Option<&str>,
    ) -> Result<Value, String> {
        let id = strip_spotify_id(playlist_id, "playlist");
        let encoded_id = urlencoding::encode(&id);
        let path = format!("/playlists/{encoded_id}/tracks");

        let response = match action {
            "add" => {
                let uris = uris.filter(|list| !list.is_empty()).ok_or_else(|| {
                    "modify_playlist_tracks with action='add' requires non-empty 'uris'".to_string()
                })?;
                let mut body = json!({ "uris": uris });
                if let Some(position) = position {
                    body["position"] = json!(position);
                }
                self.request(Method::POST, &path, &[], Some(body)).await?
            }
            "remove" => {
                let uris = uris.filter(|list| !list.is_empty()).ok_or_else(|| {
                    "modify_playlist_tracks with action='remove' requires non-empty 'uris'"
                        .to_string()
                })?;
                let tracks: Vec<Value> =
                    uris.into_iter().map(|uri| json!({ "uri": uri })).collect();
                let mut body = json!({ "tracks": tracks });
                if let Some(snapshot_id) = snapshot_id {
                    body["snapshot_id"] = json!(snapshot_id);
                }
                self.request(Method::DELETE, &path, &[], Some(body)).await?
            }
            "replace" => {
                let uris = uris.unwrap_or_default();
                let body = json!({ "uris": uris });
                self.request(Method::PUT, &path, &[], Some(body)).await?
            }
            "reorder" => {
                let range_start = range_start.ok_or_else(|| {
                    "modify_playlist_tracks with action='reorder' requires 'range_start'"
                        .to_string()
                })?;
                let insert_before = insert_before.ok_or_else(|| {
                    "modify_playlist_tracks with action='reorder' requires 'insert_before'"
                        .to_string()
                })?;
                let mut body = json!({
                    "range_start": range_start,
                    "insert_before": insert_before,
                });
                if let Some(range_length) = range_length {
                    body["range_length"] = json!(range_length);
                }
                if let Some(snapshot_id) = snapshot_id {
                    body["snapshot_id"] = json!(snapshot_id);
                }
                self.request(Method::PUT, &path, &[], Some(body)).await?
            }
            other => {
                return Err(format!(
                    "Unsupported action '{other}'. Expected one of: add, remove, replace, reorder."
                ));
            }
        };

        Ok(json!({
            "ok": true,
            "source": "spotify_web_api",
            "playlist_id": id,
            "action": action,
            "snapshot_id": response.as_ref().and_then(|v| v.get("snapshot_id")).cloned().unwrap_or(Value::Null),
        }))
    }

    pub async fn saved_tracks(
        &self,
        limit: u32,
        offset: u32,
        market: Option<&str>,
    ) -> Result<Value, String> {
        let mut query = vec![
            ("limit", limit.clamp(1, 50).to_string()),
            ("offset", offset.to_string()),
        ];
        if let Some(market) = market {
            query.push(("market", market.to_string()));
        }
        let raw = self
            .request(Method::GET, "/me/tracks", &query, None)
            .await?
            .unwrap_or_else(|| json!({}));
        let mut result = compact_paging(&raw, compact_saved_track_item);
        if let Some(map) = result.as_object_mut() {
            map.insert("source".to_string(), json!("spotify_web_api"));
        }
        Ok(result)
    }

    pub async fn save_tracks(&self, ids: Vec<String>) -> Result<Value, String> {
        let normalized = normalize_track_ids(ids)?;
        self.request(
            Method::PUT,
            "/me/tracks",
            &[],
            Some(json!({ "ids": normalized })),
        )
        .await?;
        Ok(json!({
            "ok": true,
            "source": "spotify_web_api",
            "action": "save_tracks",
            "ids": normalized,
        }))
    }

    pub async fn remove_saved_tracks(&self, ids: Vec<String>) -> Result<Value, String> {
        let normalized = normalize_track_ids(ids)?;
        self.request(
            Method::DELETE,
            "/me/tracks",
            &[],
            Some(json!({ "ids": normalized })),
        )
        .await?;
        Ok(json!({
            "ok": true,
            "source": "spotify_web_api",
            "action": "remove_saved_tracks",
            "ids": normalized,
        }))
    }

    pub async fn recently_played(
        &self,
        limit: u32,
        after: Option<u64>,
        before: Option<u64>,
    ) -> Result<Value, String> {
        let mut query = vec![("limit", limit.clamp(1, 50).to_string())];
        if let Some(after) = after {
            query.push(("after", after.to_string()));
        } else if let Some(before) = before {
            query.push(("before", before.to_string()));
        }
        let raw = self
            .request(Method::GET, "/me/player/recently-played", &query, None)
            .await?
            .unwrap_or_else(|| json!({}));

        let items = raw
            .get("items")
            .and_then(Value::as_array)
            .map(|list| {
                list.iter()
                    .map(|entry| {
                        json!({
                            "played_at": entry.get("played_at").and_then(Value::as_str),
                            "context": entry.get("context").map(compact_context).unwrap_or(Value::Null),
                            "track": entry.get("track").map(compact_track).unwrap_or(Value::Null),
                        })
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();

        Ok(json!({
            "source": "spotify_web_api",
            "items": items,
            "cursors": raw.get("cursors").cloned().unwrap_or(Value::Null),
        }))
    }

    pub async fn top_items(
        &self,
        item_type: &str,
        time_range: &str,
        limit: u32,
        offset: u32,
    ) -> Result<Value, String> {
        let path = match item_type {
            "tracks" => "/me/top/tracks",
            "artists" => "/me/top/artists",
            other => {
                return Err(format!(
                    "Invalid top item type '{other}'. Expected 'tracks' or 'artists'."
                ));
            }
        };
        let query = vec![
            ("time_range", time_range.to_string()),
            ("limit", limit.clamp(1, 50).to_string()),
            ("offset", offset.to_string()),
        ];
        let raw = self
            .request(Method::GET, path, &query, None)
            .await?
            .unwrap_or_else(|| json!({}));

        let mut result = if item_type == "tracks" {
            compact_paging(&raw, compact_track)
        } else {
            compact_paging(&raw, compact_artist)
        };
        if let Some(map) = result.as_object_mut() {
            map.insert("source".to_string(), json!("spotify_web_api"));
            map.insert("type".to_string(), json!(item_type));
            map.insert("time_range".to_string(), json!(time_range));
        }
        Ok(result)
    }
}

fn device_query(device_id: Option<&str>) -> Vec<(&'static str, String)> {
    device_id
        .map(|id| vec![("device_id", id.to_string())])
        .unwrap_or_default()
}

pub fn strip_spotify_id(raw: &str, expected_kind: &str) -> String {
    let trimmed = raw.trim();
    let prefix = format!("spotify:{expected_kind}:");
    if let Some(id) = trimmed.strip_prefix(&prefix) {
        return id.to_string();
    }
    if let Some(rest) = trimmed
        .strip_prefix("https://open.spotify.com/")
        .or_else(|| trimmed.strip_prefix("http://open.spotify.com/"))
    {
        let segment = rest.split('?').next().unwrap_or(rest);
        let kind_prefix = format!("{expected_kind}/");
        if let Some(id) = segment.strip_prefix(&kind_prefix) {
            return id.trim_end_matches('/').to_string();
        }
    }
    trimmed.to_string()
}

fn normalize_track_ids(ids: Vec<String>) -> Result<Vec<String>, String> {
    let normalized: Vec<String> = ids
        .into_iter()
        .map(|id| strip_spotify_id(&id, "track"))
        .filter(|id| !id.is_empty())
        .collect();
    if normalized.is_empty() {
        return Err("Provide at least one Spotify track ID or URI.".to_string());
    }
    if normalized.len() > 50 {
        return Err("Spotify accepts at most 50 track IDs per request.".to_string());
    }
    Ok(normalized)
}

fn format_api_error(status: StatusCode, body: &str, retry_after: Option<&str>) -> String {
    let detail = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| {
            let err = v.get("error")?;
            let message = err.get("message").and_then(Value::as_str)?;
            let reason = err.get("reason").and_then(Value::as_str);
            Some(match reason {
                Some(reason) => format!("{message} ({reason})"),
                None => message.to_string(),
            })
        })
        .unwrap_or_else(|| body.trim().to_string());

    if status == StatusCode::TOO_MANY_REQUESTS {
        if let Some(retry_after) = retry_after {
            return format!(
                "Spotify rate limit exceeded (429). Retry after {retry_after}s: {detail}"
            );
        }
    }
    if status == StatusCode::UNAUTHORIZED {
        return format!(
            "Spotify returned 401 Unauthorized ({detail}). Reconnect your Spotify account in Proxy Setup."
        );
    }
    format!("Spotify API error ({status}): {detail}")
}

fn compact_paging(raw: &Value, item_fn: fn(&Value) -> Value) -> Value {
    let items = raw
        .get("items")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter(|item| !item.is_null())
                .map(item_fn)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    json!({
        "items": items,
        "total": raw.get("total").and_then(Value::as_u64),
        "limit": raw.get("limit").and_then(Value::as_u64),
        "offset": raw.get("offset").and_then(Value::as_u64),
        "has_more": raw.get("next").and_then(Value::as_str).is_some(),
    })
}

fn compact_device(raw: &Value) -> Value {
    json!({
        "id": raw.get("id").and_then(Value::as_str),
        "name": raw.get("name").and_then(Value::as_str),
        "type": raw.get("type").and_then(Value::as_str),
        "is_active": raw.get("is_active").and_then(Value::as_bool),
        "is_private_session": raw.get("is_private_session").and_then(Value::as_bool),
        "is_restricted": raw.get("is_restricted").and_then(Value::as_bool),
        "volume_percent": raw.get("volume_percent").and_then(Value::as_u64),
    })
}

fn compact_context(raw: &Value) -> Value {
    json!({
        "type": raw.get("type").and_then(Value::as_str),
        "uri": raw.get("uri").and_then(Value::as_str),
        "url": raw.pointer("/external_urls/spotify").and_then(Value::as_str),
    })
}

fn compact_playable_item(raw: &Value) -> Value {
    match raw.get("type").and_then(Value::as_str) {
        Some("episode") => compact_episode(raw),
        _ => compact_track(raw),
    }
}

fn compact_track(raw: &Value) -> Value {
    let artists: Vec<&str> = raw
        .get("artists")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|artist| artist.get("name").and_then(Value::as_str))
                .collect()
        })
        .unwrap_or_default();
    json!({
        "id": raw.get("id").and_then(Value::as_str),
        "uri": raw.get("uri").and_then(Value::as_str),
        "name": raw.get("name").and_then(Value::as_str),
        "artists": artists,
        "album": raw.pointer("/album/name").and_then(Value::as_str),
        "album_uri": raw.pointer("/album/uri").and_then(Value::as_str),
        "duration_ms": raw.get("duration_ms").and_then(Value::as_u64),
        "explicit": raw.get("explicit").and_then(Value::as_bool),
        "popularity": raw.get("popularity").and_then(Value::as_u64),
        "url": raw.pointer("/external_urls/spotify").and_then(Value::as_str),
    })
}

fn compact_album(raw: &Value) -> Value {
    let artists: Vec<&str> = raw
        .get("artists")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|artist| artist.get("name").and_then(Value::as_str))
                .collect()
        })
        .unwrap_or_default();
    json!({
        "id": raw.get("id").and_then(Value::as_str),
        "uri": raw.get("uri").and_then(Value::as_str),
        "name": raw.get("name").and_then(Value::as_str),
        "album_type": raw.get("album_type").and_then(Value::as_str),
        "artists": artists,
        "release_date": raw.get("release_date").and_then(Value::as_str),
        "total_tracks": raw.get("total_tracks").and_then(Value::as_u64),
        "url": raw.pointer("/external_urls/spotify").and_then(Value::as_str),
    })
}

fn compact_artist(raw: &Value) -> Value {
    json!({
        "id": raw.get("id").and_then(Value::as_str),
        "uri": raw.get("uri").and_then(Value::as_str),
        "name": raw.get("name").and_then(Value::as_str),
        "genres": raw.get("genres").cloned().unwrap_or_else(|| json!([])),
        "followers": raw.pointer("/followers/total").and_then(Value::as_u64),
        "popularity": raw.get("popularity").and_then(Value::as_u64),
        "url": raw.pointer("/external_urls/spotify").and_then(Value::as_str),
    })
}

fn compact_playlist_summary(raw: &Value) -> Value {
    json!({
        "id": raw.get("id").and_then(Value::as_str),
        "uri": raw.get("uri").and_then(Value::as_str),
        "name": raw.get("name").and_then(Value::as_str),
        "description": raw.get("description").and_then(Value::as_str),
        "owner": raw.pointer("/owner/display_name").or_else(|| raw.pointer("/owner/id")).and_then(Value::as_str),
        "public": raw.get("public").and_then(Value::as_bool),
        "collaborative": raw.get("collaborative").and_then(Value::as_bool),
        "total_tracks": raw.pointer("/tracks/total").and_then(Value::as_u64),
        "snapshot_id": raw.get("snapshot_id").and_then(Value::as_str),
        "url": raw.pointer("/external_urls/spotify").and_then(Value::as_str),
    })
}

fn compact_playlist_track_item(raw: &Value) -> Value {
    json!({
        "added_at": raw.get("added_at").and_then(Value::as_str),
        "added_by": raw.pointer("/added_by/id").and_then(Value::as_str),
        "track": raw.get("track").map(compact_playable_item).unwrap_or(Value::Null),
    })
}

fn compact_saved_track_item(raw: &Value) -> Value {
    json!({
        "added_at": raw.get("added_at").and_then(Value::as_str),
        "track": raw.get("track").map(compact_track).unwrap_or(Value::Null),
    })
}

fn compact_show(raw: &Value) -> Value {
    json!({
        "id": raw.get("id").and_then(Value::as_str),
        "uri": raw.get("uri").and_then(Value::as_str),
        "name": raw.get("name").and_then(Value::as_str),
        "publisher": raw.get("publisher").and_then(Value::as_str),
        "description": raw.get("description").and_then(Value::as_str),
        "total_episodes": raw.get("total_episodes").and_then(Value::as_u64),
        "url": raw.pointer("/external_urls/spotify").and_then(Value::as_str),
    })
}

fn compact_episode(raw: &Value) -> Value {
    json!({
        "id": raw.get("id").and_then(Value::as_str),
        "uri": raw.get("uri").and_then(Value::as_str),
        "name": raw.get("name").and_then(Value::as_str),
        "show": raw.pointer("/show/name").and_then(Value::as_str),
        "release_date": raw.get("release_date").and_then(Value::as_str),
        "duration_ms": raw.get("duration_ms").and_then(Value::as_u64),
        "description": raw.get("description").and_then(Value::as_str),
        "url": raw.pointer("/external_urls/spotify").and_then(Value::as_str),
    })
}
