//! Alpha-composite transient child windows (owned popup menus, popovers, and
//! sheets) onto a base window screenshot so vision captures see open dropdowns.
//!
//! ScreenCaptureKit's `SCScreenshotManager::capture_image` with a single-window
//! filter captures ONLY that `CGWindowID`, omitting AppKit `NSPopUpMenu` /
//! `AXMenu` / `AXPopover` surfaces that WindowServer hosts in separate
//! higher-layer `CGWindow`s owned by the same `pid`.

use crate::windows::{WindowBounds, WindowInfo};
use image::{ColorType, DynamicImage, ImageBuffer, ImageDecoder, ImageFormat, Rgba};

/// Maximum edge-to-edge gap (in logical points) within which a higher-layer
/// window owned by the same `pid` is considered an owned popup/dropdown of the
/// base window.
pub const POPUP_PROXIMITY_PT: f64 = 96.0;

/// Smallest edge (in points) for a transient popup window to be composited.
const MIN_POPUP_EDGE_PT: f64 = 4.0;

/// Minimum edge distance between two `WindowBounds` in points (`0.0` when
/// overlapping or touching).
pub fn bounds_edge_distance_pt(a: &WindowBounds, b: &WindowBounds) -> f64 {
    let dx = if a.x + a.width < b.x {
        b.x - (a.x + a.width)
    } else if b.x + b.width < a.x {
        a.x - (b.x + b.width)
    } else {
        0.0
    };
    let dy = if a.y + a.height < b.y {
        b.y - (a.y + a.height)
    } else if b.y + b.height < a.y {
        a.y - (b.y + b.height)
    } else {
        0.0
    };
    dx.hypot(dy)
}

/// Filter and back-to-front sort transient on-screen windows owned by `pid`
/// that sit above `base_layer` and overlap or lie within `POPUP_PROXIMITY_PT`
/// of `base_bounds`.
pub fn select_transient_child_windows(
    candidates: impl IntoIterator<Item = WindowInfo>,
    pid: i32,
    base_window_id: u32,
    base_layer: i32,
    base_bounds: &WindowBounds,
) -> Vec<WindowInfo> {
    let mut selected: Vec<WindowInfo> = candidates
        .into_iter()
        .filter(|w| {
            w.pid == pid
                && w.window_id != base_window_id
                && w.is_on_screen
                && w.layer > base_layer
                && w.bounds.width >= MIN_POPUP_EDGE_PT
                && w.bounds.height >= MIN_POPUP_EDGE_PT
                && bounds_edge_distance_pt(base_bounds, &w.bounds) <= POPUP_PROXIMITY_PT
        })
        .collect();
    // Paint lower layers first; within the same layer paint back-to-front
    // (`z_index` increases from back to front).
    selected.sort_by(|a, b| {
        a.layer
            .cmp(&b.layer)
            .then_with(|| a.z_index.cmp(&b.z_index))
    });
    selected
}

/// Source-over alpha composite `src` onto `dst` at signed pixel offset
/// `(offset_x, offset_y)`, clipping cleanly to `dst`'s bounds.
pub fn alpha_composite_rgba(
    dst: &mut ImageBuffer<Rgba<u8>, Vec<u8>>,
    src: &ImageBuffer<Rgba<u8>, Vec<u8>>,
    offset_x: i64,
    offset_y: i64,
) {
    let dst_w = i64::from(dst.width());
    let dst_h = i64::from(dst.height());
    let src_w = i64::from(src.width());
    let src_h = i64::from(src.height());

    let start_x = 0_i64.max(-offset_x);
    let start_y = 0_i64.max(-offset_y);
    let end_x = src_w.min(dst_w - offset_x);
    let end_y = src_h.min(dst_h - offset_y);
    if start_x >= end_x || start_y >= end_y {
        return;
    }

    for sy in start_y..end_y {
        let dy = (sy + offset_y) as u32;
        for sx in start_x..end_x {
            let dx = (sx + offset_x) as u32;
            let sp = src.get_pixel(sx as u32, sy as u32).0;
            let sa = u32::from(sp[3]);
            if sa == 0 {
                continue;
            }
            if sa == 255 {
                dst.put_pixel(dx, dy, Rgba(sp));
                continue;
            }
            let dp = dst.get_pixel(dx, dy).0;
            let da = u32::from(dp[3]);
            let inv_sa = 255 - sa;
            let out_a = sa + (da * inv_sa + 127) / 255;
            if out_a == 0 {
                dst.put_pixel(dx, dy, Rgba([0, 0, 0, 0]));
                continue;
            }
            let blend = |sc: u8, dc: u8| -> u8 {
                let num = u32::from(sc) * sa * 255 + u32::from(dc) * da * inv_sa;
                let den = out_a * 255;
                ((num + den / 2) / den).min(255) as u8
            };
            dst.put_pixel(
                dx,
                dy,
                Rgba([
                    blend(sp[0], dp[0]),
                    blend(sp[1], dp[1]),
                    blend(sp[2], dp[2]),
                    out_a.min(255) as u8,
                ]),
            );
        }
    }
}

fn decode_png_rgba(png_bytes: &[u8]) -> anyhow::Result<ImageBuffer<Rgba<u8>, Vec<u8>>> {
    let decoder = image::codecs::png::PngDecoder::new(std::io::Cursor::new(png_bytes))?;
    let (w, h) = decoder.dimensions();
    let color = decoder.color_type();
    let mut buf = vec![0u8; decoder.total_bytes() as usize];
    decoder.read_image(&mut buf)?;
    let img = match color {
        ColorType::Rgba8 => DynamicImage::ImageRgba8(
            ImageBuffer::from_raw(w, h, buf)
                .ok_or_else(|| anyhow::anyhow!("invalid RGBA buffer"))?,
        ),
        ColorType::Rgb8 => DynamicImage::ImageRgb8(
            ImageBuffer::from_raw(w, h, buf)
                .ok_or_else(|| anyhow::anyhow!("invalid RGB buffer"))?,
        ),
        other => anyhow::bail!("unsupported PNG color type: {other:?}"),
    };
    Ok(img.to_rgba8())
}

fn encode_png_rgba(img: ImageBuffer<Rgba<u8>, Vec<u8>>) -> anyhow::Result<Vec<u8>> {
    let mut out = Vec::new();
    DynamicImage::ImageRgba8(img)
        .write_to(&mut std::io::Cursor::new(&mut out), ImageFormat::Png)?;
    Ok(out)
}

const MAX_COMPOSITE_CANVAS_EDGE_PX: u32 = 16_384;

fn popup_rectangle(base: &WindowBounds, scale: f64, child: &WindowBounds) -> ([i64; 2], [u32; 2]) {
    (
        [
            ((child.x - base.x) * scale).round() as i64,
            ((child.y - base.y) * scale).round() as i64,
        ],
        [
            (child.width * scale).round().max(1.0) as u32,
            (child.height * scale).round().max(1.0) as u32,
        ],
    )
}

fn extend_canvas(canvas: &mut [u32; 2], offset: [i64; 2], size: [u32; 2]) -> bool {
    let end = [
        offset[0] + i64::from(size[0]),
        offset[1] + i64::from(size[1]),
    ];
    if end.iter().any(|edge| *edge <= 0) {
        return false;
    }
    for (extent, edge) in canvas.iter_mut().zip(end) {
        if let Ok(edge) = u32::try_from(edge) {
            *extent = (*extent).max(edge.min(MAX_COMPOSITE_CANVAS_EDGE_PX));
        }
    }
    true
}

pub(super) fn canvas_for_windows(
    mut native: [u32; 2],
    base: &WindowBounds,
    scale: f64,
    children: &[WindowInfo],
) -> [u32; 2] {
    for child in children {
        let (offset, size) = popup_rectangle(base, scale, &child.bounds);
        extend_canvas(&mut native, offset, size);
    }
    native
}

pub(super) fn owned_popups_in(
    windows: Vec<WindowInfo>,
    pid: i32,
    window_id: u32,
    bounds: &WindowBounds,
) -> Vec<WindowInfo> {
    let layer = windows
        .iter()
        .find(|window| window.pid == pid && window.window_id == window_id && window.is_on_screen)
        .map_or(0, |window| window.layer);
    select_transient_child_windows(windows, pid, window_id, layer, bounds)
}

pub(super) fn canvas_from_window_list(
    pid: i32,
    window_id: u32,
    bounds: &WindowBounds,
    scale: f64,
    native: [u32; 2],
    windows: Vec<WindowInfo>,
) -> [u32; 2] {
    canvas_for_windows(
        native,
        bounds,
        scale,
        &owned_popups_in(windows, pid, window_id, bounds),
    )
}

/// In-memory single-pass variant of [`composite_owned_popups`] operating
/// directly on a decoded `RgbaImage` without intermediate PNG re-encoding.
/// Expands the right/bottom canvas extent when an owned popup overhangs
/// `base_bounds`, keeping `(0, 0)` anchored at `base_bounds`'s top-left so
/// window-local coordinates remain 1:1 exact.
pub fn composite_owned_popups_rgba(
    pid: i32,
    base_window_id: u32,
    base_bounds: &WindowBounds,
    scale: f64,
    base_img: ImageBuffer<Rgba<u8>, Vec<u8>>,
) -> ImageBuffer<Rgba<u8>, Vec<u8>> {
    if !scale.is_finite() || scale <= 0.0 {
        return base_img;
    }
    let all_pid_windows = crate::windows::pid_on_screen_windows_any_layer(pid);
    let children = owned_popups_in(all_pid_windows, pid, base_window_id, base_bounds);
    if children.is_empty() {
        return base_img;
    }

    composite_owned_popups_rgba_with(
        base_bounds,
        scale,
        base_img,
        &children,
        crate::capture::screenshot_window_bytes,
    )
    .0
}

/// Composite any live transient popup/sheet windows owned by `pid` onto
/// `base_png_bytes`. Best-effort: if no transient windows match or decoding
/// fails, `base_png_bytes` is returned unchanged so window capture never
/// regresses.
pub fn composite_owned_popups(
    pid: i32,
    base_window_id: u32,
    base_bounds: &WindowBounds,
    scale: f64,
    base_png_bytes: Vec<u8>,
) -> Vec<u8> {
    if !scale.is_finite() || scale <= 0.0 {
        return base_png_bytes;
    }
    let all_pid_windows = crate::windows::pid_on_screen_windows_any_layer(pid);
    let children = owned_popups_in(all_pid_windows, pid, base_window_id, base_bounds);
    if children.is_empty() {
        return base_png_bytes;
    }

    composite_owned_popups_with(
        base_bounds,
        scale,
        base_png_bytes,
        &children,
        crate::capture::screenshot_window_bytes,
    )
}

pub(crate) fn composite_owned_popups_rgba_with<F>(
    base_bounds: &WindowBounds,
    scale: f64,
    base_img: ImageBuffer<Rgba<u8>, Vec<u8>>,
    children: &[WindowInfo],
    mut capture_child: F,
) -> (ImageBuffer<Rgba<u8>, Vec<u8>>, bool)
where
    F: FnMut(u32) -> anyhow::Result<Vec<u8>>,
{
    if children.is_empty() {
        return (base_img, false);
    }
    let mut canvas_size = [base_img.width(), base_img.height()];
    let mut prepared: Vec<(ImageBuffer<Rgba<u8>, Vec<u8>>, i64, i64)> =
        Vec::with_capacity(children.len());

    for child in children {
        let Ok(child_png) = capture_child(child.window_id) else {
            continue;
        };
        let Ok(mut child_img) = decode_png_rgba(&child_png) else {
            continue;
        };
        let (offset, [expected_w, expected_h]) = popup_rectangle(base_bounds, scale, &child.bounds);
        if child_img.dimensions() != (expected_w, expected_h) {
            child_img = DynamicImage::ImageRgba8(child_img)
                .resize_exact(
                    expected_w,
                    expected_h,
                    image::imageops::FilterType::Triangle,
                )
                .to_rgba8();
        }
        if extend_canvas(&mut canvas_size, offset, child_img.dimensions().into()) {
            prepared.push((child_img, offset[0], offset[1]));
        }
    }

    if prepared.is_empty() {
        return (base_img, false);
    }

    let [max_w, max_h] = canvas_size;
    let mut canvas = if max_w > base_img.width() || max_h > base_img.height() {
        let mut expanded = ImageBuffer::from_pixel(max_w, max_h, Rgba([0, 0, 0, 0]));
        alpha_composite_rgba(&mut expanded, &base_img, 0, 0);
        expanded
    } else {
        base_img
    };

    for (child_img, offset_x, offset_y) in &prepared {
        alpha_composite_rgba(&mut canvas, child_img, *offset_x, *offset_y);
    }
    (canvas, true)
}

pub(crate) fn composite_owned_popups_with<F>(
    base_bounds: &WindowBounds,
    scale: f64,
    base_png_bytes: Vec<u8>,
    children: &[WindowInfo],
    capture_child: F,
) -> Vec<u8>
where
    F: FnMut(u32) -> anyhow::Result<Vec<u8>>,
{
    if children.is_empty() {
        return base_png_bytes;
    }
    let Ok(base_img) = decode_png_rgba(&base_png_bytes) else {
        return base_png_bytes;
    };
    let (canvas, composited_any) =
        composite_owned_popups_rgba_with(base_bounds, scale, base_img, children, capture_child);
    if !composited_any {
        return base_png_bytes;
    }
    encode_png_rgba(canvas).unwrap_or(base_png_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn win(
        window_id: u32,
        pid: i32,
        layer: i32,
        z_index: usize,
        bounds: (f64, f64, f64, f64),
        is_on_screen: bool,
    ) -> WindowInfo {
        WindowInfo {
            window_id,
            pid,
            app_name: "Demo".into(),
            title: String::new(),
            bounds: WindowBounds {
                x: bounds.0,
                y: bounds.1,
                width: bounds.2,
                height: bounds.3,
            },
            layer,
            z_index,
            is_on_screen,
            current_space_id: None,
            on_current_space: None,
            space_ids: None,
        }
    }

    #[test]
    fn selects_only_nearby_higher_layer_on_screen_windows_sorted_back_to_front() {
        let base_bounds = WindowBounds {
            x: 100.0,
            y: 100.0,
            width: 400.0,
            height: 300.0,
        };
        let candidates = vec![
            win(10, 42, 0, 1, (100.0, 100.0, 400.0, 300.0), true), // base itself
            win(11, 42, 0, 2, (120.0, 120.0, 300.0, 200.0), true), // sibling layer 0
            win(12, 42, 101, 5, (200.0, 250.0, 180.0, 220.0), true), // NSPopUpMenu layer 101
            win(13, 42, 3, 4, (450.0, 150.0, 160.0, 120.0), true), // floating popover layer 3
            win(14, 42, 101, 6, (900.0, 900.0, 180.0, 120.0), true), // far away (> 96pt)
            win(15, 42, 101, 7, (200.0, 200.0, 180.0, 120.0), false), // off-screen
            win(16, 99, 101, 8, (200.0, 200.0, 180.0, 120.0), true), // foreign pid
        ];
        let picked = select_transient_child_windows(candidates, 42, 10, 0, &base_bounds);
        let ids: Vec<u32> = picked.iter().map(|w| w.window_id).collect();
        assert_eq!(ids, vec![13, 12]);
    }

    #[test]
    fn composites_popup_at_scaled_offset_and_clips_overflow() {
        let base_bounds = WindowBounds {
            x: 100.0,
            y: 100.0,
            width: 10.0,
            height: 10.0,
        };
        let base_img = ImageBuffer::from_pixel(20, 20, Rgba([20, 40, 60, 255]));
        let base_png = encode_png_rgba(base_img).unwrap();

        // Popup starts at (105, 106) pt with size 8x8 pt -> at 2x scale offset (10, 12) px, size 16x16 px (partially overflows 20x20 base).
        let child = win(99, 42, 101, 2, (105.0, 106.0, 8.0, 8.0), true);
        let popup_img = ImageBuffer::from_pixel(17, 15, Rgba([240, 10, 20, 255]));
        let popup_png = encode_png_rgba(popup_img).unwrap();

        let live_canvas =
            canvas_for_windows([20, 20], &base_bounds, 2.0, std::slice::from_ref(&child));
        let out_png = composite_owned_popups_with(&base_bounds, 2.0, base_png, &[child], |wid| {
            assert_eq!(wid, 99);
            Ok(popup_png.clone())
        });
        let out = decode_png_rgba(&out_png).unwrap();
        assert_eq!([out.width(), out.height()], live_canvas);
        assert_eq!((out.width(), out.height()), (26, 28));
        assert_eq!(out.get_pixel(5, 5).0, [20, 40, 60, 255]);
        assert_eq!(out.get_pixel(12, 14).0, [240, 10, 20, 255]);
        assert_eq!(out.get_pixel(25, 27).0, [240, 10, 20, 255]);
    }
}
