//! Lightweight pre/post-click AX state diff and missed-click crosshair crop.
//!
//! Captures a bounded snapshot of `(pid, window_id)` immediately before click
//! actuation, settles `150ms` (unless `post_action_wait == Some("none")`), and
//! diffs the post-click state. Surfaces concrete UI changes inside `summary`
//! and `evidence[].detail`, or writes a `280x180` crosshair landing crop PNG
//! under `std::env::temp_dir()` when a pixel click produces zero AX change.

use core_foundation::base::{CFRelease, CFTypeRef};
use image::{ColorType, DynamicImage, ImageBuffer, ImageDecoder, ImageFormat, Rgba};
use std::collections::BTreeSet;
use std::path::PathBuf;

use crate::ax::bindings::{
    ax_get_window_id, copy_children, copy_element_attr, copy_string_attr, copy_stringish_attr,
    AXUIElementCreateApplication, AXUIElementRef, AXUIElementSetMessagingTimeout,
};

const DIFF_SETTLE_MAX_MS: u64 = 150;
const DIFF_POLL_MS: u64 = 25;
const CROP_WIDTH: u32 = 280;
const CROP_HEIGHT: u32 = 180;
const MAX_MENU_ITEMS_READ: usize = 32;
const FAST_AX_TIMEOUT_SECS: f32 = 0.25;
const MAX_MISSED_CLICK_CROPS: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PreClickState {
    pub transient_window_ids: BTreeSet<u32>,
    pub open_menu_items: Vec<String>,
    pub focused_role: Option<String>,
    pub focused_label: Option<String>,
    pub focused_value: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostClickReport {
    /// Positive observed changes (empty when zero AX state change occurred).
    pub changes: Vec<String>,
    ///Formatted status sentence: either `"Observed change: ..."` or `"No AX state change observed..."`.
    pub note: String,
    /// Optional `280x180` crosshair crop PNG written on zero-change pixel clicks.
    pub landing_crop_path: Option<PathBuf>,
}

impl PostClickReport {
    pub fn has_changes(&self) -> bool {
        !self.changes.is_empty()
    }

    pub fn evidence_detail(&self) -> Option<String> {
        self.has_changes().then(|| self.changes.join("; "))
    }
}

pub fn should_wait_post_click(post_action_wait: Option<&str>) -> bool {
    match post_action_wait
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("none" | "0" | "false" | "off") => false,
        Some(_) => true,
        None => !cua_driver_core::step_pacing::in_batch(),
    }
}

/// Capture lightweight live state on `(pid, window_id)` before a click.
pub fn snapshot_pre_click(pid: i32, window_id: Option<u32>) -> PreClickState {
    let base_bounds = window_id.and_then(crate::windows::window_bounds_by_id);
    let all_on_screen = crate::windows::pid_on_screen_windows_any_layer(pid);
    let base_layer = window_id
        .and_then(|wid| all_on_screen.iter().find(|w| w.window_id == wid))
        .map(|w| w.layer)
        .unwrap_or(0);

    let transient_window_ids: BTreeSet<u32> = all_on_screen
        .into_iter()
        .filter(|w| {
            Some(w.window_id) != window_id
                && w.is_on_screen
                && w.bounds.width >= 4.0
                && w.bounds.height >= 4.0
                && w.layer > base_layer
                && base_bounds.as_ref().is_none_or(|b| {
                    super::popup_composite::bounds_edge_distance_pt(b, &w.bounds)
                        <= super::popup_composite::POPUP_PROXIMITY_PT
                })
        })
        .map(|w| w.window_id)
        .collect();

    let (focused_role, focused_label, focused_value, open_menu_items) = unsafe {
        let app = AXUIElementCreateApplication(pid);
        if app.is_null() {
            (None, None, None, Vec::new())
        } else {
            let _ = AXUIElementSetMessagingTimeout(app, FAST_AX_TIMEOUT_SECS);
            let focused = copy_element_attr(app, "AXFocusedUIElement");
            let mut f_role = None;
            let mut f_label = None;
            let mut f_val = None;
            let mut menu_items = Vec::new();

            if let Some(el) = focused {
                let _ = AXUIElementSetMessagingTimeout(el, FAST_AX_TIMEOUT_SECS);
                f_role = copy_string_attr(el, "AXRole");
                f_label = copy_string_attr(el, "AXTitle")
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| {
                        copy_string_attr(el, "AXDescription").filter(|s| !s.trim().is_empty())
                    })
                    .or_else(|| {
                        copy_string_attr(el, "AXIdentifier").filter(|s| !s.trim().is_empty())
                    });
                f_val = copy_stringish_attr(el, "AXValue")
                    .map(|v| v.state_value)
                    .filter(|s| !s.trim().is_empty());
                collect_open_menu_titles_from_element(el, &mut menu_items);
                CFRelease(el as CFTypeRef);
            }

            if menu_items.is_empty() {
                collect_open_menu_titles_from_app(app, &transient_window_ids, &mut menu_items);
            }

            CFRelease(app as CFTypeRef);
            (f_role, f_label, f_val, menu_items)
        }
    };

    PreClickState {
        transient_window_ids,
        open_menu_items,
        focused_role,
        focused_label,
        focused_value,
    }
}

unsafe fn collect_open_menu_titles_from_element(element: AXUIElementRef, out: &mut Vec<String>) {
    let role = copy_string_attr(element, "AXRole").unwrap_or_default();
    if role == "AXMenu" {
        read_menu_children_titles(element, out);
        return;
    }
    if !matches!(
        role.as_str(),
        "AXPopUpButton" | "AXComboBox" | "AXMenuButton" | "AXMenuBarItem" | "AXMenuItem"
    ) {
        return;
    }
    for child in copy_children(element) {
        let _ = AXUIElementSetMessagingTimeout(child, FAST_AX_TIMEOUT_SECS);
        if out.len() < MAX_MENU_ITEMS_READ
            && copy_string_attr(child, "AXRole").as_deref() == Some("AXMenu")
        {
            read_menu_children_titles(child, out);
        }
        CFRelease(child as CFTypeRef);
    }
}

unsafe fn collect_open_menu_titles_from_app(
    app: AXUIElementRef,
    transient_window_ids: &BTreeSet<u32>,
    out: &mut Vec<String>,
) {
    for child in copy_children(app) {
        let _ = AXUIElementSetMessagingTimeout(child, FAST_AX_TIMEOUT_SECS);
        let role = copy_string_attr(child, "AXRole").unwrap_or_default();
        if role == "AXMenu" && out.len() < MAX_MENU_ITEMS_READ {
            read_menu_children_titles(child, out);
        } else if role == "AXWindow"
            && !transient_window_ids.is_empty()
            && out.len() < MAX_MENU_ITEMS_READ
        {
            // Scan ONLY transient windows (`layer > base_layer`), never layer-0 main windows.
            if ax_get_window_id(child).is_some_and(|wid| transient_window_ids.contains(&wid)) {
                for sub in copy_children(child) {
                    let _ = AXUIElementSetMessagingTimeout(sub, FAST_AX_TIMEOUT_SECS);
                    let sub_role = copy_string_attr(sub, "AXRole").unwrap_or_default();
                    if sub_role == "AXMenu" && out.len() < MAX_MENU_ITEMS_READ {
                        read_menu_children_titles(sub, out);
                    }
                    CFRelease(sub as CFTypeRef);
                }
            }
        }
        CFRelease(child as CFTypeRef);
    }
}

unsafe fn read_menu_children_titles(menu: AXUIElementRef, out: &mut Vec<String>) {
    for item in copy_children(menu) {
        if out.len() >= MAX_MENU_ITEMS_READ {
            CFRelease(item as CFTypeRef);
            continue;
        }
        let _ = AXUIElementSetMessagingTimeout(item, FAST_AX_TIMEOUT_SECS);
        let role = copy_string_attr(item, "AXRole").unwrap_or_default();
        if role == "AXMenuItem" {
            if let Some(title) = copy_string_attr(item, "AXTitle")
                .map(|t| t.trim().to_owned())
                .filter(|t| !t.is_empty())
            {
                if !out.contains(&title) {
                    out.push(title);
                }
            }
        }
        CFRelease(item as CFTypeRef);
    }
}

/// Pure diff between `before` and `after` states.
pub fn diff_states(before: &PreClickState, after: &PreClickState) -> Vec<String> {
    let mut deltas = Vec::new();

    let added_windows: Vec<u32> = after
        .transient_window_ids
        .difference(&before.transient_window_ids)
        .copied()
        .collect();
    let closed_windows: Vec<u32> = before
        .transient_window_ids
        .difference(&after.transient_window_ids)
        .copied()
        .collect();
    if !added_windows.is_empty() {
        let ids = added_windows
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        deltas.push(format!("popup/child window opened (window_id {ids})"));
    }
    if !closed_windows.is_empty() {
        let ids = closed_windows
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        deltas.push(format!("popup/child window closed (window_id {ids})"));
    }

    if before.open_menu_items != after.open_menu_items {
        if before.open_menu_items.is_empty() && !after.open_menu_items.is_empty() {
            let preview: Vec<&str> = after
                .open_menu_items
                .iter()
                .take(6)
                .map(String::as_str)
                .collect();
            deltas.push(format!(
                "AXMenu opened with {} item(s) [{}]",
                after.open_menu_items.len(),
                preview.join(", ")
            ));
        } else if !before.open_menu_items.is_empty() && after.open_menu_items.is_empty() {
            deltas.push("AXMenu closed".to_owned());
        } else {
            let preview: Vec<&str> = after
                .open_menu_items
                .iter()
                .take(6)
                .map(String::as_str)
                .collect();
            deltas.push(format!("AXMenu items changed [{}]", preview.join(", ")));
        }
    }

    if (before.focused_role.as_ref(), before.focused_label.as_ref())
        != (after.focused_role.as_ref(), after.focused_label.as_ref())
    {
        let role = after.focused_role.as_deref().unwrap_or("none");
        match after.focused_label.as_deref() {
            Some(label) => deltas.push(format!("focus moved to {role} \"{label}\"")),
            None => deltas.push(format!("focus moved to {role}")),
        }
    } else if before.focused_value != after.focused_value {
        if let Some(val) = after.focused_value.as_deref() {
            let clipped: String = val.chars().take(48).collect();
            deltas.push(format!("focused value changed to \"{clipped}\""));
        } else {
            deltas.push("focused value cleared".to_owned());
        }
    }

    deltas
}

/// Settle `150ms` (when enabled), snapshot post-click state, diff against `before`,
/// and optionally write a `280x180` crosshair crop PNG under `std::env::temp_dir()`
/// when a pixel click produces zero AX change.
pub async fn observe_post_click(
    pid: i32,
    window_id: Option<u32>,
    before: PreClickState,
    wait_enabled: bool,
    missed_pixel_crop_point: Option<(f64, f64)>,
) -> Option<PostClickReport> {
    observe_post_click_with_window_flag(
        pid,
        window_id,
        before,
        wait_enabled,
        missed_pixel_crop_point,
        false,
    )
    .await
}

pub async fn observe_post_click_with_window_flag(
    pid: i32,
    window_id: Option<u32>,
    before: PreClickState,
    wait_enabled: bool,
    missed_pixel_crop_point: Option<(f64, f64)>,
    window_changed: bool,
) -> Option<PostClickReport> {
    if !wait_enabled {
        return None;
    }

    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(DIFF_SETTLE_MAX_MS);
    loop {
        tokio::time::sleep(std::time::Duration::from_millis(DIFF_POLL_MS)).await;
        let before_ref = before.clone();
        let changes = tokio::task::spawn_blocking(move || {
            let after = snapshot_pre_click(pid, window_id);
            diff_states(&before_ref, &after)
        })
        .await
        .unwrap_or_default();
        if !changes.is_empty() {
            let note = format!("Observed change: {}.", changes.join("; "));
            return Some(PostClickReport {
                changes,
                note,
                landing_crop_path: None,
            });
        }
        if std::time::Instant::now() >= deadline {
            break;
        }
    }

    tokio::task::spawn_blocking(move || {
        if window_changed {
            let changes = vec!["top-level window or foreground state changed".to_owned()];
            let note = "Observed change: top-level window or foreground state changed.".to_owned();
            return PostClickReport {
                changes,
                note,
                landing_crop_path: None,
            };
        }
        let landing_crop_path = match (window_id, missed_pixel_crop_point) {
            (Some(wid), Some((win_px_x, win_px_y))) => {
                write_missed_click_crop(pid, wid, win_px_x, win_px_y).ok()
            }
            _ => None,
        };
        let note = match landing_crop_path.as_ref() {
            Some(path) => format!(
                "No AX state change observed (missed-click landing crop: {}).",
                path.display()
            ),
            None => "No AX state change observed.".to_owned(),
        };
        PostClickReport {
            changes: Vec::new(),
            note,
            landing_crop_path,
        }
    })
    .await
    .ok()
}

/// Render a `280x180` crosshair crop centered around `(native_px_x, native_px_y)`
/// in the window's native capture PNG and write it under `std::env::temp_dir()`.
pub fn write_missed_click_crop_from_png(
    png_bytes: &[u8],
    native_px_x: f64,
    native_px_y: f64,
    out_path: &std::path::Path,
) -> anyhow::Result<()> {
    let decoder = image::codecs::png::PngDecoder::new(std::io::Cursor::new(png_bytes))?;
    let (w, h) = decoder.dimensions();
    let color = decoder.color_type();
    let mut buf = vec![0u8; decoder.total_bytes() as usize];
    decoder.read_image(&mut buf)?;
    let full = match color {
        ColorType::Rgba8 => DynamicImage::ImageRgba8(
            ImageBuffer::from_raw(w, h, buf)
                .ok_or_else(|| anyhow::anyhow!("invalid RGBA buffer"))?,
        ),
        ColorType::Rgb8 => DynamicImage::ImageRgb8(
            ImageBuffer::from_raw(w, h, buf)
                .ok_or_else(|| anyhow::anyhow!("invalid RGB buffer"))?,
        ),
        other => anyhow::bail!("unsupported color type: {other:?}"),
    }
    .to_rgba8();

    let crop_w = CROP_WIDTH.min(w.max(1));
    let crop_h = CROP_HEIGHT.min(h.max(1));
    let cx = native_px_x.round() as i64;
    let cy = native_px_y.round() as i64;
    let max_x0 = i64::from(w.saturating_sub(crop_w));
    let max_y0 = i64::from(h.saturating_sub(crop_h));
    let x0 = (cx - i64::from(crop_w) / 2).clamp(0, max_x0) as u32;
    let y0 = (cy - i64::from(crop_h) / 2).clamp(0, max_y0) as u32;

    let mut cropped: ImageBuffer<Rgba<u8>, Vec<u8>> =
        image::imageops::crop_imm(&full, x0, y0, crop_w, crop_h).to_image();
    // Pad onto exact 280x180 canvas if the source window was smaller than 280x180.
    let (canvas, local_x, local_y) = if crop_w < CROP_WIDTH || crop_h < CROP_HEIGHT {
        let mut padded = ImageBuffer::from_pixel(CROP_WIDTH, CROP_HEIGHT, Rgba([0, 0, 0, 255]));
        image::imageops::replace(&mut padded, &cropped, 0, 0);
        (
            padded,
            (native_px_x - f64::from(x0)).clamp(0.0, f64::from(CROP_WIDTH - 1)),
            (native_px_y - f64::from(y0)).clamp(0.0, f64::from(CROP_HEIGHT - 1)),
        )
    } else {
        let lx = (native_px_x - f64::from(x0)).clamp(0.0, f64::from(crop_w - 1));
        let ly = (native_px_y - f64::from(y0)).clamp(0.0, f64::from(crop_h - 1));
        (&mut cropped, lx, ly);
        (cropped, lx, ly)
    };

    let mut raw_crop = Vec::new();
    DynamicImage::ImageRgba8(canvas)
        .write_to(&mut std::io::Cursor::new(&mut raw_crop), ImageFormat::Png)?;
    let with_crosshair =
        cua_driver_core::image_utils::crosshair_png_bytes(&raw_crop, local_x, local_y)?;
    std::fs::write(out_path, with_crosshair)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(out_path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

fn missed_click_crop_dir() -> anyhow::Result<PathBuf> {
    let uid = unsafe { libc::geteuid() };
    let dir = std::env::temp_dir().join(format!("cua-missed-clicks-{uid}"));
    std::fs::create_dir_all(&dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(dir)
}

fn prune_missed_click_ring_buffer(dir: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let meta = entry.metadata().ok()?;
            if !meta.is_file() {
                return None;
            }
            let modified = meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            Some((modified, entry.path()))
        })
        .collect();
    if files.len() < MAX_MISSED_CLICK_CROPS {
        return;
    }
    files.sort_by_key(|(mtime, _)| *mtime);
    let to_remove = files.len().saturating_sub(MAX_MISSED_CLICK_CROPS - 1);
    for (_, path) in files.into_iter().take(to_remove) {
        let _ = std::fs::remove_file(path);
    }
}

fn write_missed_click_crop(
    pid: i32,
    window_id: u32,
    native_px_x: f64,
    native_px_y: f64,
) -> anyhow::Result<PathBuf> {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = missed_click_crop_dir()?;
    prune_missed_click_ring_buffer(&dir);
    let base_png = crate::capture::screenshot_window_bytes(window_id)?;
    let png = if let Some(bounds) =
        crate::windows::window_bounds_by_id(window_id).filter(|b| b.width > 0.0 && b.height > 0.0)
    {
        let scale = crate::capture::png_dimensions(&base_png)
            .map(|(w, _)| f64::from(w) / bounds.width)
            .unwrap_or(1.0);
        super::popup_composite::composite_owned_popups(pid, window_id, &bounds, scale, base_png)
    } else {
        base_png
    };
    let slot =
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % (MAX_MISSED_CLICK_CROPS as u64);
    let out_path = dir.join(format!("slot-{slot:02}-pid{pid}-win{window_id}.png"));
    write_missed_click_crop_from_png(&png, native_px_x, native_px_y, &out_path)?;
    Ok(out_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn post_action_wait_respects_none_opt_out() {
        assert!(should_wait_post_click(None));
        assert!(should_wait_post_click(Some("default")));
        assert!(should_wait_post_click(Some("auto")));
        assert!(!should_wait_post_click(Some("none")));
        assert!(!should_wait_post_click(Some("NONE")));
    }

    #[test]
    fn diff_states_reports_popup_menu_and_focus_transitions() {
        let before = PreClickState {
            transient_window_ids: BTreeSet::new(),
            open_menu_items: Vec::new(),
            focused_role: Some("AXPopUpButton".into()),
            focused_label: Some("Sort By".into()),
            focused_value: Some("Name".into()),
        };
        let after = PreClickState {
            transient_window_ids: BTreeSet::from([701]),
            open_menu_items: vec!["Name".into(), "Date Modified".into(), "Size".into()],
            focused_role: Some("AXMenuItem".into()),
            focused_label: Some("Date Modified".into()),
            focused_value: None,
        };
        let deltas = diff_states(&before, &after);
        assert_eq!(deltas.len(), 3);
        assert!(deltas[0].contains("701"));
        assert!(deltas[1].contains("AXMenu opened with 3 item(s)"));
        assert!(deltas[2].contains("focus moved to AXMenuItem \"Date Modified\""));

        let unchanged = diff_states(&before, &before);
        assert!(unchanged.is_empty());
    }

    #[test]
    fn missed_click_crop_writes_280x180_png_with_crosshair() {
        let full = ImageBuffer::from_pixel(600, 400, Rgba([30, 60, 90, 255]));
        let mut png = Vec::new();
        DynamicImage::ImageRgba8(full)
            .write_to(&mut std::io::Cursor::new(&mut png), ImageFormat::Png)
            .unwrap();
        let out = std::env::temp_dir().join(format!("cua-crop-test-{}.png", uuid::Uuid::new_v4()));
        write_missed_click_crop_from_png(&png, 320.0, 210.0, &out).unwrap();
        let bytes = std::fs::read(&out).unwrap();
        let _ = std::fs::remove_file(&out);
        assert_eq!(
            crate::capture::png_dimensions(&bytes).unwrap(),
            (CROP_WIDTH, CROP_HEIGHT)
        );
    }
}
