use async_trait::async_trait;
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use cua_driver_core::{
    protocol::{Content, ToolResult},
    tool::{Tool, ToolDef},
};
use serde_json::Value;
use std::sync::Arc;

use super::{ToolState, ZoomContext};

pub struct ZoomTool {
    pub state: Arc<ToolState>,
}

static DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

fn def() -> &'static ToolDef {
    DEF.get_or_init(|| ToolDef {
        name: "zoom".into(),
        description: "Capture a cropped lossless PNG of a window region (x1,y1)-(x2,y2) in screenshot \
            pixel coordinates, with 20% padding added on each side. The output image is at most \
            500 px wide. Corners, not a size: x1,y1 is the top-left and x2,y2 the bottom-right (x,y,width,height is also accepted and converted).\n\n\
            After a zoom, pass `from_zoom=true` to click/type_text to auto-translate coordinates \
            back to full-window space. Coordinate actions return `screenshot_context_missing` \
            when no current snapshot contains a screenshot owned by this session. \
            `from_zoom` actions return `zoom_context_missing` when the zoom was never created or \
            was replaced; call `get_window_state`, then `zoom`, again on the same connection.".into(),
        input_schema: serde_json::json!({
            "type": "object",
            "required": ["window_id", "x1", "y1", "x2", "y2"],
            "properties": {
                "window_id": { "type": "integer", "description": "CGWindowID from list_windows." },
                "pid":       { "type": "integer", "description": "Optional target pid. When omitted, the driver resolves the unique current snapshot for this session and window." },
                "x1": { "type": "number", "description": "Left edge of region in screenshot pixels." },
                "y1": { "type": "number", "description": "Top edge of region in screenshot pixels." },
                "x2": { "type": "number", "description": "Right edge of region in screenshot pixels." },
                "y2": { "type": "number", "description": "Bottom edge of region in screenshot pixels." }
            },
            "additionalProperties": false
        }),
        read_only: true,
        destructive: false,
        idempotent: true,
        open_world: false,
    })
}

#[async_trait]
impl Tool for ZoomTool {
    fn def(&self) -> &ToolDef {
        def()
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        use cua_driver_core::tool_args::ArgsExt;
        let mut args = args;
        super::default_window_for_pid(&mut args);
        if ["x1", "y1", "x2", "y2"]
            .iter()
            .all(|key| args.get(*key).is_none())
        {
            return ToolResult::error(
                "zoom needs a region of the window's screenshot: x1,y1 (top-left) and x2,y2 \
                 (bottom-right) in screenshot pixels, or x,y,width,height. To see the whole \
                 window, call get_window_state (it returns the screenshot).",
            );
        }
        let window_id = match args.require_u32("window_id") {
            Ok(v) => v,
            Err(e) => return e,
        };
        let requested_pid = match args.get("pid") {
            None => None,
            Some(value) => match value.as_i64().and_then(|pid| i32::try_from(pid).ok()) {
                Some(pid) => Some(pid),
                None => return ToolResult::error("pid must be a 32-bit integer"),
            },
        };
        let session_id = args.opt_str("_session_id");
        let (pid, screenshot) = match self.state.snapshots.screenshot_context_for_zoom(
            requested_pid,
            u64::from(window_id),
            session_id.as_deref(),
        ) {
            Ok(context) => context,
            Err(refusal) => return refusal,
        };
        let x1 = match args.require_f64("x1") {
            Ok(v) => v,
            Err(e) => return e,
        };
        let y1 = match args.require_f64("y1") {
            Ok(v) => v,
            Err(e) => return e,
        };
        let x2 = match args.require_f64("x2") {
            Ok(v) => v,
            Err(e) => return e,
        };
        let y2 = match args.require_f64("y2") {
            Ok(v) => v,
            Err(e) => return e,
        };

        if x2 <= x1 || y2 <= y1 {
            return ToolResult::error("x2 must be > x1 and y2 must be > y1");
        }

        let (x1, y1, x2, y2) = (
            x1 * screenshot.scale,
            y1 * screenshot.scale,
            x2 * screenshot.scale,
            y2 * screenshot.scale,
        );
        let state = self.state.clone();
        let result = tokio::task::spawn_blocking(
            move || -> anyhow::Result<(Vec<u8>, u32, u32, f64, f64, f64)> {
                use cua_driver_core::image_utils::{
                    decode_png_rgba8, encode_rgba_single_pass, resize_rgba_single_pass,
                    ScreenshotEncodeFormat,
                };

                let png_bytes = crate::capture::screenshot_window_bytes(window_id)?;
                let mut img = decode_png_rgba8(&png_bytes)?;
                if let Some(bounds) = crate::windows::window_bounds_by_id(window_id)
                    .filter(|b| b.width > 0.0 && b.height > 0.0)
                {
                    let scale = f64::from(img.width()) / bounds.width;
                    img = super::popup_composite::composite_owned_popups_rgba(
                        pid, window_id, &bounds, scale, img,
                    );
                }
                let (img_w, img_h) = img.dimensions();
                if img_w == 0 || img_h == 0 {
                    anyhow::bail!("captured window image has zero dimensions");
                }
                let rw = (x2 - x1).max(1.0);
                let rh = (y2 - y1).max(1.0);
                let pad_x = rw * 0.20;
                let pad_y = rh * 0.20;

                let cx1 = ((x1 - pad_x).max(0.0) as u32).min(img_w.saturating_sub(1));
                let cy1 = ((y1 - pad_y).max(0.0) as u32).min(img_h.saturating_sub(1));
                let cx2 = ((x2 + pad_x).min(img_w as f64) as u32).min(img_w);
                let cy2 = ((y2 + pad_y).min(img_h as f64) as u32).min(img_h);

                let cw = cx2.saturating_sub(cx1).max(1).min(img_w - cx1);
                let ch = cy2.saturating_sub(cy1).max(1).min(img_h - cy1);

                let cropped = image::imageops::crop_imm(&img, cx1, cy1, cw, ch).to_image();
                let out = if cw > 500 {
                    let scale = 500.0 / f64::from(cw);
                    let new_h = (f64::from(ch) * scale).round().max(1.0) as u32;
                    resize_rgba_single_pass(cropped, 500, new_h)?
                } else {
                    cropped
                };
                let (out_w, out_h) = out.dimensions();
                let scale_inv = f64::from(cw) / f64::from(out_w);
                let png_crop = encode_rgba_single_pass(out, ScreenshotEncodeFormat::Png)?;
                Ok((
                    png_crop,
                    out_w,
                    out_h,
                    f64::from(cx1),
                    f64::from(cy1),
                    scale_inv,
                ))
            },
        )
        .await;

        match result {
            Ok(Ok((png_bytes, w, h, origin_x, origin_y, scale_inv))) => {
                // Store zoom context so from_zoom clicks can translate back.
                if let Err(refusal) = state.snapshots.set_zoom(
                    pid,
                    session_id.as_deref(),
                    ZoomContext {
                        screenshot,
                        origin_x,
                        origin_y,
                        scale_inv,
                    },
                ) {
                    return refusal;
                }
                let b64 = BASE64.encode(&png_bytes);
                ToolResult {
                    content: vec![
                        Content::image_png(b64),
                        Content::text(format!(
                            "Zoom region ({x1:.0},{y1:.0})-({x2:.0},{y2:.0}) -> {w}x{h} px PNG."
                        )),
                    ],
                    is_error: None,
                    structured_content: Some(serde_json::json!({
                        "width": w, "height": h, "format": "png",
                        "mime_type": "image/png"
                    })),
                    action_record: None,
                }
            }
            Ok(Err(e)) => ToolResult::error(format!("Zoom failed: {e}")),
            Err(e) => ToolResult::error(format!("Task error: {e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::def;

    #[test]
    fn schema_keeps_pid_optional_for_window_owned_zoom_lookup() {
        let required = def().input_schema["required"].as_array().unwrap();
        assert!(!required.iter().any(|field| field == "pid"));
        assert!(def().input_schema["properties"].get("pid").is_some());
    }
}
