use async_trait::async_trait;
use core_foundation::base::{CFRelease, CFRetain, CFTypeRef};
use cua_driver_contract::{ScrollBy, ScrollInput};
use cua_driver_core::{
    protocol::ToolResult,
    tool::{Tool, ToolDef},
    tool_args::parse_typed_projection,
};
use serde_json::Value;
use std::sync::Arc;

use crate::apps;
use crate::ax::bindings::{
    ax_get_window_id, copy_ax_windows_including, copy_children, copy_element_attr,
    copy_number_attr, copy_string_attr, element_at_screen_position, element_screen_center,
    element_screen_rect, kAXErrorSuccess, perform_action, AXUIElementCreateApplication,
    AXUIElementRef, AXUIElementSetMessagingTimeout,
};
use crate::focus_guard;
use crate::window_change_detector::WindowChangeDetector;
use crate::windows::WindowBounds;

use super::ToolState;

/// Per-notch pixel step (`80px` per notch -> default `amount=3` rolls `240px`)
/// and per-page pixel step (`560px` per page) for the continuous wheel path.
const WHEEL_STEP_LINE_PX: i32 = 80;
const WHEEL_STEP_PAGE_PX: i32 = 560;

const PIXELS_MIN: u64 = 10;
const PIXELS_MAX: u64 = 4_000;
const POST_SCROLL_SETTLE_MS: u64 = 120;
const FAST_AX_TIMEOUT_SECS: f32 = 0.25;

/// Resolved pixel-wheel target in screen space, plus optional window-local
/// stamp + window id for backgrounded delivery.
#[derive(Debug, Clone)]
struct WheelTarget {
    screen_x: f64,
    screen_y: f64,
    win_local: Option<(f64, f64)>,
    wid: Option<u32>,
    /// Element screen rect `[x, y, w, h]` for the cursor glide; `None` for
    /// pixel targets.
    rect: Option<[f64; 4]>,
}

/// Snapshot of the target scroll container's progress before or after wheel dispatch.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ScrollReadbackSample {
    /// Scrollbar `AXValue` in `[0.0, 1.0]` along the active scroll axis.
    pub bar_value: Option<f64>,
    /// First visible content child edge (Y for vertical, X for horizontal).
    pub first_child_pos: Option<f64>,
    /// Last visible content child edge (Y for vertical, X for horizontal).
    pub last_child_pos: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ScrollReadbackOutcome {
    Moved { detail: String },
    UnchangedAtBoundary { detail: String },
    Unchanged { detail: String },
    Unavailable,
}

pub struct ScrollTool {
    state: Arc<ToolState>,
}

impl ScrollTool {
    pub fn new(state: Arc<ToolState>) -> Self {
        Self { state }
    }
}

static DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

/// Wheel notches or keystroke repetitions accepted in one call. The input
/// schema advertises this range and both delivery paths enforce it.
const AMOUNT_MIN: u64 = 1;
const AMOUNT_MAX: u64 = 50;

fn clamp_amount(requested: u64) -> usize {
    requested.clamp(AMOUNT_MIN, AMOUNT_MAX) as usize
}

fn clamp_pixels(requested: u64) -> i32 {
    requested.clamp(PIXELS_MIN, PIXELS_MAX) as i32
}

/// Compute total pixel distance and `(delta_y_per_tick, delta_x_per_tick, ticks)`
/// for a wheel scroll. When `pixels` is given, `ticks = 1` and the single delta
/// carries the exact pixel distance; otherwise `amount` multiplies the line
/// (`80px`) or page (`560px`) step.
fn compute_scroll_deltas(
    direction: &str,
    by: &str,
    amount: usize,
    pixels: Option<u64>,
) -> (i32, i32, usize, i32) {
    let (step_px, ticks) = match pixels {
        Some(px) => (clamp_pixels(px), 1usize),
        None => {
            let step = if by == "page" {
                WHEEL_STEP_PAGE_PX
            } else {
                WHEEL_STEP_LINE_PX
            };
            (step, amount.max(1))
        }
    };
    let total_px = step_px.saturating_mul(ticks as i32);
    let (dy, dx) = match direction {
        "down" => (-step_px, 0),
        "up" => (step_px, 0),
        "right" => (0, -step_px),
        "left" => (0, step_px),
        _ => (-step_px, 0),
    };
    (dy, dx, ticks, total_px)
}

fn resolve_normalized_scroll_args(state: &ToolState, args: &mut Value) -> Result<(), ToolResult> {
    super::click::target_helpers::resolve_normalized_xy_args("scroll", state, args)
}

/// Pure geometric selector for automatic no-target wheel placement:
/// 1. If the session's agent cursor is already strictly inside `window_bounds`,
///    keep scrolling right under the cursor.
/// 2. Otherwise pick the center of the largest visible `AXScrollArea` clipped to
///    `window_bounds`.
/// 3. Otherwise fall back to the center of `window_bounds`.
pub(crate) fn choose_auto_wheel_point(
    window_bounds: &WindowBounds,
    cursor_pos: Option<(f64, f64)>,
    scroll_areas: &[[f64; 4]],
) -> (f64, f64, Option<[f64; 4]>) {
    let inset_x = (window_bounds.width * 0.02).clamp(2.0, 12.0);
    let inset_y = (window_bounds.height * 0.02).clamp(2.0, 12.0);
    if let Some((cx, cy)) = cursor_pos {
        let inside_x = cx >= window_bounds.x + inset_x
            && cx <= window_bounds.x + window_bounds.width - inset_x;
        let inside_y = cy >= window_bounds.y + inset_y
            && cy <= window_bounds.y + window_bounds.height - inset_y;
        if inside_x && inside_y {
            return (cx, cy, None);
        }
    }

    let win_rect = [
        window_bounds.x,
        window_bounds.y,
        window_bounds.width,
        window_bounds.height,
    ];
    let mut best: Option<([f64; 4], f64)> = None;
    for &rect in scroll_areas {
        let Some(clipped) = intersect_rect(rect, win_rect) else {
            continue;
        };
        if clipped[2] < 24.0 || clipped[3] < 24.0 {
            continue;
        }
        let area = clipped[2] * clipped[3];
        if best.is_none_or(|(_, best_area)| area > best_area) {
            best = Some((clipped, area));
        }
    }
    if let Some((clipped, _)) = best {
        return (
            clipped[0] + clipped[2] * 0.5,
            clipped[1] + clipped[3] * 0.5,
            Some(clipped),
        );
    }

    (
        window_bounds.x + window_bounds.width * 0.5,
        window_bounds.y + window_bounds.height * 0.5,
        None,
    )
}

fn intersect_rect(a: [f64; 4], b: [f64; 4]) -> Option<[f64; 4]> {
    let left = a[0].max(b[0]);
    let top = a[1].max(b[1]);
    let right = (a[0] + a[2]).min(b[0] + b[2]);
    let bottom = (a[1] + a[3]).min(b[1] + b[3]);
    (right > left && bottom > top).then_some([left, top, right - left, bottom - top])
}

/// Compare pre-scroll and post-scroll snapshots of the scroll container to
/// report whether content actually moved or hit a scroll boundary.
pub(crate) fn classify_scroll_readback(
    direction: &str,
    before: Option<ScrollReadbackSample>,
    after: Option<ScrollReadbackSample>,
) -> ScrollReadbackOutcome {
    let (Some(b), Some(a)) = (before, after) else {
        return ScrollReadbackOutcome::Unavailable;
    };

    if let (Some(bv), Some(av)) = (b.bar_value, a.bar_value) {
        if (av - bv).abs() >= 0.004 {
            return ScrollReadbackOutcome::Moved {
                detail: format!("Observed scroll position {bv:.2} -> {av:.2}"),
            };
        }
        let at_end = matches!(direction, "down" | "right") && av >= 0.99;
        let at_start = matches!(direction, "up" | "left") && av <= 0.01;
        if at_end || at_start {
            // Double-check child motion in case scrollbar thumb was quantized.
            if let Some(px_shift) = observed_child_shift(b, a) {
                if px_shift >= 2.0 {
                    return ScrollReadbackOutcome::Moved {
                        detail: format!(
                            "Observed scroll position {bv:.2} -> {av:.2} (content shifted {px_shift:.0}pt)"
                        ),
                    };
                }
            }
            return ScrollReadbackOutcome::UnchangedAtBoundary {
                detail: format!("Reached end of scroll container (position unchanged at {av:.2})"),
            };
        }
    }

    if let Some(px_shift) = observed_child_shift(b, a) {
        if px_shift >= 2.0 {
            return ScrollReadbackOutcome::Moved {
                detail: format!("Observed content shift {px_shift:.0}pt"),
            };
        }
        if let Some(av) = a.bar_value {
            return ScrollReadbackOutcome::Unchanged {
                detail: format!("Scroll position unchanged at {av:.2} (0pt content shift)"),
            };
        }
        return ScrollReadbackOutcome::Unchanged {
            detail: "Scroll position unchanged (content did not move)".to_owned(),
        };
    }

    if let Some(av) = a.bar_value {
        return ScrollReadbackOutcome::Unchanged {
            detail: format!("Scroll position unchanged at {av:.2}"),
        };
    }

    ScrollReadbackOutcome::Unavailable
}

fn observed_child_shift(before: ScrollReadbackSample, after: ScrollReadbackSample) -> Option<f64> {
    let first_delta = match (before.first_child_pos, after.first_child_pos) {
        (Some(b), Some(a)) => Some((a - b).abs()),
        _ => None,
    };
    let last_delta = match (before.last_child_pos, after.last_child_pos) {
        (Some(b), Some(a)) => Some((a - b).abs()),
        _ => None,
    };
    match (first_delta, last_delta) {
        (Some(f), Some(l)) => Some(f.max(l)),
        (Some(f), None) => Some(f),
        (None, Some(l)) => Some(l),
        (None, None) => None,
    }
}

const ELECTRON_BACKGROUND_SCROLL_UNAVAILABLE: &str = "Background scroll is unavailable for \
     this Electron/Chromium window on macOS: it drops background wheel events and keystrokes, \
     and background scroll movement could not be established through accessibility. \
     Retry with delivery_mode:\"foreground\" (and the same window_id, element_token \
     or x,y); the driver briefly fronts that window, scrolls, and restores the prior frontmost \
     app.";

fn def() -> &'static ToolDef {
    DEF.get_or_init(|| ToolDef {
        name: "scroll".into(),
        description: "Scroll a window or scroll view using a smooth macOS continuous pixel scroll-wheel gesture.\n\
            - Auto-targeted wheel (default): pass `pid`, `window_id`, and `direction` (`up`/`down`/`left`/`right`). When no point or element is given, `scroll` automatically scrolls at the session cursor (if inside the window), the window's main `AXScrollArea`, or the window center - gliding the agent cursor there first.\n\
            - Specific scroller / nested pane: pass `element_token`, `match_label` (+ optional `match_role`), pixel `x, y`, or normalized `x_norm, y_norm` (`0..=1000`) to aim at a specific pane or sidebar.\n\
            - Distance: pass `pixels` (e.g. `300` or `600`) or `by: \"page\"` (`560px` per page) to cover long lists quickly; default `by: \"line\"` with `amount: 3` scrolls `240px` (`80px` per notch).\n\
            - Readback: check the returned scroll-progress delta (`Observed scroll position 0.00 -> 0.38` or `Reached end of scroll container`) so you stop immediately when hitting the top/bottom instead of scrolling blindly. Set `mode: \"key\"` only when you explicitly want PageDown/arrow keystrokes.".into(),
        input_schema: serde_json::json!({
            "type": "object",
            // `pid` conditionally required (validated in code), not pinned in the
            // schema - keeps the contract consistent across platforms.
            "required": ["direction"],
            "properties": {
                "session": { "type": "string", "description": "For multi-call work, prefer a short public session label and repeat it on every call that accepts it." },
                "pid": { "type": "integer", "description": "Target process ID. Required unless scope is \"desktop\" or element_token is supplied." },
                "direction": {
                    "type": "string",
                    "enum": ["up", "down", "left", "right"],
                    "description": "Scroll direction."
                },
                "by": {
                    "type": "string",
                    "enum": ["line", "page"],
                    "description": "Scroll granularity when pixels is omitted (`line` = 80px/notch, `page` = 560px/page). Default: line."
                },
                "amount": {
                    "type": "integer",
                    "minimum": AMOUNT_MIN,
                    "maximum": AMOUNT_MAX,
                    "description": "Wheel notches (80px each for line, 560px each for page) or key repetitions when pixels is omitted. Default 3 (240px)."
                },
                "pixels": {
                    "type": "integer",
                    "minimum": PIXELS_MIN,
                    "maximum": PIXELS_MAX,
                    "description": "Exact continuous scroll distance in logical pixels/points (10..=4000). Overrides by/amount when set (e.g. 300 or 600)."
                },
                "window_id": { "type": "integer", "description": "Target window ID. Recommended on every window scroll; auto-targets the window's main scroll view when x/y and element_token are omitted." },
                "element_token": cua_driver_core::tool_schema::element_token_schema(),
                "match_label": {
                    "type": "string",
                    "description": "Live semantic AX target label inside (pid, window_id) to scroll at (or reveal first if off-viewport)."
                },
                "match_role": {
                    "type": "string",
                    "description": "Optional live semantic AX role filter paired with match_label or standalone when unique in (pid, window_id)."
                },
                "x": { "type": "number", "description": "Window-local screenshot X (get_window_state PNG). With y, wheel-scrolls at that point; needs window_id." },
                "y": { "type": "number", "description": "Window-local screenshot Y." },
                "x_norm": {
                    "type": "number",
                    "minimum": 0.0,
                    "maximum": 1000.0,
                    "description": "Normalized X coordinate in [0, 1000] across the target screenshot width (alternative to pixel x; requires y_norm)."
                },
                "y_norm": {
                    "type": "number",
                    "minimum": 0.0,
                    "maximum": 1000.0,
                    "description": "Normalized Y coordinate in [0, 1000] across the target screenshot height (alternative to pixel y; requires x_norm)."
                },
                "mode": {
                    "type": "string",
                    "enum": ["wheel", "key"],
                    "default": "wheel",
                    "description": "Default \"wheel\" dispatches a smooth continuous pixel wheel gesture. Pass \"key\" only to send PageDown/PageUp/arrow keystrokes."
                },
                "scope": { "type": "string", "enum": ["window", "desktop"], "default": "window", "description": "\"desktop\" with x,y (or x_norm,y_norm) and no pid/window_id uses get_desktop_state coordinates." },
                "delivery_mode": cua_driver_core::tool_schema::delivery_mode_schema_with("Default \"background\": no fronting or focus steal. \"foreground\": briefly front the window, act, restore the prior app; last resort when background did not land."),
                "capture_after": super::click::settle::capture_after_schema()
            },
            "additionalProperties": false
        }),
        read_only: false,
        destructive: false,
        idempotent: false,
        open_world: true,
    })
}

#[async_trait]
impl Tool for ScrollTool {
    fn def(&self) -> &ToolDef {
        def()
    }

    async fn invoke(&self, mut args: Value) -> ToolResult {
        use cua_driver_core::tool_args::ArgsExt;

        if let Err(refusal) = resolve_normalized_scroll_args(&self.state, &mut args) {
            return refusal;
        }

        if args.opt_str("scope").as_deref() == Some("desktop")
            && args.get("pid").is_none()
            && args.get("window_id").is_none()
        {
            let input = match parse_typed_projection::<ScrollInput>("scroll", &args) {
                Ok(input) => input,
                Err(result) => return result,
            };
            let (Some(x), Some(y)) = (input.x, input.y) else {
                return ToolResult::error(
                    "scroll with scope=\"desktop\" and no pid/window_id requires x and y (or x_norm and y_norm).".to_string(),
                )
                .with_structured(serde_json::json!({ "code": "invalid_arguments" }));
            };
            let direction = input.direction.as_str();
            let by = input.by.unwrap_or(ScrollBy::Line).as_str();
            let amount = clamp_amount(input.amount.unwrap_or(3));
            let (delta_y, delta_x, ticks, total_px) =
                compute_scroll_deltas(direction, by, amount, input.pixels);
            let (x, y) = super::desktop_screenshot_point(x, y);
            if let Some(refusal) =
                super::desktop_pointer_guard::check("scroll", &args, vec![(x, y)]).await
            {
                return refusal;
            }
            let result = tokio::task::spawn_blocking(move || {
                crate::input::mouse::scroll_wheel_desktop(x, y, delta_y, delta_x, ticks)
            })
            .await;
            let out = match result {
                Ok(Ok(())) => ToolResult::text(format!(
                    "Scrolled desktop {direction} {total_px}px at ({x:.1}, {y:.1})."
                ))
                .with_structured(serde_json::json!({
                    "scope": "desktop",
                    "path": "hid",
                    "effect": "unverifiable"
                })),
                Ok(Err(error)) => ToolResult::error(format!("desktop scroll failed: {error}")),
                Err(error) => ToolResult::error(format!("desktop scroll task failed: {error}")),
            };
            return super::click::settle::maybe_append_capture_after(&self.state, &args, out).await;
        }

        let pid = match super::target_pid(&self.state, &args) {
            Ok(v) => v,
            Err(e) => return e,
        };
        let delivery_mode = super::DeliveryMode::parse(args.opt_str("delivery_mode").as_deref());
        let electron_background =
            !delivery_mode.is_foreground() && crate::browser::ElectronJs::is_electron(pid);
        let direction = match args.require_str("direction") {
            Ok(v) => v,
            Err(e) => return e,
        };
        let mode = args.str_or("mode", "wheel");
        if !matches!(mode.as_str(), "wheel" | "key") {
            return ToolResult::error(format!(
                "scroll: unknown mode \"{mode}\" - expected \"wheel\" or \"key\"."
            ))
            .with_structured(serde_json::json!({ "code": "invalid_arguments" }));
        }
        let by = args.str_or("by", "line");
        let amount = clamp_amount(args.u64_or("amount", 3));
        let pixels_opt = args.opt_u64("pixels");

        let match_label = args
            .opt_str("match_label")
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let match_role = args
            .opt_str("match_role")
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let has_semantic_selector = match_label.is_some() || match_role.is_some();

        let window_id_arg = args.opt_u64("window_id");
        let resolved = match self.state.snapshots.resolve(pid, &args) {
            Ok(r) => r,
            Err(e) => return e,
        };
        let (_, window_id, mut pre_focus_guard) = resolved.into_parts(window_id_arg);
        if has_semantic_selector
            && (pre_focus_guard.is_some()
                || args.get("x").is_some_and(|v| !v.is_null())
                || args.get("y").is_some_and(|v| !v.is_null()))
        {
            return ToolResult::error(
                "scroll: combine match_label/match_role with pid and window_id only, not element_token or x/y.",
            )
            .with_structured(serde_json::json!({ "code": "invalid_arguments" }));
        }
        let mut window_id = match super::native_window_id(window_id) {
            Ok(window_id) => window_id,
            Err(error) => return error,
        };
        // If `window_id` was still None (for instance an internal caller bypassed
        // `PidOnlyWindowTargetGuard`), resolve a single unambiguous on-screen window.
        if window_id.is_none() {
            window_id = resolve_single_onscreen_window(pid);
        }

        if has_semantic_selector {
            let Some(wid) = window_id else {
                return ToolResult::error(
                    "scroll with match_label/match_role requires window_id (or a single unambiguous window for pid).",
                )
                .with_structured(serde_json::json!({ "code": "window_id_required" }));
            };
            let ml = match_label.clone();
            let mr = match_role.clone();
            let sem_res = tokio::task::spawn_blocking(move || {
                super::semantic_target::resolve_and_scroll_semantic_target(
                    pid,
                    wid,
                    ml.as_deref(),
                    mr.as_deref(),
                )
            })
            .await;
            match sem_res {
                Ok(Ok(found)) => {
                    pre_focus_guard = Some(found.element);
                }
                Ok(Err(err)) => {
                    let code = match &err {
                        super::semantic_target::SemanticResolveError::Ambiguous { .. } => {
                            "ambiguous_element_target"
                        }
                        super::semantic_target::SemanticResolveError::NotFound { .. } => {
                            "element_not_found"
                        }
                        super::semantic_target::SemanticResolveError::WindowUnresolved(_) => {
                            "window_id_not_found"
                        }
                        super::semantic_target::SemanticResolveError::EmptySelector => {
                            "invalid_arguments"
                        }
                    };
                    return ToolResult::error(format!("scroll semantic selector failed: {err}"))
                        .with_structured(serde_json::json!({
                            "code": code,
                            "effect": "refused",
                            "pid": pid,
                            "window_id": wid,
                        }));
                }
                Err(err) => {
                    return ToolResult::error(format!(
                        "scroll semantic selector task failed: {err}"
                    ));
                }
            }
        }

        let pre_focus_ptr: Option<usize> = pre_focus_guard.as_ref().map(|g| g.as_ptr());
        let cursor_key = super::cursor_tools::resolve_cursor_key(&args);
        let mut _mutation_lease: Option<super::BackgroundMutationLease> = None;

        // AppKit exposes vertical scroll-bar buttons beneath the text area's
        // AXScrollArea parent. Pressing those controls is a true
        // background-safe scroll: no activation, z-order change, or cursor move.
        if mode != "key" && pixels_opt.is_none() && matches!(direction.as_str(), "up" | "down") {
            if let (Some(element_guard), Some(wid)) = (pre_focus_guard.clone(), window_id) {
                if !delivery_mode.is_foreground() {
                    if let Some(lease) = _mutation_lease.as_ref() {
                        if let Err(refusal_result) = lease
                            .gate_again(
                                wid,
                                pre_focus_ptr,
                                cua_driver_core::background_input::BackgroundAction::AxSemantic,
                            )
                            .await
                        {
                            return refusal_result;
                        }
                    } else {
                        match super::gate_background_window_action(
                            pid,
                            wid,
                            pre_focus_ptr,
                            cua_driver_core::background_input::BackgroundAction::AxSemantic,
                        )
                        .await
                        {
                            Ok(lease) => _mutation_lease = Some(lease),
                            Err(refusal_result) => return refusal_result,
                        }
                    }
                }
                let direction_for_ax = direction.clone();
                let by_for_ax = by.clone();
                let foreground = delivery_mode.is_foreground();
                let ax_result = tokio::task::spawn_blocking(
                    move || -> anyhow::Result<(bool, bool, Option<(f64, f64)>, Option<[f64; 4]>)> {
                        let center = unsafe {
                            element_screen_center(element_guard.as_ptr() as AXUIElementRef)
                        };
                        let rect = unsafe {
                            element_screen_rect(element_guard.as_ptr() as AXUIElementRef)
                        };
                        if foreground {
                            let mut delivered = false;
                            let fronted = crate::input::skylight::with_foreground_assist(
                                pid as libc::pid_t,
                                wid,
                                || {
                                    delivered = unsafe {
                                        scroll_native_text_area(
                                            element_guard.as_ptr() as AXUIElementRef,
                                            &direction_for_ax,
                                            &by_for_ax,
                                            amount,
                                        )
                                    };
                                    std::thread::sleep(std::time::Duration::from_millis(100));
                                    Ok(())
                                },
                            )?;
                            Ok((delivered, fronted, center, rect))
                        } else {
                            Ok((
                                unsafe {
                                    scroll_native_text_area(
                                        element_guard.as_ptr() as AXUIElementRef,
                                        &direction_for_ax,
                                        &by_for_ax,
                                        amount,
                                    )
                                },
                                false,
                                center,
                                rect,
                            ))
                        }
                    },
                )
                .await;
                match ax_result {
                    Ok(Ok((true, fronted, center, rect))) => {
                        if let Some((cx, cy)) = center {
                            crate::cursor::overlay::send_command(
                                cursor_key.clone(),
                                cursor_overlay::OverlayCommand::PinAbove(wid as u64),
                            );
                            crate::cursor::overlay::animate_cursor_to_target(
                                cursor_key.clone(),
                                cx,
                                cy,
                                rect,
                            )
                            .await;
                            self.state
                                .cursor_registry
                                .update_position(&cursor_key, cx, cy);
                        }
                        let out = ToolResult::text(format!(
                            "Scrolled native macOS control {direction} by {by} x {amount} through AX."
                        ))
                        .with_structured(serde_json::json!({
                            "path": if fronted { "ax_fg" } else { "ax" },
                            "verified": false,
                            "effect": "unverifiable"
                        }));
                        return super::click::settle::maybe_append_capture_after(
                            &self.state,
                            &args,
                            out,
                        )
                        .await;
                    }
                    Ok(Ok((false, _, _, _))) => {}
                    Ok(Err(error)) => {
                        return ToolResult::error(format!("Native AX scroll failed: {error}"));
                    }
                    Err(error) => {
                        return ToolResult::error(format!("Native AX scroll task failed: {error}"));
                    }
                }
            }
        }

        let x_arg = args
            .opt_f64("x")
            .or_else(|| args.opt_i64("x").map(|v| v as f64));
        let y_arg = args
            .opt_f64("y")
            .or_else(|| args.opt_i64("y").map(|v| v as f64));

        let (delta_y, delta_x, wheel_ticks, total_px) =
            compute_scroll_deltas(&direction, &by, amount, pixels_opt);

        // Resolve a screen-space wheel target unless `mode == "key"` was explicitly requested.
        let wheel_target: Option<WheelTarget> = if mode == "key" {
            None
        } else if let Some(element_ptr) = pre_focus_ptr {
            let semantic_gate = if !delivery_mode.is_foreground() {
                if let Some(wid) = window_id {
                    if let Some(lease) = _mutation_lease.as_ref() {
                        lease
                            .gate_again(
                                wid,
                                Some(element_ptr),
                                cua_driver_core::background_input::BackgroundAction::AxSemantic,
                            )
                            .await
                    } else {
                        match super::gate_background_window_action(
                            pid,
                            wid,
                            Some(element_ptr),
                            cua_driver_core::background_input::BackgroundAction::AxSemantic,
                        )
                        .await
                        {
                            Ok(lease) => {
                                _mutation_lease = Some(lease);
                                Ok(())
                            }
                            Err(refusal) => Err(refusal),
                        }
                    }
                } else {
                    Ok(())
                }
            } else {
                Ok(())
            };
            let wid = window_id;
            let target_guard = pre_focus_guard.clone();
            let target_task = tokio::task::spawn_blocking(move || {
                let _target_guard = target_guard;
                semantic_gate?;
                unsafe {
                    crate::ax::bindings::perform_action(
                        element_ptr as AXUIElementRef,
                        "AXScrollToVisible",
                    );
                }
                std::thread::sleep(std::time::Duration::from_millis(40));
                let center = unsafe { element_screen_center(element_ptr as AXUIElementRef) };
                let rect = unsafe { element_screen_rect(element_ptr as AXUIElementRef) };
                Ok(center.map(|(cx, cy)| {
                    let win_local = wid
                        .and_then(crate::windows::window_bounds_by_id)
                        .map(|b| (cx - b.x, cy - b.y));
                    WheelTarget {
                        screen_x: cx,
                        screen_y: cy,
                        win_local,
                        wid,
                        rect,
                    }
                }))
            });
            match target_task.await {
                Ok(Ok(target)) => target,
                Ok(Err(refusal)) => return refusal,
                Err(_) => None,
            }
        } else if let (Some(mut cx), Some(mut cy)) = (x_arg, y_arg) {
            if window_id.is_none() {
                return ToolResult::error(
                    "window_id is required when scrolling by window-local x,y pixels.".to_string(),
                );
            }
            let ratio = match super::screenshot_scale(&self.state, &args, pid, window_id) {
                Ok(ratio) => ratio,
                Err(refusal) => return refusal,
            };
            cx *= ratio;
            cy *= ratio;
            let Some(wid) = window_id else {
                return ToolResult::error(
                    "window_id is required when scrolling by window-local x,y pixels.".to_string(),
                );
            };
            match super::px_frame::resolve_or_refuse(wid).await {
                Ok(frame) => {
                    let (sx, sy, lx, ly) = frame.to_screen(cx, cy);
                    Some(WheelTarget {
                        screen_x: sx,
                        screen_y: sy,
                        win_local: Some((lx, ly)),
                        wid: Some(wid),
                        rect: None,
                    })
                }
                Err(refusal) => return refusal,
            }
        } else if let Some(wid) = window_id {
            // Auto-resolve a WheelTarget on `wid` when no explicit target was supplied:
            // 1st choice: session's agent cursor if already inside `wid`.
            // 2nd choice: center of the largest visible `AXScrollArea` in `wid`.
            // 3rd choice: center of `wid`.
            let session_cursor_pos = self
                .state
                .cursor_registry
                .get(&cursor_key)
                .and_then(|s| s.position)
                .map(|p| (p.x, p.y));
            tokio::task::spawn_blocking(move || {
                resolve_auto_wheel_target(pid, wid, session_cursor_pos)
            })
            .await
            .ok()
            .flatten()
        } else {
            None
        };

        if electron_background && mode != "key" {
            let out = electron_reveal_scroll(
                pid,
                window_id,
                wheel_target
                    .as_ref()
                    .map(|target| (target.screen_x, target.screen_y)),
                &direction,
                f64::from(total_px),
                pre_focus_ptr,
                &mut _mutation_lease,
            )
            .await;
            return super::click::settle::maybe_append_capture_after(&self.state, &args, out).await;
        }

        if let Some(target) = wheel_target {
            let noop_session = super::click::noop_guard::session_bucket(&args);
            let (cell_x, cell_y) = target
                .win_local
                .unwrap_or((target.screen_x, target.screen_y));
            let noop_cell = format!(
                "{}:{}",
                super::click::noop_guard::target_cell_from_pixels(
                    Some(pid),
                    target.wid,
                    cell_x,
                    cell_y
                ),
                direction
            );
            if let Some(refusal) = super::click::noop_guard::check_circuit_breaker(
                &noop_session,
                "scroll",
                &noop_cell,
                Some(pid),
                target.wid,
                pre_focus_ptr,
                Some((target.screen_x, target.screen_y)),
            ) {
                return refusal;
            }
            if !delivery_mode.is_foreground() {
                if let Some(wid) = target.wid {
                    if let (Some((lx, ly)), Some(bounds)) =
                        (target.win_local, crate::windows::window_bounds_by_id(wid))
                    {
                        if lx < 0.0 || ly < 0.0 || lx > bounds.width || ly > bounds.height {
                            return ToolResult::error(format!(
                                "scroll: window-local point ({lx:.1}, {ly:.1}) pt lies outside \
                                 window {wid}'s {:.0}x{:.0} pt frame; background delivery \
                                 refused",
                                bounds.width, bounds.height
                            ));
                        }
                    }
                    if let Some(lease) = _mutation_lease.as_ref() {
                        if let Err(refusal_result) = lease
                            .gate_again(
                                wid,
                                pre_focus_ptr,
                                cua_driver_core::background_input::BackgroundAction::WindowPointer,
                            )
                            .await
                        {
                            return refusal_result;
                        }
                    } else {
                        match super::gate_background_window_action(
                            pid,
                            wid,
                            pre_focus_ptr,
                            cua_driver_core::background_input::BackgroundAction::WindowPointer,
                        )
                        .await
                        {
                            Ok(lease) => _mutation_lease = Some(lease),
                            Err(refusal_result) => return refusal_result,
                        }
                    }
                }
            }
            if let Some(wid) = target.wid {
                crate::cursor::overlay::send_command(
                    cursor_key.clone(),
                    cursor_overlay::OverlayCommand::PinAbove(wid as u64),
                );
            }
            crate::cursor::overlay::animate_cursor_to_target(
                cursor_key.clone(),
                target.screen_x,
                target.screen_y,
                target.rect,
            )
            .await;
            self.state.cursor_registry.update_position(
                &cursor_key,
                target.screen_x,
                target.screen_y,
            );

            let prior_front = apps::frontmost_pid();
            let snapshot = WindowChangeDetector::snapshot(prior_front);

            let WheelTarget {
                screen_x,
                screen_y,
                win_local,
                wid,
                ..
            } = target;
            let fg = delivery_mode.is_foreground() && wid.is_some();
            let dir_for_readback = direction.clone();
            let result = focus_guard::with_focus_suppressed(
                Some(pid),
                prior_front,
                "scroll.CGScrollWheel",
                || async move {
                    tokio::task::spawn_blocking(
                        move || -> anyhow::Result<(ScrollReadbackOutcome, bool)> {
                            let before = wid.and_then(|w| {
                                sample_scroll_container_state(
                                    pid,
                                    w,
                                    (screen_x, screen_y),
                                    &dir_for_readback,
                                )
                            });
                            let before_hash =
                                wid.and_then(super::click::settle::sample_window_luma_hash);
                            let do_it = move || -> anyhow::Result<()> {
                                if !fg {
                                    if let Some(w) = wid {
                                        let _ =
                                            crate::input::focus_enforcer::enforce_background_focus(
                                                pid, w,
                                            );
                                        if let Some(b) = crate::windows::window_bounds_by_id(w) {
                                            return crate::input::mouse::scroll_pixel_background(
                                                pid,
                                                w,
                                                screen_x,
                                                screen_y,
                                                (b.x, b.y, b.width, b.height),
                                                delta_y,
                                                delta_x,
                                                wheel_ticks,
                                            );
                                        }
                                    }
                                }
                                crate::input::mouse::scroll_wheel_at_xy(
                                    pid,
                                    screen_x,
                                    screen_y,
                                    win_local,
                                    wid,
                                    delta_y,
                                    delta_x,
                                    wheel_ticks,
                                )
                            };
                            match (fg, wid) {
                                (true, Some(w)) => {
                                    crate::input::skylight::with_foreground_assist(
                                        pid as libc::pid_t,
                                        w,
                                        do_it,
                                    )?;
                                }
                                _ => do_it()?,
                            }
                            if let Some(w) = wid {
                                std::thread::sleep(std::time::Duration::from_millis(
                                    POST_SCROLL_SETTLE_MS,
                                ));
                                let after = sample_scroll_container_state(
                                    pid,
                                    w,
                                    (screen_x, screen_y),
                                    &dir_for_readback,
                                );
                                let outcome =
                                    classify_scroll_readback(&dir_for_readback, before, after);
                                let hash_changed = match before_hash {
                                    Some(bh) => super::click::settle::sample_window_luma_hash(w)
                                        .is_some_and(|ah| ah != bh),
                                    None => false,
                                };
                                Ok((outcome, hash_changed))
                            } else {
                                Ok((ScrollReadbackOutcome::Unavailable, false))
                            }
                        },
                    )
                    .await
                },
            )
            .await;

            let changes = super::finish_window_observation(snapshot).await;
            let mode_label = if fg {
                " (delivery_mode:foreground)"
            } else {
                ""
            };
            let (coord_x, coord_y) = win_local.unwrap_or((screen_x, screen_y));
            let out = match result {
                Ok(Ok((readback, hash_changed))) => {
                    let scroll_moved =
                        matches!(readback, ScrollReadbackOutcome::Moved { .. }) || hash_changed;
                    let zero_delta = !scroll_moved
                        && matches!(
                            readback,
                            ScrollReadbackOutcome::UnchangedAtBoundary { .. }
                                | ScrollReadbackOutcome::Unchanged { .. }
                        );
                    super::click::noop_guard::record_outcome(
                        &noop_session,
                        "scroll",
                        &noop_cell,
                        zero_delta,
                        "scroll position and window pixel hash unchanged",
                    );
                    let path_name = if fg { "cgevent_fg" } else { "cgevent" };
                    let (msg, structured) = match readback {
                        ScrollReadbackOutcome::Moved { detail } => {
                            let msg = format!(
                                "Scrolled {direction} {total_px}px at ({coord_x:.0}, {coord_y:.0}){mode_label} - {detail}.{}",
                                changes.result_suffix()
                            );
                            let structured = serde_json::json!({
                                "path": path_name,
                                "verified": true,
                                "effect": "confirmed",
                                "evidence": [
                                    { "kind": "accessibility_readback", "detail": detail }
                                ]
                            });
                            (msg, structured)
                        }
                        ScrollReadbackOutcome::UnchangedAtBoundary { detail } => {
                            let msg = format!(
                                "Scrolled {direction} {total_px}px at ({coord_x:.0}, {coord_y:.0}){mode_label} - {detail}.{}",
                                changes.result_suffix()
                            );
                            let structured = serde_json::json!({
                                "path": path_name,
                                "verified": false,
                                "effect": "suspected_noop",
                                "hint": "Scroll container is already at its boundary in this direction; stop scrolling or reverse direction."
                            });
                            (msg, structured)
                        }
                        ScrollReadbackOutcome::Unchanged { detail } => {
                            let msg = format!(
                                "Scrolled {direction} {total_px}px at ({coord_x:.0}, {coord_y:.0}){mode_label} - {detail}.{}",
                                changes.result_suffix()
                            );
                            let structured = serde_json::json!({
                                "path": path_name,
                                "verified": false,
                                "effect": "suspected_noop",
                                "hint": "Scroll position did not move; pass x/y or match_label inside the target scroll pane, or retry with delivery_mode:\"foreground\" if the window ignored background wheel events."
                            });
                            (msg, structured)
                        }
                        ScrollReadbackOutcome::Unavailable => {
                            let msg = format!(
                                "Scrolled {direction} {total_px}px at ({coord_x:.0}, {coord_y:.0}){mode_label} (continuous pixel wheel dispatched; confirm via get_window_state).{}",
                                changes.result_suffix()
                            );
                            let structured = serde_json::json!({
                                "path": path_name,
                                "verified": false,
                                "effect": "unverifiable"
                            });
                            (msg, structured)
                        }
                    };
                    ToolResult::text(msg).with_structured(structured)
                }
                Ok(Err(e)) => ToolResult::error(format!("Wheel scroll failed: {e}")),
                Err(e) => ToolResult::error(format!("Task error: {e}")),
            };
            return super::click::settle::maybe_append_capture_after(&self.state, &args, out).await;
        }

        let key = match (by.as_str(), direction.as_str()) {
            ("page", "down") | (_, "down") if by == "page" => "pagedown",
            ("page", "up") | (_, "up") if by == "page" => "pageup",
            ("line", "down") | (_, "down") => "down",
            ("line", "up") | (_, "up") => "up",
            (_, "left") => "left",
            (_, "right") => "right",
            _ => "down",
        };
        let key = key.to_owned();

        if !delivery_mode.is_foreground() {
            if let Some(wid) = window_id {
                if let Some(lease) = _mutation_lease.as_ref() {
                    if let Err(refusal_result) = lease
                        .gate_again(
                            wid,
                            pre_focus_ptr,
                            cua_driver_core::background_input::BackgroundAction::GenericKey,
                        )
                        .await
                    {
                        return refusal_result;
                    }
                } else {
                    match super::gate_background_window_action(
                        pid,
                        wid,
                        pre_focus_ptr,
                        cua_driver_core::background_input::BackgroundAction::GenericKey,
                    )
                    .await
                    {
                        Ok(lease) => _mutation_lease = Some(lease),
                        Err(refusal_result) => return refusal_result,
                    }
                }
            }
        }

        let prior_front = apps::frontmost_pid();
        let snapshot = WindowChangeDetector::snapshot(prior_front);

        let result = focus_guard::with_focus_suppressed(
            Some(pid),
            prior_front,
            "scroll.CGEvent",
            || async move {
                if let Some(guard) = pre_focus_guard {
                    let _ = tokio::task::spawn_blocking(move || {
                        crate::input::ax_actions::focus_element(guard.as_ptr())
                    })
                    .await;
                    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
                }

                tokio::task::spawn_blocking(move || {
                    for _ in 0..amount {
                        crate::input::keyboard::press_key(pid, &key, &[])?;
                        std::thread::sleep(std::time::Duration::from_millis(50));
                    }
                    Ok::<(), anyhow::Error>(())
                })
                .await
            },
        )
        .await;

        let changes = super::finish_window_observation(snapshot).await;

        let out = match result {
            Ok(Ok(())) => ToolResult::text(format!(
                "Sent {direction} scroll by {by} x {amount} via keystroke \
                 (background; not driver-verified - confirm via screenshot).{}",
                changes.result_suffix()
            ))
            .with_structured(serde_json::json!({ "path": "key_events", "verified": false })),
            Ok(Err(e)) => ToolResult::error(format!("Scroll failed: {e}")),
            Err(e) => ToolResult::error(format!("Task error: {e}")),
        };
        super::click::settle::maybe_append_capture_after(&self.state, &args, out).await
    }
}

fn resolve_single_onscreen_window(pid: i32) -> Option<u32> {
    let mut visible: Vec<_> = crate::windows::visible_windows()
        .into_iter()
        .filter(|w| {
            w.pid == pid && w.is_on_screen && w.bounds.width >= 2.0 && w.bounds.height >= 2.0
        })
        .collect();
    if visible.len() == 1 {
        Some(visible.remove(0).window_id)
    } else {
        None
    }
}

fn resolve_auto_wheel_target(
    pid: i32,
    wid: u32,
    session_cursor_pos: Option<(f64, f64)>,
) -> Option<WheelTarget> {
    let bounds = crate::windows::window_bounds_by_id(wid)?;
    if bounds.width < 2.0 || bounds.height < 2.0 {
        return None;
    }
    let scroll_areas = unsafe { collect_window_scroll_area_rects(pid, wid) };
    let (sx, sy, rect) = choose_auto_wheel_point(&bounds, session_cursor_pos, &scroll_areas);
    Some(WheelTarget {
        screen_x: sx,
        screen_y: sy,
        win_local: Some((sx - bounds.x, sy - bounds.y)),
        wid: Some(wid),
        rect,
    })
}

unsafe fn find_ax_window(pid: i32, wid: u32) -> Option<AXUIElementRef> {
    let app = AXUIElementCreateApplication(pid);
    if app.is_null() {
        return None;
    }
    let _ = AXUIElementSetMessagingTimeout(app, FAST_AX_TIMEOUT_SECS);
    let windows = copy_ax_windows_including(app, pid, wid);
    let mut matched: Option<AXUIElementRef> = None;
    for win in windows {
        if matched.is_none() && ax_get_window_id(win) == Some(wid) {
            matched = Some(win);
        } else {
            CFRelease(win as CFTypeRef);
        }
    }
    CFRelease(app as CFTypeRef);
    if let Some(w) = matched {
        let _ = AXUIElementSetMessagingTimeout(w, FAST_AX_TIMEOUT_SECS);
    }
    matched
}

unsafe fn collect_window_scroll_area_rects(pid: i32, wid: u32) -> Vec<[f64; 4]> {
    let Some(win) = find_ax_window(pid, wid) else {
        return Vec::new();
    };
    let mut rects = Vec::new();
    let mut visited = 0usize;
    collect_scroll_areas_recursive(win, 0, &mut visited, &mut rects);
    CFRelease(win as CFTypeRef);
    rects
}

unsafe fn collect_scroll_areas_recursive(
    element: AXUIElementRef,
    depth: usize,
    visited: &mut usize,
    out: &mut Vec<[f64; 4]>,
) {
    if depth > 18 || *visited >= 600 {
        return;
    }
    *visited += 1;
    let _ = AXUIElementSetMessagingTimeout(element, FAST_AX_TIMEOUT_SECS);
    let role = copy_string_attr(element, "AXRole");
    if matches!(role.as_deref(), Some("AXScrollArea" | "AXWebArea")) {
        if let Some(rect) = element_screen_rect(element) {
            if rect[2] >= 24.0 && rect[3] >= 24.0 {
                out.push(rect);
            }
        }
    }
    for child in copy_children(element) {
        collect_scroll_areas_recursive(child, depth + 1, visited, out);
        CFRelease(child as CFTypeRef);
    }
}

fn sample_scroll_container_state(
    pid: i32,
    wid: u32,
    point: (f64, f64),
    direction: &str,
) -> Option<ScrollReadbackSample> {
    let vertical = matches!(direction, "up" | "down");
    unsafe {
        let scroll_area = find_scroll_area_at_point_or_window(pid, wid, point)?;
        let _ = AXUIElementSetMessagingTimeout(scroll_area, FAST_AX_TIMEOUT_SECS);
        let bar_attr = if vertical {
            "AXVerticalScrollBar"
        } else {
            "AXHorizontalScrollBar"
        };
        let mut bar_value = copy_element_attr(scroll_area, bar_attr).and_then(|bar| {
            let _ = AXUIElementSetMessagingTimeout(bar, FAST_AX_TIMEOUT_SECS);
            let val = copy_number_attr(bar, "AXValue");
            CFRelease(bar as CFTypeRef);
            val
        });

        let area_rect = element_screen_rect(scroll_area);
        let mut first_child_pos: Option<f64> = None;
        let mut last_child_pos: Option<f64> = None;

        let children = copy_children(scroll_area);
        for child in children {
            let _ = AXUIElementSetMessagingTimeout(child, FAST_AX_TIMEOUT_SECS);
            let role = copy_string_attr(child, "AXRole").unwrap_or_default();
            if role == "AXScrollBar" {
                if bar_value.is_none() {
                    let orient = copy_string_attr(child, "AXOrientation").unwrap_or_default();
                    let matches_axis = (vertical && orient.contains("Vertical"))
                        || (!vertical && orient.contains("Horizontal"));
                    if matches_axis {
                        bar_value = copy_number_attr(child, "AXValue");
                    }
                }
            } else {
                sample_content_child_positions(
                    child,
                    area_rect,
                    vertical,
                    0,
                    &mut first_child_pos,
                    &mut last_child_pos,
                );
            }
            CFRelease(child as CFTypeRef);
        }

        CFRelease(scroll_area as CFTypeRef);
        if bar_value.is_none() && first_child_pos.is_none() && last_child_pos.is_none() {
            None
        } else {
            Some(ScrollReadbackSample {
                bar_value,
                first_child_pos,
                last_child_pos,
            })
        }
    }
}

unsafe fn sample_content_child_positions(
    element: AXUIElementRef,
    area_rect: Option<[f64; 4]>,
    vertical: bool,
    depth: usize,
    first_pos: &mut Option<f64>,
    last_pos: &mut Option<f64>,
) {
    if depth > 4 {
        return;
    }
    let _ = AXUIElementSetMessagingTimeout(element, FAST_AX_TIMEOUT_SECS);
    let children = copy_children(element);
    if !children.is_empty() && depth < 3 {
        let mut recorded_from_children = false;
        for (idx, sub) in children.iter().copied().enumerate() {
            if idx < 24 {
                let before = (*first_pos, *last_pos);
                sample_content_child_positions(
                    sub,
                    area_rect,
                    vertical,
                    depth + 1,
                    first_pos,
                    last_pos,
                );
                if (*first_pos, *last_pos) != before {
                    recorded_from_children = true;
                }
            }
            CFRelease(sub as CFTypeRef);
        }
        if recorded_from_children {
            return;
        }
    } else {
        for sub in children {
            CFRelease(sub as CFTypeRef);
        }
    }

    let Some(rect) = element_screen_rect(element) else {
        return;
    };
    if rect[2] < 2.0 || rect[3] < 2.0 {
        return;
    }
    if let Some(vp) = area_rect {
        if intersect_rect(rect, vp).is_none() {
            return;
        }
    }
    let pos = if vertical { rect[1] } else { rect[0] };
    if first_pos.is_none() {
        *first_pos = Some(pos);
    }
    *last_pos = Some(pos);
}

unsafe fn find_scroll_area_at_point_or_window(
    pid: i32,
    wid: u32,
    point: (f64, f64),
) -> Option<AXUIElementRef> {
    if let Some(hit) = element_at_screen_position(pid, point.0, point.1) {
        let mut current = hit;
        for _ in 0..32 {
            let _ = AXUIElementSetMessagingTimeout(current, FAST_AX_TIMEOUT_SECS);
            let role = copy_string_attr(current, "AXRole");
            if matches!(role.as_deref(), Some("AXScrollArea" | "AXWebArea")) {
                return Some(current);
            }
            let next = copy_element_attr(current, "AXParent");
            CFRelease(current as CFTypeRef);
            match next {
                Some(parent) => current = parent,
                None => break,
            }
        }
    }

    let win = find_ax_window(pid, wid)?;
    let mut best: Option<(AXUIElementRef, f64)> = None;
    let mut visited = 0usize;
    find_scroll_area_containing_point(win, point, 0, &mut visited, &mut best);
    CFRelease(win as CFTypeRef);
    best.map(|(el, _)| el)
}

unsafe fn find_scroll_area_containing_point(
    element: AXUIElementRef,
    point: (f64, f64),
    depth: usize,
    visited: &mut usize,
    best: &mut Option<(AXUIElementRef, f64)>,
) {
    if depth > 16 || *visited >= 400 {
        return;
    }
    *visited += 1;
    let _ = AXUIElementSetMessagingTimeout(element, FAST_AX_TIMEOUT_SECS);
    let role = copy_string_attr(element, "AXRole");
    if matches!(role.as_deref(), Some("AXScrollArea" | "AXWebArea")) {
        if let Some(r) = element_screen_rect(element) {
            let contains = point.0 >= r[0]
                && point.0 <= r[0] + r[2]
                && point.1 >= r[1]
                && point.1 <= r[1] + r[3];
            let area = r[2] * r[3];
            if contains && r[2] >= 24.0 && r[3] >= 24.0 {
                // Innermost scroll area containing `point` wins (smallest area >= 24x24).
                let replace = best.as_ref().is_none_or(|(_, best_area)| area < *best_area);
                if replace {
                    if let Some((old, _)) = best.take() {
                        CFRelease(old as CFTypeRef);
                    }
                    CFRetain(element as CFTypeRef);
                    *best = Some((element, area));
                }
            }
        }
    }
    for child in copy_children(element) {
        find_scroll_area_containing_point(child, point, depth + 1, visited, best);
        CFRelease(child as CFTypeRef);
    }
}

/// Background scroll for Electron/Chromium windows, which drop background
/// wheel events: reveal the content just past the edge of the scroll
/// container under `point` (the window's center when there is no target)
/// through accessibility. Refuses as before when no container moves.
async fn electron_reveal_scroll(
    pid: i32,
    window_id: Option<u32>,
    point: Option<(f64, f64)>,
    direction: &str,
    distance: f64,
    pre_focus_ptr: Option<usize>,
    lease: &mut Option<super::BackgroundMutationLease>,
) -> ToolResult {
    let unavailable = || {
        cua_driver_core::delivery::background_unavailable_result(
            ELECTRON_BACKGROUND_SCROLL_UNAVAILABLE,
            "background_unavailable",
            "Electron/Chromium windows drop background wheel events and keystrokes on macOS",
            serde_json::json!({ "effect": "refused" }),
        )
    };
    let window = window_id.and_then(crate::windows::window_bounds_by_id);
    let Some(point) = point.or_else(|| {
        window
            .as_ref()
            .map(|b| (b.x + b.width / 2.0, b.y + b.height / 2.0))
    }) else {
        return unavailable();
    };
    if let Some(wid) = window_id {
        let gate = match lease.as_ref() {
            Some(lease) => {
                lease
                    .gate_again(
                        wid,
                        pre_focus_ptr,
                        cua_driver_core::background_input::BackgroundAction::AxSemantic,
                    )
                    .await
            }
            None => super::gate_background_window_action(
                pid,
                wid,
                pre_focus_ptr,
                cua_driver_core::background_input::BackgroundAction::AxSemantic,
            )
            .await
            .map(|granted| *lease = Some(granted)),
        };
        if let Err(refusal) = gate {
            return refusal;
        }
    }
    let window_rect = window.map(|b| [b.x, b.y, b.width, b.height]);
    let direction_owned = direction.to_owned();
    let outcome = tokio::task::spawn_blocking(move || unsafe {
        crate::ax::reveal_scroll::reveal_scroll(pid, point, window_rect, &direction_owned, distance)
    })
    .await;
    match outcome {
        Ok(Some(outcome)) => ToolResult::text(format!(
            "Scrolled {direction} about {:.0} pt in the background through accessibility \
             (revealed the content just past the {}'s edge; this Electron/Chromium window drops \
             background wheel events).",
            outcome.moved, outcome.container_role
        ))
        .with_structured(serde_json::json!({
            "path": "ax",
            "verified": false,
            "effect": "unverifiable",
        })),
        _ => unavailable(),
    }
}

unsafe fn scroll_native_text_area(
    element: AXUIElementRef,
    direction: &str,
    by: &str,
    amount: usize,
) -> bool {
    if copy_string_attr(element, "AXRole").as_deref() != Some("AXTextArea") {
        return false;
    }
    let Some(scroll_area) = copy_element_attr(element, "AXParent") else {
        return false;
    };
    if copy_string_attr(scroll_area, "AXRole").as_deref() != Some("AXScrollArea") {
        CFRelease(scroll_area as CFTypeRef);
        return false;
    }
    let mut buttons = Vec::new();
    collect_ax_buttons(scroll_area, 0, &mut buttons);
    CFRelease(scroll_area as CFTypeRef);
    if buttons.is_empty() {
        return false;
    }

    let reverse = direction == "up";
    let base = if by == "page" && buttons.len() >= 4 {
        2
    } else {
        0
    };
    let index = base + usize::from(reverse);
    let mut delivered = false;
    if let Some(target) = buttons.get(index).copied() {
        for _ in 0..amount.max(1) {
            if perform_action(target, "AXPress") != kAXErrorSuccess {
                break;
            }
            delivered = true;
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
    }
    for button in buttons {
        CFRelease(button as CFTypeRef);
    }
    delivered
}

unsafe fn collect_ax_buttons(
    element: AXUIElementRef,
    depth: usize,
    buttons: &mut Vec<AXUIElementRef>,
) {
    if depth >= 4 || buttons.len() >= 4 {
        return;
    }
    for child in copy_children(element) {
        if buttons.len() >= 4 {
            CFRelease(child as CFTypeRef);
        } else if copy_string_attr(child, "AXRole").as_deref() == Some("AXButton") {
            buttons.push(child);
        } else {
            collect_ax_buttons(child, depth + 1, buttons);
            CFRelease(child as CFTypeRef);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amount_and_pixels_are_clamped_to_advertised_ranges() {
        let amount = &def().input_schema["properties"]["amount"];
        assert_eq!(amount["minimum"], serde_json::json!(AMOUNT_MIN));
        assert_eq!(amount["maximum"], serde_json::json!(AMOUNT_MAX));
        assert_eq!(clamp_amount(1100), AMOUNT_MAX as usize);
        assert_eq!(clamp_amount(0), AMOUNT_MIN as usize);
        assert_eq!(clamp_amount(3), 3);

        let pixels = &def().input_schema["properties"]["pixels"];
        assert_eq!(pixels["minimum"], serde_json::json!(PIXELS_MIN));
        assert_eq!(pixels["maximum"], serde_json::json!(PIXELS_MAX));
        assert_eq!(clamp_pixels(2), PIXELS_MIN as i32);
        assert_eq!(clamp_pixels(99999), PIXELS_MAX as i32);
        assert_eq!(clamp_pixels(320), 320);
    }

    #[test]
    fn default_and_pixel_distances_compute_expected_wheel_deltas() {
        // Default line scroll: amount=3 -> 240px (80px per notch)
        assert_eq!(
            compute_scroll_deltas("down", "line", 3, None),
            (-80, 0, 3, 240)
        );
        // Page scroll: amount=1 -> 560px
        assert_eq!(
            compute_scroll_deltas("up", "page", 1, None),
            (560, 0, 1, 560)
        );
        // Explicit pixels override by/amount
        assert_eq!(
            compute_scroll_deltas("down", "line", 3, Some(340)),
            (-340, 0, 1, 340)
        );
        assert_eq!(
            compute_scroll_deltas("right", "line", 2, Some(200)),
            (0, -200, 1, 200)
        );
    }

    #[test]
    fn auto_wheel_target_prefers_cursor_then_largest_scroll_area_then_window_center() {
        let bounds = WindowBounds {
            x: 100.0,
            y: 200.0,
            width: 800.0,
            height: 600.0,
        };
        let sidebar = [100.0, 240.0, 220.0, 560.0];
        let main_pane = [320.0, 240.0, 580.0, 560.0];

        // 1st choice: session cursor inside window bounds wins.
        let (x1, y1, r1) =
            choose_auto_wheel_point(&bounds, Some((210.0, 420.0)), &[sidebar, main_pane]);
        assert_eq!((x1, y1), (210.0, 420.0));
        assert!(r1.is_none());

        // Cursor outside window falls back to 2nd choice: largest AXScrollArea (`main_pane`).
        let (x2, y2, r2) =
            choose_auto_wheel_point(&bounds, Some((50.0, 50.0)), &[sidebar, main_pane]);
        assert_eq!((x2, y2), (610.0, 520.0));
        assert_eq!(r2, Some(main_pane));

        // No cursor and no scroll area falls back to 3rd choice: window center.
        let (x3, y3, r3) = choose_auto_wheel_point(&bounds, None, &[]);
        assert_eq!((x3, y3), (500.0, 500.0));
        assert!(r3.is_none());
    }

    #[test]
    fn scroll_readback_detects_movement_and_end_of_scroll_container() {
        let before = Some(ScrollReadbackSample {
            bar_value: Some(0.0),
            first_child_pos: Some(240.0),
            last_child_pos: Some(720.0),
        });
        let moved = Some(ScrollReadbackSample {
            bar_value: Some(0.38),
            first_child_pos: Some(0.0),
            last_child_pos: Some(480.0),
        });
        assert_eq!(
            classify_scroll_readback("down", before, moved),
            ScrollReadbackOutcome::Moved {
                detail: "Observed scroll position 0.00 -> 0.38".to_owned(),
            }
        );

        let at_bottom = Some(ScrollReadbackSample {
            bar_value: Some(1.0),
            first_child_pos: Some(120.0),
            last_child_pos: Some(640.0),
        });
        assert_eq!(
            classify_scroll_readback("down", at_bottom, at_bottom),
            ScrollReadbackOutcome::UnchangedAtBoundary {
                detail: "Reached end of scroll container (position unchanged at 1.00)".to_owned(),
            }
        );

        // Lazy SwiftUI list without scrollbar value still confirms via child shift.
        let child_before = Some(ScrollReadbackSample {
            bar_value: None,
            first_child_pos: Some(280.0),
            last_child_pos: Some(760.0),
        });
        let child_after = Some(ScrollReadbackSample {
            bar_value: None,
            first_child_pos: Some(60.0),
            last_child_pos: Some(540.0),
        });
        assert_eq!(
            classify_scroll_readback("down", child_before, child_after),
            ScrollReadbackOutcome::Moved {
                detail: "Observed content shift 220pt".to_owned(),
            }
        );
    }

    #[test]
    fn normalized_scroll_coordinates_resolve_and_reject_conflicts() {
        let state = ToolState::new(false, false, None);
        state
            .window_screenshot_dims
            .lock()
            .unwrap()
            .insert((42, 7), (800, 600));

        let mut args = serde_json::json!({
            "pid": 42,
            "window_id": 7,
            "direction": "down",
            "x_norm": 500,
            "y_norm": 250
        });
        resolve_normalized_scroll_args(&state, &mut args).unwrap();
        assert_eq!(args["x"], serde_json::json!(400.0));
        assert_eq!(args["y"], serde_json::json!(150.0));
        assert!(args.get("x_norm").is_none());
        assert!(args.get("y_norm").is_none());

        let mut conflict = serde_json::json!({
            "pid": 42,
            "window_id": 7,
            "direction": "down",
            "x": 100,
            "y": 100,
            "x_norm": 500,
            "y_norm": 500
        });
        assert!(resolve_normalized_scroll_args(&state, &mut conflict).is_err());
    }
}
