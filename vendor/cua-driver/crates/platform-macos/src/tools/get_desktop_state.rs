//! `get_desktop_state` - full-display vision screenshot (macOS).
//!
//! Vision-only desktop capture: grabs the ENTIRE main display at native
//! pixel size (no downscale) so screen-absolute pixel picks land exactly,
//! then reports the true screen size + backing scale. No AX walk, no
//! pid/window_id. This is the capture surface for actions with a primary-display
//! desktop target and screen-absolute coordinates.
//!
//! Mirrors `get_window_state.rs`'s vision ToolResult shape: an `image_png`
//! content part (or a written-out file path), a text summary line, and a
//! `structuredContent` object.

use async_trait::async_trait;
use cua_driver_contract::GetDesktopStateInput;
use cua_driver_core::{
    protocol::{Content, ToolResult},
    tool::{Tool, ToolDef},
    tool_args::parse_typed_input,
};
use serde_json::Value;
use std::sync::Arc;

use super::{get_screen_size::main_screen_size, ToolState};

pub struct GetDesktopStateTool {
    state: Arc<ToolState>,
}

impl GetDesktopStateTool {
    pub fn new(state: Arc<ToolState>) -> Self {
        Self { state }
    }
}

static DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

fn def() -> &'static ToolDef {
    DEF.get_or_init(|| ToolDef {
        name: "get_desktop_state".into(),
        description: "Capture the full display. The long edge is capped at \
            `max_image_dimension` (the configured default unless given); pixels of the \
            returned image map back to the screen through its capture. Use its PNG as the coordinate source for actions \
            whose target is {kind:\"desktop\",display_id:\"primary\"}. Returns the true \
            screen size and backing scale factor. Vision-only: no AX tree walk."
            .into(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "session": { "type": "string", "description": "For multi-call work, prefer a short public session label and repeat it on every call that accepts it. Omit it to use the authenticated transport's implicit lifecycle session." },
                "screenshot_out_file": { "type": "string", "description": "Write PNG here instead of base64." },
                "max_image_dimension": cua_driver_core::tool_schema::desktop_max_image_dimension_schema(),
                "native_resolution": {
                    "type": "boolean",
                    "description": "Default false (downscales screenshot to 1x logical screen points so screenshot pixels map 1:1 to screen points). Set true for raw native Retina pixels."
                },
                "format": {
                    "type": "string",
                    "enum": ["jpeg", "png"],
                    "description": "Screenshot encoding format. Default \"jpeg\" (Q85). Pass \"png\" for lossless PNG."
                }
            },
            "additionalProperties": false
        }),
        read_only: true,
        destructive: false,
        idempotent: false,
        open_world: false,
    })
}

#[async_trait]
impl Tool for GetDesktopStateTool {
    fn def(&self) -> &ToolDef {
        def()
    }

    async fn invoke(&self, mut args: Value) -> ToolResult {
        use cua_driver_core::image_utils::{
            cap_dimensions_to_long_edge, decode_png_rgba8, encode_rgba_single_pass,
            resize_rgba_single_pass, ScreenshotEncodeFormat, DEFAULT_SCREENSHOT_MAX_DIMENSION,
        };
        use cua_driver_core::tool_args::ArgsExt;

        let raw_format = match args.as_object_mut().and_then(|obj| obj.remove("format")) {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s),
            Some(_) => {
                return ToolResult::error("get_desktop_state: format must be \"jpeg\" or \"png\".")
                    .with_structured(serde_json::json!({ "code": "invalid_arguments" }));
            }
        };
        let encode_format = match ScreenshotEncodeFormat::parse_opt(raw_format.as_deref()) {
            Ok(fmt) => fmt,
            Err(err) => {
                return ToolResult::error(format!("get_desktop_state: {err}"))
                    .with_structured(serde_json::json!({ "code": "invalid_arguments" }));
            }
        };

        let capture_args = args.clone();
        let session_id = capture_args.opt_str("_session_id");
        let input = match parse_typed_input::<GetDesktopStateInput>("get_desktop_state", args) {
            Ok(input) => input,
            Err(result) => return result,
        };
        let native_resolution =
            input.native_resolution.unwrap_or(false) || input.max_image_dimension == Some(0);
        // Call arg > session override > explicit global config > 1568 default (when !native_resolution).
        let explicit_max_dim = input.max_image_dimension.or_else(|| {
            let cfg = self.state.config.read().unwrap();
            self.state
                .session_config
                .explicit_max_image_dimension(session_id.as_deref(), &cfg)
        });
        let max_image_dimension = if native_resolution {
            input.max_image_dimension.filter(|cap| *cap > 0)
        } else {
            match explicit_max_dim {
                Some(cap) => (cap > 0).then_some(cap),
                None => Some(DEFAULT_SCREENSHOT_MAX_DIMENSION),
            }
        };
        let screenshot_out_file = input.screenshot_out_file.map(|s| {
            // Expand ~ prefix (mirrors get_window_state).
            if let Some(relative) = s.strip_prefix("~/") {
                let home = std::env::var("HOME").unwrap_or_default();
                format!("{home}/{relative}")
            } else {
                s
            }
        });

        // True screen geometry (points + backing scale). Safe off the main thread.
        let (screen_width, screen_height, scale_factor) = match main_screen_size() {
            Some(t) => t,
            None => return ToolResult::error("No main display detected."),
        };
        let native_width = match u32::try_from(screen_width) {
            Ok(width) => width,
            Err(_) => return ToolResult::error("Desktop screen width is out of range."),
        };
        let native_height = match u32::try_from(screen_height) {
            Ok(height) => height,
            Err(_) => return ToolResult::error("Desktop screen height is out of range."),
        };

        // Capture the display off the async runtime in a single decode -> resize -> encode pass.
        let out_file = screenshot_out_file.clone();
        let res = tokio::task::spawn_blocking(
            move || -> anyhow::Result<(
                Vec<u8>,
                Option<String>,
                u32,
                u32,
                (u32, u32),
                cursor_overlay::capture_exclusion::AgentOverlayCapture,
            )> {
                // The agent reads this image, so the Driver's own cursor and
                // session pill must not sit over the controls it is reading.
                let (png, overlay_capture) =
                    crate::capture::screenshot_display_bytes_excluding_overlay()?;
                let raw_rgba = decode_png_rgba8(&png)?;
                let full = raw_rgba.dimensions();
                let base_dims = if native_resolution {
                    full
                } else {
                    (native_width, native_height)
                };
                let (w, h) = cap_dimensions_to_long_edge(
                    base_dims.0,
                    base_dims.1,
                    max_image_dimension.unwrap_or(0),
                );
                let resized = resize_rgba_single_pass(raw_rgba, w, h)?;
                let encoded = encode_rgba_single_pass(resized, encode_format)?;
                if let Some(ref path) = out_file {
                    std::fs::write(path, &encoded)?;
                    Ok((encoded, Some(path.clone()), w, h, base_dims, overlay_capture))
                } else {
                    Ok((encoded, None, w, h, base_dims, overlay_capture))
                }
            },
        )
        .await;

        let (
            encoded_bytes,
            file_path,
            screenshot_width,
            screenshot_height,
            base_dims,
            overlay_capture,
        ) = match res {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => return ToolResult::error(format!("Desktop screenshot failed: {e}")),
            Err(e) => return ToolResult::error(format!("Desktop screenshot task error: {e}")),
        };

        // Store the base_dims -> 1x logical point ratio (1.0 when !native_resolution,
        // backing scale when native_resolution: true). Any max_image_dimension downscale
        // from base_dims -> (screenshot_width, screenshot_height) is handled once by
        // desktop_capture_scale (via screenshot_original_width/height), preventing
        // 2x-4x double-scaling.
        if native_width > 0 {
            let base_scale = f64::from(base_dims.0) / f64::from(native_width);
            super::set_desktop_screenshot_scale(base_scale);
            self.state
                .capture_bindings
                .set_desktop_screenshot_scale(session_id.as_deref(), base_scale);
        }
        *self.state.desktop_screenshot_dims.lock().unwrap() =
            Some((screenshot_width, screenshot_height));
        self.state.capture_bindings.set_desktop_screenshot_dims(
            session_id.as_deref(),
            (screenshot_width, screenshot_height),
        );
        let capture_id = match self.state.capture_bindings.publish_desktop(
            &capture_args,
            encoded_bytes.clone(),
            (screenshot_width, screenshot_height),
            (native_width, native_height),
        ) {
            Ok(capture_id) => capture_id,
            Err(error) => return error,
        };

        let mut content: Vec<Content> = Vec::new();
        if file_path.is_none() {
            use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
            let b64 = BASE64.encode(&encoded_bytes);
            content.push(match encode_format {
                ScreenshotEncodeFormat::Jpeg { .. } => Content::image_jpeg(b64),
                ScreenshotEncodeFormat::Png => Content::image_png(b64),
            });
        }
        let mut summary = format!(
            "desktop screenshot {screenshot_width}x{screenshot_height} px \
             (screen {screen_width}x{screen_height} pts @ {scale_factor}x)"
        );
        cursor_overlay::capture_exclusion::append_summary_note(&mut summary, &overlay_capture);
        content.push(Content::text(summary));

        let mut structured = serde_json::json!({
            "platform": "macos",
            "display": "primary",
            "screenshot_width": screenshot_width,
            "screenshot_height": screenshot_height,
            "screen_width": screen_width,
            "screen_height": screen_height,
            "scale_factor": scale_factor,
            "screenshot_mime_type": encode_format.mime_type(),
            "capture_id": capture_id,
            "agent_overlay_capture": overlay_capture,
        });
        if base_dims != (screenshot_width, screenshot_height) {
            structured["screenshot_original_width"] = serde_json::json!(base_dims.0);
            structured["screenshot_original_height"] = serde_json::json!(base_dims.1);
        }
        if let Some(ref fp) = file_path {
            structured["screenshot_file_path"] = serde_json::json!(fp);
        }
        cua_driver_core::desktop_capture_scale::record_desktop_state(
            &capture_args,
            Some(&structured),
        );

        ToolResult {
            content,
            is_error: None,
            structured_content: Some(structured),
            action_record: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_has_no_pid_or_window_id_and_is_read_only() {
        let d = def();
        assert!(d.read_only, "get_desktop_state must be read_only");
        assert!(!d.destructive);
        assert!(!d.idempotent);
        assert!(!d.open_world);

        let props = d.input_schema["properties"].as_object().unwrap();
        assert!(!props.contains_key("pid"), "must not accept pid");
        assert!(
            !props.contains_key("window_id"),
            "must not accept window_id"
        );
        assert!(
            !props.contains_key("capture_mode"),
            "must not accept capture_mode"
        );
        assert!(props.contains_key("session"));
        assert!(props.contains_key("screenshot_out_file"));
        assert_eq!(
            d.input_schema["additionalProperties"],
            serde_json::json!(false)
        );
    }

    #[test]
    fn description_mentions_full_and_screen_or_display() {
        let desc = def().description.to_lowercase();
        assert!(desc.contains("full"), "description must mention 'full'");
        assert!(
            desc.contains("screen") || desc.contains("display"),
            "description must mention 'screen' or 'display'"
        );
    }
}
