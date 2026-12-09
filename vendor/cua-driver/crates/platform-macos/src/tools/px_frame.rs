//! The one place that turns window-local screenshot pixels into screen
//! coordinates for the pixel rungs (`click`, `double_click`, `right_click`,
//! `drag`, `scroll`).
//!
//! Issue #2237: each of those tools carried a byte-identical copy of this
//! translation, and every copy silently reinterpreted window-local pixels as
//! screen-absolute when `window_bounds_by_id` returned `None`. A dismissed
//! Open/Save panel's coordinates then landed on whatever was behind it - a
//! misclick reported as success. There is no safe fallback here: without the
//! window's origin there is nothing to add the local point to, so a missing or
//! stale window is a refusal.

use cua_driver_core::{
    grounding::{GroundingFrame, ParkedCursor, ACTION_FRAME},
    protocol::ToolResult,
};

use crate::windows::{WindowBounds, WindowInfo};

/// A window's screen origin plus the physical-pixels-per-logical-point scale
/// of its `screencapture` output.
#[derive(Debug, Clone)]
pub struct WindowPxFrame {
    pub bounds: WindowBounds,
    pub dimensions: [u32; 2],
    /// Physical capture pixels per logical point (1.0 non-Retina, 2.0 Retina).
    pub scale: f64,
}

impl WindowPxFrame {
    pub async fn parked(
        &self,
        pid: i32,
        window_id: u32,
        pixels: [f64; 2],
    ) -> Result<ParkedCursor, ToolResult> {
        self.parked_with_windows(
            pid,
            window_id,
            pixels,
            crate::windows::pid_on_screen_windows_any_layer,
        )
        .await
    }

    async fn parked_with_windows(
        &self,
        pid: i32,
        window_id: u32,
        pixels: [f64; 2],
        list_windows: impl FnOnce(i32) -> Vec<WindowInfo> + Send + 'static,
    ) -> Result<ParkedCursor, ToolResult> {
        let frame = match ACTION_FRAME.try_with(|frame| *frame) {
            Ok(frame) => frame,
            Err(_) => {
                let windows = tokio::task::spawn_blocking(move || list_windows(pid))
                    .await
                    .map_err(|_| changed_frame())?;
                GroundingFrame {
                    pid,
                    window_id,
                    bounds: [
                        self.bounds.x,
                        self.bounds.y,
                        self.bounds.width,
                        self.bounds.height,
                    ],
                    native: self.dimensions,
                    canvas: super::popup_composite::canvas_from_window_list(
                        pid,
                        window_id,
                        &self.bounds,
                        self.scale,
                        self.dimensions,
                        windows,
                    ),
                    scale: self.scale,
                }
            }
        };
        Ok(ParkedCursor { frame, pixels })
    }

    pub(super) fn contains_or_owned_popup(
        &self,
        pid: i32,
        window_id: u32,
        screen_x: f64,
        screen_y: f64,
    ) -> bool {
        let local_x = screen_x - self.bounds.x;
        let local_y = screen_y - self.bounds.y;
        ((0.0..self.bounds.width).contains(&local_x)
            && (0.0..self.bounds.height).contains(&local_y))
            || super::click::target_helpers::screen_point_in_owned_transient_popup(
                pid,
                window_id,
                &self.bounds,
                screen_x,
                screen_y,
            )
    }
    /// Window-local capture pixels → `(screen_x, screen_y, local_pt_x,
    /// local_pt_y)`. Public PID event routes use the local-point pair for
    /// `CGEventSetWindowLocation`; the SkyLight PID/window-routed click keeps
    /// the screen-point pair because WindowServer derives local coordinates.
    pub fn to_screen(&self, cx: f64, cy: f64) -> (f64, f64, f64, f64) {
        let lx = cx / self.scale;
        let ly = cy / self.scale;
        (self.bounds.x + lx, self.bounds.y + ly, lx, ly)
    }
}

fn changed_frame() -> ToolResult {
    ToolResult::error("The captured window or popup changed. Locate the target again.")
        .with_structured(serde_json::json!({"code":"cursor_frame_changed"}))
}

fn captured_frame(frame: GroundingFrame) -> WindowPxFrame {
    let [x, y, width, height] = frame.bounds;
    WindowPxFrame {
        bounds: WindowBounds {
            x,
            y,
            width,
            height,
        },
        dimensions: frame.native,
        scale: frame.scale,
    }
}

pub(super) fn check_grounded_window(
    frame: GroundingFrame,
    pid: i32,
    window_id: u32,
) -> Result<(), ToolResult> {
    if (pid, window_id) != (frame.pid, frame.window_id) {
        return Err(changed_frame());
    }
    verify_geometry(frame, crate::windows::all_windows_any_layer(), None)
}

fn verify_geometry(
    frame: GroundingFrame,
    windows: Vec<crate::windows::WindowInfo>,
    point: Option<[f64; 2]>,
) -> Result<(), ToolResult> {
    let base = windows
        .iter()
        .find(|win| win.window_id == frame.window_id && win.pid == frame.pid)
        .ok_or_else(changed_frame)?;
    let bounds = base.bounds.clone();
    if [bounds.x, bounds.y, bounds.width, bounds.height] != frame.bounds {
        return Err(changed_frame());
    }
    let popups =
        super::popup_composite::owned_popups_in(windows, frame.pid, frame.window_id, &bounds);
    if super::popup_composite::canvas_for_windows(frame.native, &bounds, frame.scale, &popups)
        != frame.canvas
    {
        return Err(changed_frame());
    }
    if let Some([x, y]) = point {
        let contains = |bounds: &WindowBounds| {
            (bounds.x..bounds.x + bounds.width).contains(&x)
                && (bounds.y..bounds.y + bounds.height).contains(&y)
        };
        if !contains(&bounds) && !popups.iter().any(|popup| contains(&popup.bounds)) {
            return Err(changed_frame());
        }
    }
    Ok(())
}

pub(super) async fn recheck_grounded_point(screen_x: f64, screen_y: f64) -> Result<(), ToolResult> {
    let Ok(frame) = ACTION_FRAME.try_with(|frame| *frame) else {
        return Ok(());
    };
    tokio::task::spawn_blocking(move || {
        verify_geometry(
            frame,
            crate::windows::all_windows_any_layer(),
            Some([screen_x, screen_y]),
        )
    })
    .await
    .map_err(|_| changed_frame())?
}

/// Why a window-local pixel action cannot be translated.
#[derive(Debug, Clone, PartialEq)]
pub enum PxFrameError {
    /// WindowServer has no usable frame for this id: it was closed, the id is
    /// stale or fabricated, or the record carries degenerate `0×0` bounds
    /// (`windows.rs`'s missing-`kCGWindowBounds` default), which would make
    /// the window origin indistinguishable from the screen origin.
    WindowNotFound { window_id: u32 },
    /// The current capture could not be obtained or decoded, so its pixel
    /// coordinate system cannot be proven against the WindowServer frame.
    CaptureUnavailable { window_id: u32, reason: String },
    /// The capture dimensions are not a coherent 1×/2× representation of the
    /// requested WindowServer frame. Dispatching with this transform would
    /// recreate #2237's wrong-surface misclick.
    FrameMismatch {
        window_id: u32,
        bounds_width: f64,
        bounds_height: f64,
        capture_width: u32,
        capture_height: u32,
        scale_x: f64,
        scale_y: f64,
    },
}

/// Validate that a raw window capture and its WindowServer bounds describe one
/// coordinate frame, returning the physical-pixels-per-point backing scale.
///
/// macOS window captures are 1× or 2×. Small rounding differences are allowed,
/// but arbitrary ratios are not: the original #2237 failure paired a parent
/// window screenshot with panel bounds and would otherwise look like a
/// plausible-but-wrong ~2.2× scale.
pub fn validate_capture_frame(
    window_id: u32,
    bounds: &WindowBounds,
    capture_px_w: u32,
    capture_px_h: u32,
) -> Result<f64, PxFrameError> {
    if bounds.width <= 0.0 || bounds.height <= 0.0 {
        return Err(PxFrameError::WindowNotFound { window_id });
    }
    let scale_x = capture_px_w as f64 / bounds.width;
    let scale_y = capture_px_h as f64 / bounds.height;
    let nearest = if (scale_x - 1.0).abs() <= (scale_x - 2.0).abs() {
        1.0
    } else {
        2.0
    };
    let coherent = scale_x.is_finite()
        && scale_y.is_finite()
        && (scale_x - scale_y).abs() <= 0.03
        && (scale_x - nearest).abs() <= 0.03
        && (scale_y - nearest).abs() <= 0.03;
    if coherent {
        Ok(nearest)
    } else {
        Err(PxFrameError::FrameMismatch {
            window_id,
            bounds_width: bounds.width,
            bounds_height: bounds.height,
            capture_width: capture_px_w,
            capture_height: capture_px_h,
            scale_x,
            scale_y,
        })
    }
}

/// Resolve `window_id`'s screen origin and capture scale. Blocking: enumerates
/// CGWindowList and takes one window capture to measure the scale.
pub fn resolve_window_px_frame(window_id: u32) -> Result<WindowPxFrame, PxFrameError> {
    let bounds = crate::windows::window_bounds_by_id(window_id)
        .filter(|b| b.width > 0.0 && b.height > 0.0)
        .ok_or(PxFrameError::WindowNotFound { window_id })?;
    // A window-local point is meaningful only when the current capture proves
    // the same frame and scale. Never guess 1× on capture failure.
    let png = crate::capture::screenshot_window_bytes(window_id).map_err(|e| {
        PxFrameError::CaptureUnavailable {
            window_id,
            reason: e.to_string(),
        }
    })?;
    let (pw, ph) =
        crate::capture::png_dimensions(&png).map_err(|e| PxFrameError::CaptureUnavailable {
            window_id,
            reason: e.to_string(),
        })?;
    let scale = validate_capture_frame(window_id, &bounds, pw, ph)?;
    Ok(WindowPxFrame {
        bounds,
        dimensions: [pw, ph],
        scale,
    })
}

/// The shared refusal for a pixel action whose window cannot be framed.
pub fn refusal(error: &PxFrameError) -> ToolResult {
    match error {
        PxFrameError::WindowNotFound { window_id } => ToolResult::error(format!(
            "window_id {window_id} has no live frame, so window-local pixels cannot be \
             translated to screen coordinates. Refusing to dispatch - treating them as \
             screen-absolute would act on whatever is behind the closed window. Call \
             list_windows for a current window_id, then re-snapshot with get_window_state."
        ))
        .with_structured(error_structured(error)),
        PxFrameError::CaptureUnavailable { window_id, reason } => ToolResult::error(format!(
            "window_id {window_id}'s current capture is unavailable ({reason}), so its \
                 pixel coordinate frame cannot be verified. Refusing to dispatch."
        ))
        .with_structured(error_structured(error)),
        PxFrameError::FrameMismatch {
            window_id,
            bounds_width,
            bounds_height,
            capture_width,
            capture_height,
            scale_x,
            scale_y,
        } => ToolResult::error(format!(
            "window_id {window_id}'s capture is {capture_width}x{capture_height}, but its \
             WindowServer bounds are {bounds_width:.2}x{bounds_height:.2} points \
             (scale_x={scale_x:.4}, scale_y={scale_y:.4}). These are not one coherent \
             1x/2x frame. Refusing to dispatch."
        ))
        .with_structured(error_structured(error)),
    }
}

/// Structured form shared by action refusals and a successful state snapshot
/// whose optional screenshot could not be proven. The latter must keep its AX
/// payload rather than turning a capture problem into a total perception
/// failure.
pub fn error_structured(error: &PxFrameError) -> serde_json::Value {
    match error {
        PxFrameError::WindowNotFound { window_id } => serde_json::json!({
            "code": "px_window_not_found",
            "window_id": window_id,
            "suggestion": "refusing to interpret window-local pixels as screen-absolute; \
                           call list_windows for a current window_id"
        }),
        PxFrameError::CaptureUnavailable { window_id, reason } => serde_json::json!({
            "code": "px_capture_unavailable",
            "window_id": window_id,
            "reason": reason,
            "suggestion": "re-snapshot the window after capture permission/state recovers"
        }),
        PxFrameError::FrameMismatch {
            window_id,
            bounds_width,
            bounds_height,
            capture_width,
            capture_height,
            scale_x,
            scale_y,
        } => serde_json::json!({
            "code": "px_frame_mismatch",
            "window_id": window_id,
            "window_bounds": {
                "width": bounds_width,
                "height": bounds_height
            },
            "capture_size": {
                "width": capture_width,
                "height": capture_height
            },
            "scale_x": scale_x,
            "scale_y": scale_y,
            "suggestion": "re-list and re-snapshot the exact window; do not reuse coordinates \
                           from a different surface"
        }),
    }
}

/// Resolve the frame off the async path, mapping both the task error and the
/// refusal onto a `ToolResult` the caller can return directly.
pub async fn resolve_or_refuse(window_id: u32) -> Result<WindowPxFrame, ToolResult> {
    if let Ok(frame) = ACTION_FRAME.try_with(|frame| *frame) {
        return (frame.window_id == window_id)
            .then(|| captured_frame(frame))
            .ok_or_else(changed_frame);
    }
    match tokio::task::spawn_blocking(move || resolve_window_px_frame(window_id)).await {
        Ok(Ok(frame)) => Ok(frame),
        Ok(Err(e)) => Err(refusal(&e)),
        Err(e) => Err(ToolResult::error(format!(
            "window frame lookup for window_id {window_id} failed: {e}. Not dispatching."
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(scale: f64) -> WindowPxFrame {
        WindowPxFrame {
            dimensions: [(500.0 * scale) as u32; 2],
            bounds: WindowBounds {
                x: 100.0,
                y: 580.0,
                width: 500.0,
                height: 500.0,
            },
            scale,
        }
    }

    fn popup_windows() -> [WindowInfo; 2] {
        let base = WindowInfo {
            window_id: 42,
            pid: 17,
            app_name: String::new(),
            title: String::new(),
            bounds: frame(2.0).bounds,
            layer: 0,
            z_index: 0,
            is_on_screen: true,
            current_space_id: None,
            on_current_space: None,
            space_ids: None,
        };
        let popup = WindowInfo {
            window_id: 43,
            layer: 101,
            bounds: WindowBounds {
                x: 590.0,
                y: 630.0,
                width: 110.0,
                height: 40.0,
            },
            ..base.clone()
        };
        [base, popup]
    }

    #[tokio::test]
    async fn accessibility_park_accepts_unchanged_popup_and_refuses_closed_or_resized_canvas() {
        use cua_driver_core::grounding::CursorPoint;
        for (scale, width) in [(1.0, 600), (2.0, 1200)] {
            let [base, popup] = popup_windows();
            let frame = frame(scale);
            let pixels = [200.0 * scale, 50.0 * scale];
            let parked = frame
                .parked_with_windows(base.pid, base.window_id, pixels, move |_| vec![base, popup])
                .await
                .unwrap();
            let current = GroundingFrame {
                pid: 17,
                window_id: 42,
                bounds: [100.0, 580.0, 500.0, 500.0],
                native: frame.dimensions,
                canvas: [width, frame.dimensions[1]],
                scale,
            };
            assert_eq!(CursorPoint::Parked(parked).pixels(current).unwrap(), pixels);
            for canvas in [current.native, [width + 1, current.canvas[1]]] {
                assert_eq!(
                    CursorPoint::Parked(parked)
                        .pixels(GroundingFrame { canvas, ..current })
                        .unwrap_err()
                        .structured_content
                        .unwrap()["code"],
                    "cursor_frame_changed"
                );
            }
        }
    }

    #[tokio::test]
    async fn frame_changes_or_an_unowned_popup_refuse_after_grounding() {
        let [base, popup] = popup_windows();
        let windows = vec![base.clone(), popup.clone()];
        let captured = frame(2.0)
            .parked_with_windows(base.pid, base.window_id, [0.0; 2], move |_| windows)
            .await
            .unwrap()
            .frame;
        let point = Some([650.0, 650.0]);
        assert!(verify_geometry(captured, vec![base.clone(), popup.clone()], point).is_ok());
        assert!(verify_geometry(
            captured,
            vec![base.clone(), popup.clone()],
            Some([650.0, 700.0])
        )
        .is_err());
        let refuses = |windows| {
            assert_eq!(
                verify_geometry(captured, windows, point)
                    .unwrap_err()
                    .structured_content
                    .unwrap()["code"],
                "cursor_frame_changed"
            );
        };
        refuses(vec![]);
        refuses(vec![base.clone()]);
        let mut windows = vec![base, popup];
        windows[1].pid += 1;
        refuses(windows.clone());
        windows[1].pid -= 1;
        windows[0].pid += 1;
        refuses(windows.clone());
        windows[0].pid -= 1;
        windows[0].bounds.x += 1.0;
        refuses(windows.clone());
        windows[0].bounds.x -= 1.0;
        windows[0].bounds.width += 1.0;
        refuses(windows);
    }

    #[test]
    fn resolves_1x_window_local_to_screen() {
        let (sx, sy, lx, ly) = frame(1.0).to_screen(30.0, 40.0);
        assert_eq!((sx, sy), (130.0, 620.0));
        assert_eq!((lx, ly), (30.0, 40.0));
    }

    #[test]
    fn resolves_2x_retina_scale() {
        // A point 60 capture px in is 30 pt in.
        let (sx, sy, lx, ly) = frame(2.0).to_screen(60.0, 80.0);
        assert_eq!((sx, sy), (130.0, 620.0));
        assert_eq!((lx, ly), (30.0, 40.0));
    }

    #[test]
    fn backing_scale_detects_retina_capture() {
        let b = frame(1.0).bounds;
        assert_eq!(validate_capture_frame(11, &b, 1000, 1000).unwrap(), 2.0);
    }

    #[test]
    fn backing_scale_is_one_for_point_sized_capture() {
        let b = frame(1.0).bounds;
        assert_eq!(validate_capture_frame(11, &b, 500, 500).unwrap(), 1.0);
    }

    #[test]
    fn backing_scale_never_divides_by_zero_bounds() {
        // windows.rs defaults absent kCGWindowBounds to 0×0.
        let mut b = frame(1.0).bounds;
        b.width = 0.0;
        assert_eq!(
            validate_capture_frame(11, &b, 1000, 1000),
            Err(PxFrameError::WindowNotFound { window_id: 11 })
        );
    }

    #[test]
    fn capture_narrower_than_bounds_is_a_mismatch() {
        let b = frame(1.0).bounds;
        assert!(matches!(
            validate_capture_frame(11, &b, 250, 250),
            Err(PxFrameError::FrameMismatch { .. })
        ));
    }

    #[test]
    fn parent_capture_cannot_masquerade_as_a_panel_scale() {
        let bounds = WindowBounds {
            x: 72.0,
            y: 88.0,
            width: 880.0,
            height: 448.0,
        };
        assert!(matches!(
            validate_capture_frame(55, &bounds, 1920, 960),
            Err(PxFrameError::FrameMismatch { .. })
        ));
    }

    /// Locks the exact regression: a stale window_id used to fall through to
    /// "treat x,y as screen coordinates".
    #[test]
    fn missing_window_refuses_instead_of_treating_local_as_screen_px() {
        let refused = refusal(&PxFrameError::WindowNotFound { window_id: 67340 });
        assert_eq!(refused.is_error, Some(true));
        let structured = refused.structured_content.expect("structured refusal");
        assert_eq!(structured["code"], "px_window_not_found");
        assert_eq!(structured["window_id"], 67340);
        assert!(
            structured["suggestion"]
                .as_str()
                .unwrap()
                .contains("list_windows"),
            "the refusal must name the retry path"
        );
    }
}
