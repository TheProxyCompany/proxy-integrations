//! Local macOS Spotify desktop app control fallback via AppleScript.
//!
//! Used when no Spotify Web API OAuth account is connected (or when explicitly
//! requested via `use_local_app: true`) for local playback inspection and control.

use serde_json::{json, Value};

#[cfg(target_os = "macos")]
use std::path::Path;
#[cfg(target_os = "macos")]
use tokio::process::Command;

pub fn is_local_spotify_installed() -> bool {
    #[cfg(target_os = "macos")]
    {
        Path::new("/Applications/Spotify.app").exists()
            || dirs::home_dir()
                .map(|home| home.join("Applications/Spotify.app").exists())
                .unwrap_or(false)
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

#[cfg(target_os = "macos")]
fn escape_applescript_string(input: &str) -> String {
    input.replace('\\', "\\\\").replace('"', "\\\"")
}

#[cfg(target_os = "macos")]
async fn run_osascript(script: &str) -> Result<String, String> {
    let output = Command::new("/usr/bin/osascript")
        .arg("-e")
        .arg(script)
        .output()
        .await
        .map_err(|error| format!("Failed to invoke osascript: {error}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            format!("Spotify AppleScript failed with status {}", output.status)
        } else {
            stderr
        });
    }

    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

#[cfg(target_os = "macos")]
pub async fn ensure_spotify_running() -> Result<(), String> {
    if !is_local_spotify_installed() {
        return Err(
            "Spotify desktop app is not installed on this Mac and no Spotify OAuth account is connected."
                .to_string(),
        );
    }
    let running = run_osascript(r#"application "Spotify" is running"#)
        .await
        .unwrap_or_default();
    if running != "true" {
        let status = Command::new("/usr/bin/open")
            .args(["-a", "Spotify"])
            .status()
            .await
            .map_err(|error| format!("Failed to launch Spotify.app: {error}"))?;
        if !status.success() {
            return Err("Failed to launch Spotify desktop app.".to_string());
        }
        tokio::time::sleep(std::time::Duration::from_millis(800)).await;
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
pub async fn ensure_spotify_running() -> Result<(), String> {
    Err("Local Spotify desktop app fallback is only supported on macOS.".to_string())
}

pub async fn playback_state() -> Result<Value, String> {
    #[cfg(target_os = "macos")]
    {
        if !is_local_spotify_installed() {
            return Err(
                "No Spotify OAuth account is connected and Spotify.app is not installed."
                    .to_string(),
            );
        }
        let running = run_osascript(r#"application "Spotify" is running"#)
            .await
            .unwrap_or_default();
        if running != "true" {
            return Ok(json!({
                "source": "local_app",
                "app_running": false,
                "is_playing": false,
                "note": "Local Spotify.app is not running. Connect Spotify in Proxy Setup for full Web API playback, devices, playlists, and library tools."
            }));
        }

        let script = r#"
tell application "Spotify"
    set st to player state as string
    set vol to sound volume
    set shuf to shuffling
    set rep to repeating
    set pos to player position
    if st is "stopped" then
        return st & "||" & vol & "||" & shuf & "||" & rep & "||" & pos & "||||||||"
    else
        set trName to name of current track
        set trArtist to artist of current track
        set trAlbum to album of current track
        set trId to id of current track
        set trDur to duration of current track
        return st & "||" & vol & "||" & shuf & "||" & rep & "||" & pos & "||" & trName & "||" & trArtist & "||" & trAlbum & "||" & trId & "||" & trDur
    end if
end tell
"#;
        let raw = run_osascript(script).await?;
        let parts: Vec<&str> = raw.split("||").collect();
        let state = parts.first().copied().unwrap_or("stopped");
        let volume = parts.get(1).and_then(|v| v.parse::<u64>().ok());
        let shuffling = parts.get(2).map(|v| *v == "true").unwrap_or(false);
        let repeating = parts.get(3).map(|v| *v == "true").unwrap_or(false);
        let position_sec = parts
            .get(4)
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap_or(0.0);
        let progress_ms = (position_sec * 1000.0).round() as u64;

        let item = if state != "stopped" && parts.len() >= 10 {
            let duration_ms = parts.get(9).and_then(|v| v.parse::<u64>().ok());
            json!({
                "name": parts[5],
                "artists": [parts[6]],
                "album": parts[7],
                "uri": parts[8],
                "duration_ms": duration_ms,
            })
        } else {
            Value::Null
        };

        Ok(json!({
            "source": "local_app",
            "app_running": true,
            "is_playing": state == "playing",
            "player_state": state,
            "progress_ms": progress_ms,
            "shuffle_state": shuffling,
            "repeat_state": if repeating { "context" } else { "off" },
            "device": {
                "name": "This Mac (Spotify.app)",
                "type": "Computer",
                "is_active": true,
                "volume_percent": volume,
            },
            "item": item,
        }))
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err("Local Spotify desktop app fallback is only supported on macOS.".to_string())
    }
}

pub async fn play(uri: Option<&str>, context_uri: Option<&str>) -> Result<Value, String> {
    #[cfg(target_os = "macos")]
    {
        ensure_spotify_running().await?;
        let script = match (uri, context_uri) {
            (Some(track_uri), Some(ctx_uri)) => format!(
                r#"tell application "Spotify" to play track "{}" in context "{}""#,
                escape_applescript_string(track_uri),
                escape_applescript_string(ctx_uri)
            ),
            (Some(track_uri), None) => format!(
                r#"tell application "Spotify" to play track "{}""#,
                escape_applescript_string(track_uri)
            ),
            (None, Some(ctx_uri)) => format!(
                r#"tell application "Spotify" to play track "{}""#,
                escape_applescript_string(ctx_uri)
            ),
            (None, None) => r#"tell application "Spotify" to play"#.to_string(),
        };
        run_osascript(&script).await?;
        Ok(json!({
            "ok": true,
            "source": "local_app",
            "action": "play",
        }))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (uri, context_uri);
        Err("Local Spotify desktop app fallback is only supported on macOS.".to_string())
    }
}

pub async fn pause() -> Result<Value, String> {
    #[cfg(target_os = "macos")]
    {
        ensure_spotify_running().await?;
        run_osascript(r#"tell application "Spotify" to pause"#).await?;
        Ok(json!({ "ok": true, "source": "local_app", "action": "pause" }))
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err("Local Spotify desktop app fallback is only supported on macOS.".to_string())
    }
}

pub async fn next_track() -> Result<Value, String> {
    #[cfg(target_os = "macos")]
    {
        ensure_spotify_running().await?;
        run_osascript(r#"tell application "Spotify" to next track"#).await?;
        Ok(json!({ "ok": true, "source": "local_app", "action": "next" }))
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err("Local Spotify desktop app fallback is only supported on macOS.".to_string())
    }
}

pub async fn previous_track() -> Result<Value, String> {
    #[cfg(target_os = "macos")]
    {
        ensure_spotify_running().await?;
        run_osascript(r#"tell application "Spotify" to previous track"#).await?;
        Ok(json!({ "ok": true, "source": "local_app", "action": "previous" }))
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err("Local Spotify desktop app fallback is only supported on macOS.".to_string())
    }
}

pub async fn seek(position_ms: u64) -> Result<Value, String> {
    #[cfg(target_os = "macos")]
    {
        ensure_spotify_running().await?;
        let seconds = (position_ms as f64) / 1000.0;
        let script =
            format!(r#"tell application "Spotify" to set player position to {seconds:.3}"#);
        run_osascript(&script).await?;
        Ok(json!({
            "ok": true,
            "source": "local_app",
            "action": "seek",
            "position_ms": position_ms,
        }))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = position_ms;
        Err("Local Spotify desktop app fallback is only supported on macOS.".to_string())
    }
}

pub async fn set_volume(volume_percent: u8) -> Result<Value, String> {
    #[cfg(target_os = "macos")]
    {
        ensure_spotify_running().await?;
        let clamped = volume_percent.min(100);
        let script = format!(r#"tell application "Spotify" to set sound volume to {clamped}"#);
        run_osascript(&script).await?;
        Ok(json!({
            "ok": true,
            "source": "local_app",
            "action": "volume",
            "volume_percent": clamped,
        }))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = volume_percent;
        Err("Local Spotify desktop app fallback is only supported on macOS.".to_string())
    }
}

pub async fn set_shuffle(state: bool) -> Result<Value, String> {
    #[cfg(target_os = "macos")]
    {
        ensure_spotify_running().await?;
        let script = format!(r#"tell application "Spotify" to set shuffling to {state}"#);
        run_osascript(&script).await?;
        Ok(json!({
            "ok": true,
            "source": "local_app",
            "action": "shuffle",
            "state": state,
        }))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = state;
        Err("Local Spotify desktop app fallback is only supported on macOS.".to_string())
    }
}

pub async fn set_repeat(state: &str) -> Result<Value, String> {
    #[cfg(target_os = "macos")]
    {
        ensure_spotify_running().await?;
        let enabled = state != "off";
        let script = format!(r#"tell application "Spotify" to set repeating to {enabled}"#);
        run_osascript(&script).await?;
        Ok(json!({
            "ok": true,
            "source": "local_app",
            "action": "repeat",
            "state": if enabled { "context" } else { "off" },
            "note": "Local Spotify.app AppleScript supports boolean repeat (on/off); connect Spotify OAuth for track vs context repeat."
        }))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = state;
        Err("Local Spotify desktop app fallback is only supported on macOS.".to_string())
    }
}
