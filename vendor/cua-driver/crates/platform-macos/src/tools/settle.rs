//! `capture_after: bool` adaptive optical + AX UI-settle loop and inline 1x JPEG Q85 capture.
//!
//! When `capture_after == true` (and the action is not an intermediate `StepPacing::Batched`
//! step), waits a `60ms` floor, then polls `128x128` downsampled window luma + AX
//! focus/sheet count every `45ms` until frame-to-frame pixel delta `< 0.4%` for
//! 2 consecutive ticks or `650ms` cap, and appends a fresh `1x` JPEG Q85 screenshot
//! (`Content::image_jpeg`) + compact AX summary text directly onto `ToolResult.content`.

use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use core_foundation::base::{CFRelease, CFTypeRef};
use cua_driver_core::protocol::{Content, ToolResult};
use image::{ColorType, DynamicImage, ImageBuffer, ImageDecoder};
use serde_json::Value;

use crate::ax::bindings::{
    copy_children, copy_element_attr, copy_string_attr, copy_stringish_attr,
    AXUIElementCreateApplication, AXUIElementSetMessagingTimeout,
};

use super::ToolState;

const SETTLE_FLOOR_MS: u64 = 60;
const SETTLE_POLL_MS: u64 = 45;
const SETTLE_CAP_MS: u64 = 650;
const LUMA_GRID: u32 = 128;
const PIXEL_DELTA_THRESHOLD: f64 = 0.004;
const JPEG_QUALITY: u8 = 85;
const FAST_AX_TIMEOUT_SECS: f32 = 0.20;

#[derive(Clone, PartialEq, Eq)]
struct SettleProbe {
    luma: Vec<u8>,
    focused_sig: String,
    sheet_count: usize,
}

pub fn capture_after_schema() -> Value {
    serde_json::json!({
        "type": "boolean",
        "description": "When true, adaptively waits for optical + AX UI settle (60ms-650ms) and appends a fresh 1x JPEG Q85 screenshot + compact AX summary directly to this action's response."
    })
}

pub fn wants_capture_after(args: &Value) -> bool {
    args.get("capture_after").and_then(Value::as_bool) == Some(true)
        && cua_driver_core::step_pacing::current()
            != cua_driver_core::step_pacing::StepPacing::Batched
}

/// Compute fraction of pixels in `[0.0, 1.0]` whose luma changed by more than `6` levels.
pub fn frame_luma_delta_ratio(prev: &[u8], curr: &[u8]) -> f64 {
    if prev.is_empty() || prev.len() != curr.len() {
        return 1.0;
    }
    let changed = prev
        .iter()
        .zip(curr.iter())
        .filter(|(&a, &b)| a.abs_diff(b) > 6)
        .count();
    changed as f64 / prev.len() as f64
}

fn downsample_png_luma_128(png_bytes: &[u8]) -> Option<Vec<u8>> {
    let decoder = image::codecs::png::PngDecoder::new(std::io::Cursor::new(png_bytes)).ok()?;
    let (w, h) = decoder.dimensions();
    let color = decoder.color_type();
    let mut buf = vec![0u8; decoder.total_bytes() as usize];
    decoder.read_image(&mut buf).ok()?;
    let img = match color {
        ColorType::Rgba8 => DynamicImage::ImageRgba8(ImageBuffer::from_raw(w, h, buf)?),
        ColorType::Rgb8 => DynamicImage::ImageRgb8(ImageBuffer::from_raw(w, h, buf)?),
        _ => return None,
    };
    let small = img
        .resize_exact(LUMA_GRID, LUMA_GRID, image::imageops::FilterType::Triangle)
        .to_luma8();
    Some(small.into_raw())
}

/// Fast FNV-1a 64-bit hash of a 128x128 luma buffer (used by no-op guard for scroll optical delta).
pub fn sample_window_luma_hash(window_id: u32) -> Option<u64> {
    let raw = crate::capture::screenshot_window_bytes(window_id).ok()?;
    let luma = downsample_png_luma_128(&raw)?;
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in &luma {
        // Quantize minor compression/subpixel noise by >> 2
        hash ^= u64::from(b >> 2);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    Some(hash)
}

fn read_ax_focus_and_sheets(pid: i32) -> (String, usize, String) {
    unsafe {
        let app = AXUIElementCreateApplication(pid);
        if app.is_null() {
            return (String::new(), 0, "focus=none".to_owned());
        }
        let _ = AXUIElementSetMessagingTimeout(app, FAST_AX_TIMEOUT_SECS);

        let mut sheet_count = 0usize;
        for win in copy_children(app) {
            let _ = AXUIElementSetMessagingTimeout(win, FAST_AX_TIMEOUT_SECS);
            let role = copy_string_attr(win, "AXRole").unwrap_or_default();
            if matches!(role.as_str(), "AXSheet" | "AXMenu" | "AXPopover") {
                sheet_count += 1;
            } else if role == "AXWindow" {
                for sub in copy_children(win) {
                    let _ = AXUIElementSetMessagingTimeout(sub, FAST_AX_TIMEOUT_SECS);
                    if matches!(
                        copy_string_attr(sub, "AXRole").as_deref(),
                        Some("AXSheet" | "AXPopover" | "AXMenu")
                    ) {
                        sheet_count += 1;
                    }
                    CFRelease(sub as CFTypeRef);
                }
            }
            CFRelease(win as CFTypeRef);
        }

        let mut focus_sig = String::new();
        let mut focus_summary = "focus=none".to_owned();
        if let Some(el) = copy_element_attr(app, "AXFocusedUIElement") {
            let _ = AXUIElementSetMessagingTimeout(el, FAST_AX_TIMEOUT_SECS);
            let role = copy_string_attr(el, "AXRole").unwrap_or_else(|| "unknown".into());
            let label = copy_string_attr(el, "AXTitle")
                .filter(|s| !s.trim().is_empty())
                .or_else(|| copy_string_attr(el, "AXDescription").filter(|s| !s.trim().is_empty()))
                .unwrap_or_default();
            let subrole = copy_string_attr(el, "AXSubrole").unwrap_or_default();
            let val = if subrole == "AXSecureTextField" || role == "AXSecureTextField" {
                None
            } else {
                copy_stringish_attr(el, "AXValue")
                    .map(|v| v.state_value)
                    .filter(|s| !s.trim().is_empty())
            };
            focus_sig = format!("{role}|{label}|{}", val.as_deref().unwrap_or(""));
            let mut desc = role;
            if !label.is_empty() {
                let clipped: String = label.chars().take(40).collect();
                desc.push_str(&format!(" \"{clipped}\""));
            }
            if let Some(v) = val {
                let clipped: String = v.chars().take(32).collect();
                desc.push_str(&format!(" value=\"{clipped}\""));
            }
            focus_summary = format!("focus={desc}");
            CFRelease(el as CFTypeRef);
        }

        CFRelease(app as CFTypeRef);
        (focus_sig, sheet_count, focus_summary)
    }
}

fn probe_window_settle(pid: i32, window_id: u32) -> Option<SettleProbe> {
    let raw = crate::capture::screenshot_window_bytes(window_id).ok()?;
    let luma = downsample_png_luma_128(&raw)?;
    let (focused_sig, sheet_count, _) = read_ax_focus_and_sheets(pid);
    Some(SettleProbe {
        luma,
        focused_sig,
        sheet_count,
    })
}

fn resolve_capture_target(state: &ToolState, args: &Value) -> Option<(i32, u32)> {
    use cua_driver_core::tool_args::ArgsExt;
    if args.opt_str("scope").as_deref() == Some("desktop")
        && args.get("pid").is_none()
        && args.get("window_id").is_none()
    {
        return None;
    }
    let pid = crate::tools::target_pid(state, args).ok()?;
    let wid = args
        .opt_u64("window_id")
        .and_then(|w| u32::try_from(w).ok())
        .or_else(|| {
            state
                .snapshots
                .resolve(pid, args)
                .ok()
                .and_then(|r| match r {
                    cua_driver_core::element_token::ResolvedElement::Element {
                        window_id, ..
                    } => u32::try_from(window_id).ok(),
                    cua_driver_core::element_token::ResolvedElement::None => None,
                })
        })
        .or_else(|| super::target_helpers::resolve_single_window_for_pid(pid))?;
    Some((pid, wid))
}

/// Run the adaptive UI-settle loop and append `[Content::image_jpeg, Content::text]`
/// onto `result.content` when `result` is not an error and `capture_after == true`.
pub async fn maybe_append_capture_after(
    state: &ToolState,
    args: &Value,
    mut result: ToolResult,
) -> ToolResult {
    if result.is_error == Some(true) || !wants_capture_after(args) {
        return result;
    }

    let target = resolve_capture_target(state, args);
    let started = std::time::Instant::now();
    tokio::time::sleep(std::time::Duration::from_millis(SETTLE_FLOOR_MS)).await;

    if let Some((pid, wid)) = target {
        let mut prev = tokio::task::spawn_blocking(move || probe_window_settle(pid, wid))
            .await
            .ok()
            .flatten();
        let mut stable_ticks = 0usize;

        while started.elapsed() < std::time::Duration::from_millis(SETTLE_CAP_MS) {
            tokio::time::sleep(std::time::Duration::from_millis(SETTLE_POLL_MS)).await;
            let curr = tokio::task::spawn_blocking(move || probe_window_settle(pid, wid))
                .await
                .ok()
                .flatten();
            match (&prev, &curr) {
                (Some(p), Some(c)) => {
                    let delta = frame_luma_delta_ratio(&p.luma, &c.luma);
                    let ax_same = p.focused_sig == c.focused_sig && p.sheet_count == c.sheet_count;
                    if delta < PIXEL_DELTA_THRESHOLD && ax_same {
                        stable_ticks += 1;
                        if stable_ticks >= 2 {
                            break;
                        }
                    } else {
                        stable_ticks = 0;
                    }
                }
                _ => break,
            }
            prev = curr;
        }

        let settled_ms = started.elapsed().as_millis() as u64;
        let captured = tokio::task::spawn_blocking(move || -> anyhow::Result<(String, u32, u32, String)> {
            let bounds = crate::windows::window_bounds_by_id(wid)
                .filter(|b| b.width > 0.0 && b.height > 0.0)
                .ok_or_else(|| anyhow::anyhow!("window {wid} unavailable"))?;
            let raw = crate::capture::screenshot_window_bytes(wid)?;
            let (raw_w, _) = crate::capture::png_dimensions(&raw)?;
            let scale = f64::from(raw_w) / bounds.width;
            let composited =
                crate::tools::popup_composite::composite_owned_popups(pid, wid, &bounds, scale, raw);
            let lw = bounds.width.round().max(1.0) as u32;
            let lh = bounds.height.round().max(1.0) as u32;
            let one_x_png =
                cua_driver_core::image_utils::resize_png_to_dimensions(&composited, lw, lh)?;
            let jpeg = cua_driver_core::image_utils::png_bytes_to_jpeg(&one_x_png, JPEG_QUALITY)?;
            let (_, sheet_count, focus_summary) = read_ax_focus_and_sheets(pid);
            let title = crate::windows::all_windows()
                .into_iter()
                .find(|w| w.window_id == wid)
                .map(|w| w.title)
                .unwrap_or_default();
            let summary = format!(
                "[capture_after settled in {settled_ms}ms] window_id={wid} pid={pid} title=\"{title}\" size={lw}x{lh} {focus_summary} transient_surfaces={sheet_count}"
            );
            Ok((BASE64.encode(jpeg), lw, lh, summary))
        })
        .await;

        if let Ok(Ok((b64_jpeg, lw, lh, summary))) = captured {
            state
                .window_screenshot_dims
                .lock()
                .unwrap()
                .insert((pid, wid), (lw, lh));
            result.content.push(Content::image_jpeg(b64_jpeg));
            result.content.push(Content::text(summary));
        }
    } else if args.get("scope").and_then(Value::as_str) == Some("desktop") {
        let settled_ms = started.elapsed().as_millis() as u64;
        let captured =
            tokio::task::spawn_blocking(move || -> anyhow::Result<(String, u32, u32, String)> {
                let raw = crate::capture::screenshot_display_bytes()?;
                let (sw, sh) = crate::tools::get_screen_size::main_screen_size()
                    .map(|(w, h, _)| (w.max(1) as u32, h.max(1) as u32))
                    .unwrap_or((1440, 900));
                let one_x_png =
                    cua_driver_core::image_utils::resize_png_to_dimensions(&raw, sw, sh)?;
                let jpeg =
                    cua_driver_core::image_utils::png_bytes_to_jpeg(&one_x_png, JPEG_QUALITY)?;
                let summary = format!(
                    "[capture_after settled in {settled_ms}ms] scope=desktop size={sw}x{sh}"
                );
                Ok((BASE64.encode(jpeg), sw, sh, summary))
            })
            .await;
        if let Ok(Ok((b64_jpeg, sw, sh, summary))) = captured {
            *state.desktop_screenshot_dims.lock().unwrap() = Some((sw, sh));
            result.content.push(Content::image_jpeg(b64_jpeg));
            result.content.push(Content::text(summary));
        }
    }

    result
}
