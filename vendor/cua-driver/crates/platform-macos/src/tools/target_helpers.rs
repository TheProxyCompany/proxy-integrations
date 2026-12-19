//! Shared coordinate normalization (`x_norm`/`y_norm`, `from_x_norm`..`to_y_norm`),
//! live semantic `{ match_label, match_role }` target resolution, and overhanging
//! transient popup window checks across macOS action tools.

use core_foundation::base::{CFEqual, CFRelease, CFTypeRef};
use cua_driver_core::protocol::ToolResult;
use serde_json::Value;

use crate::ax::bindings::{
    ax_get_window_id, copy_element_attr, copy_string_attr, AXUIElementCreateApplication,
    AXUIElementRef, AXUIElementSetMessagingTimeout,
};
use crate::ax::snapshot::RetainedElement;

use super::ToolState;

pub fn norm_to_pixel(norm: f64, dim: f64) -> f64 {
    ((norm / 1000.0) * dim).min((dim - 1.0).max(0.0))
}

fn validate_norm_pair(
    tool: &str,
    nx_val: &Value,
    ny_val: &Value,
    x_key: &str,
    y_key: &str,
) -> Result<(f64, f64), ToolResult> {
    let (Some(nx), Some(ny)) = (nx_val.as_f64(), ny_val.as_f64()) else {
        return Err(ToolResult::error(format!(
            "{tool}: {x_key} and {y_key} must be finite numbers in [0, 1000]."
        ))
        .with_structured(serde_json::json!({ "code": "invalid_arguments" })));
    };
    if !nx.is_finite()
        || !ny.is_finite()
        || !(0.0..=1000.0).contains(&nx)
        || !(0.0..=1000.0).contains(&ny)
    {
        return Err(ToolResult::error(format!(
            "{tool}: {x_key} and {y_key} must be finite numbers in [0, 1000]."
        ))
        .with_structured(serde_json::json!({ "code": "invalid_arguments" })));
    }
    Ok((nx, ny))
}

pub fn resolve_target_screenshot_dims(
    tool: &str,
    state: &ToolState,
    args: &mut Value,
) -> Result<(f64, f64), ToolResult> {
    use cua_driver_core::tool_args::ArgsExt;

    let has_pid = args.get("pid").is_some_and(|v| !v.is_null());
    let has_window_id = args.get("window_id").is_some_and(|v| !v.is_null());
    let dims = if let Some(cid) = args.opt_str("capture_id") {
        state
            .capture_bindings
            .encoded_dimensions(&cid)
            .map(|(w, h)| (f64::from(w), f64::from(h)))
    } else if !has_pid && !has_window_id {
        if args.str_or("scope", "window") != "desktop" {
            Some((1000.0, 1000.0))
        } else {
            state
                .desktop_screenshot_dims
                .lock()
                .unwrap()
                .map(|(w, h)| (f64::from(w), f64::from(h)))
                .or_else(|| {
                    crate::tools::get_screen_size::main_screen_size()
                        .map(|(w, h, _)| (w as f64, h as f64))
                })
        }
    } else {
        crate::tools::default_window_for_pid(args);
        let pid = crate::tools::target_pid(state, args)?;
        let wid = args
            .opt_u64("window_id")
            .and_then(|w| u32::try_from(w).ok());
        if let Some(wid) = wid {
            state
                .window_screenshot_dims
                .lock()
                .unwrap()
                .get(&(pid, wid))
                .copied()
                .map(|(w, h)| (f64::from(w), f64::from(h)))
                .or_else(|| {
                    crate::windows::window_bounds_by_id(wid)
                        .filter(|b| b.width > 0.0 && b.height > 0.0)
                        .map(|b| (b.width.round().max(1.0), b.height.round().max(1.0)))
                })
        } else {
            crate::tools::get_screen_size::main_screen_size().map(|(w, h, _)| (w as f64, h as f64))
        }
    };

    dims.filter(|(w, h)| *w > 0.0 && *h > 0.0).ok_or_else(|| {
        ToolResult::error(format!(
            "{tool}: unable to resolve screenshot dimensions for normalized coordinates; call get_window_state or get_desktop_state first."
        ))
        .with_structured(serde_json::json!({ "code": "invalid_arguments" }))
    })
}

/// Resolve `x_norm` and `y_norm` into `x` and `y` on `args`, removing the normalized keys.
pub fn resolve_normalized_xy_args(
    tool: &str,
    state: &ToolState,
    args: &mut Value,
) -> Result<(), ToolResult> {
    use cua_driver_core::tool_args::ArgsExt;

    let (raw_x_norm, raw_y_norm) = match args.as_object_mut() {
        Some(obj) => (
            obj.remove("x_norm").filter(|v| !v.is_null()),
            obj.remove("y_norm").filter(|v| !v.is_null()),
        ),
        None => return Ok(()),
    };
    let (nx_val, ny_val) = match (raw_x_norm, raw_y_norm) {
        (None, None) => return Ok(()),
        (Some(nx), Some(ny)) => (nx, ny),
        _ => {
            return Err(ToolResult::error(format!(
                "{tool}: x_norm and y_norm must be provided together."
            ))
            .with_structured(serde_json::json!({ "code": "invalid_arguments" })));
        }
    };
    if args.get("x").is_some_and(|v| !v.is_null()) || args.get("y").is_some_and(|v| !v.is_null()) {
        return Err(ToolResult::error(format!(
            "{tool}: pass either pixel (x, y) or normalized (x_norm, y_norm), not both."
        ))
        .with_structured(serde_json::json!({ "code": "invalid_arguments" })));
    }
    if args.get("element_token").is_some_and(|v| !v.is_null())
        || args.get("match_label").is_some_and(|v| !v.is_null())
        || args.get("match_role").is_some_and(|v| !v.is_null())
    {
        return Err(ToolResult::error(format!(
            "{tool}: pass either element_token / match_label / match_role or normalized (x_norm, y_norm), not both."
        ))
        .with_structured(serde_json::json!({ "code": "invalid_arguments" })));
    }
    if args.bool_or("from_zoom", false) {
        return Err(ToolResult::error(format!(
            "{tool}: x_norm and y_norm are not supported with from_zoom; pass zoom pixel (x, y)."
        ))
        .with_structured(serde_json::json!({ "code": "invalid_arguments" })));
    }

    let (nx, ny) = validate_norm_pair(tool, &nx_val, &ny_val, "x_norm", "y_norm")?;
    let (dim_w, dim_h) = resolve_target_screenshot_dims(tool, state, args)?;
    let mapped_x = norm_to_pixel(nx, dim_w);
    let mapped_y = norm_to_pixel(ny, dim_h);
    if let Some(obj) = args.as_object_mut() {
        obj.insert("x".to_string(), serde_json::json!(mapped_x));
        obj.insert("y".to_string(), serde_json::json!(mapped_y));
    }
    Ok(())
}

/// Resolve `from_x_norm`/`from_y_norm` and/or `to_x_norm`/`to_y_norm` into `from_x`/`from_y`
/// and `to_x`/`to_y` on `drag` arguments.
pub fn resolve_normalized_drag_args(state: &ToolState, args: &mut Value) -> Result<(), ToolResult> {
    use cua_driver_core::tool_args::ArgsExt;

    let (fxn, fyn, txn, tyn) = match args.as_object_mut() {
        Some(obj) => (
            obj.remove("from_x_norm").filter(|v| !v.is_null()),
            obj.remove("from_y_norm").filter(|v| !v.is_null()),
            obj.remove("to_x_norm").filter(|v| !v.is_null()),
            obj.remove("to_y_norm").filter(|v| !v.is_null()),
        ),
        None => return Ok(()),
    };
    if fxn.is_none() && fyn.is_none() && txn.is_none() && tyn.is_none() {
        return Ok(());
    }
    if args.bool_or("from_zoom", false) {
        return Err(ToolResult::error(
            "drag: normalized coordinates are not supported with from_zoom; pass zoom pixels.",
        )
        .with_structured(serde_json::json!({ "code": "invalid_arguments" })));
    }

    let from_pair = match (fxn, fyn) {
        (None, None) => None,
        (Some(nx), Some(ny)) => {
            if args.get("from_x").is_some_and(|v| !v.is_null())
                || args.get("from_y").is_some_and(|v| !v.is_null())
            {
                return Err(ToolResult::error(
                    "drag: pass either (from_x, from_y) or (from_x_norm, from_y_norm), not both.",
                )
                .with_structured(serde_json::json!({ "code": "invalid_arguments" })));
            }
            if args.get("match_label").is_some_and(|v| !v.is_null())
                || args.get("match_role").is_some_and(|v| !v.is_null())
            {
                return Err(ToolResult::error(
                    "drag: pass either match_label/match_role or from_x_norm/from_y_norm for the start point, not both.",
                )
                .with_structured(serde_json::json!({ "code": "invalid_arguments" })));
            }
            Some(validate_norm_pair(
                "drag",
                &nx,
                &ny,
                "from_x_norm",
                "from_y_norm",
            )?)
        }
        _ => {
            return Err(ToolResult::error(
                "drag: from_x_norm and from_y_norm must be provided together.",
            )
            .with_structured(serde_json::json!({ "code": "invalid_arguments" })));
        }
    };

    let to_pair = match (txn, tyn) {
        (None, None) => None,
        (Some(nx), Some(ny)) => {
            if args.get("to_x").is_some_and(|v| !v.is_null())
                || args.get("to_y").is_some_and(|v| !v.is_null())
            {
                return Err(ToolResult::error(
                    "drag: pass either (to_x, to_y) or (to_x_norm, to_y_norm), not both.",
                )
                .with_structured(serde_json::json!({ "code": "invalid_arguments" })));
            }
            Some(validate_norm_pair(
                "drag",
                &nx,
                &ny,
                "to_x_norm",
                "to_y_norm",
            )?)
        }
        _ => {
            return Err(ToolResult::error(
                "drag: to_x_norm and to_y_norm must be provided together.",
            )
            .with_structured(serde_json::json!({ "code": "invalid_arguments" })));
        }
    };

    let (dim_w, dim_h) = resolve_target_screenshot_dims("drag", state, args)?;
    if let Some(obj) = args.as_object_mut() {
        if let Some((fx, fy)) = from_pair {
            obj.insert("from_x".into(), serde_json::json!(norm_to_pixel(fx, dim_w)));
            obj.insert("from_y".into(), serde_json::json!(norm_to_pixel(fy, dim_h)));
        }
        if let Some((tx, ty)) = to_pair {
            obj.insert("to_x".into(), serde_json::json!(norm_to_pixel(tx, dim_w)));
            obj.insert("to_y".into(), serde_json::json!(norm_to_pixel(ty, dim_h)));
        }
    }
    Ok(())
}

/// Extract optional `{ match_label, match_role }` from `args`.
pub fn extract_semantic_selector(args: &Value) -> (Option<String>, Option<String>, bool) {
    use cua_driver_core::tool_args::ArgsExt;
    let match_label = args
        .opt_str("match_label")
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let match_role = args
        .opt_str("match_role")
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let has = match_label.is_some() || match_role.is_some();
    (match_label, match_role, has)
}

/// Resolve live `{ match_label, match_role }` inside `(pid, window_id)` to `(element_index, RetainedElement, scrolled)`.
pub async fn resolve_semantic_element(
    tool: &str,
    pid: i32,
    window_id: Option<u32>,
    match_label: Option<String>,
    match_role: Option<String>,
) -> Result<(usize, RetainedElement, bool), ToolResult> {
    let wid = window_id
        .or_else(|| resolve_single_window_for_pid(pid))
        .ok_or_else(|| {
            ToolResult::error(format!(
                "{tool} with match_label/match_role requires window_id (or a single unambiguous window for pid)."
            ))
            .with_structured(serde_json::json!({ "code": "window_id_required" }))
        })?;
    let sem_res = tokio::task::spawn_blocking(move || {
        crate::tools::semantic_target::resolve_and_scroll_semantic_target(
            pid,
            wid,
            match_label.as_deref(),
            match_role.as_deref(),
        )
    })
    .await;
    match sem_res {
        Ok(Ok(found)) => Ok((
            found.element_index,
            found.element,
            found.scrolled_to_visible,
        )),
        Ok(Err(err)) => {
            let code = match &err {
                crate::tools::semantic_target::SemanticResolveError::Ambiguous { .. } => {
                    "ambiguous_element_target"
                }
                crate::tools::semantic_target::SemanticResolveError::NotFound { .. } => {
                    "element_not_found"
                }
                crate::tools::semantic_target::SemanticResolveError::WindowUnresolved(_) => {
                    "window_id_not_found"
                }
                crate::tools::semantic_target::SemanticResolveError::EmptySelector => {
                    "invalid_arguments"
                }
            };
            Err(
                ToolResult::error(format!("{tool} semantic selector failed: {err}"))
                    .with_structured(serde_json::json!({
                        "code": code,
                        "effect": "refused",
                        "pid": pid,
                        "window_id": wid,
                    })),
            )
        }
        Err(err) => Err(ToolResult::error(format!(
            "{tool} semantic selector task failed: {err}"
        ))),
    }
}

pub fn resolve_single_window_for_pid(pid: i32) -> Option<u32> {
    crate::ax::bindings::focused_window_id_of_pid(pid).or_else(|| {
        let mut visible: Vec<_> = crate::windows::visible_windows()
            .into_iter()
            .filter(|w| {
                w.pid == pid && w.is_on_screen && w.bounds.width >= 2.0 && w.bounds.height >= 2.0
            })
            .collect();
        (visible.len() == 1).then(|| visible.remove(0).window_id)
    })
}

/// Resolve an element's center into native window capture pixels `(native_x, native_y)`
/// together with the verified [`crate::tools::px_frame::WindowPxFrame`] for `wid`.
pub async fn element_window_native_xy(
    tool: &str,
    wid: u32,
    element: RetainedElement,
) -> Result<((f64, f64), crate::tools::px_frame::WindowPxFrame), ToolResult> {
    let center = tokio::task::spawn_blocking(move || unsafe {
        crate::ax::bindings::element_screen_center(element.as_ptr() as AXUIElementRef)
    })
    .await
    .ok()
    .flatten()
    .ok_or_else(|| {
        ToolResult::error(format!(
            "{tool}: matched AX element has no resolvable on-screen center."
        ))
        .with_structured(serde_json::json!({ "code": "element_not_found" }))
    })?;
    let frame = crate::tools::px_frame::resolve_or_refuse(wid).await?;
    let native_x = (center.0 - frame.bounds.x) * frame.scale;
    let native_y = (center.1 - frame.bounds.y) * frame.scale;
    Ok(((native_x, native_y), frame))
}

/// Resolve an element's center into window-local screenshot pixels `(x, y)` for `(pid, wid)`.
pub async fn element_window_screenshot_xy(
    tool: &str,
    state: &ToolState,
    args: &Value,
    pid: i32,
    wid: u32,
    element: RetainedElement,
) -> Result<(f64, f64), ToolResult> {
    let ((native_x, native_y), _) = element_window_native_xy(tool, wid, element).await?;
    let ratio = crate::tools::screenshot_scale(state, args, pid, Some(wid)).unwrap_or(1.0);
    let shot_x = if ratio > 0.0 {
        native_x / ratio
    } else {
        native_x
    };
    let shot_y = if ratio > 0.0 {
        native_y / ratio
    } else {
        native_y
    };
    Ok((shot_x, shot_y))
}

/// True when `(screen_x, screen_y)` lies inside any live transient child/popup
/// window (`layer > base_layer` within `POPUP_PROXIMITY_PT`) owned by `pid` for `wid`.
pub fn screen_point_in_owned_transient_popup(
    pid: i32,
    wid: u32,
    base_bounds: &crate::windows::WindowBounds,
    screen_x: f64,
    screen_y: f64,
) -> bool {
    let pid_wins = crate::windows::pid_on_screen_windows_any_layer(pid);
    let base_layer = pid_wins
        .iter()
        .find(|w| w.window_id == wid)
        .map(|w| w.layer)
        .unwrap_or(0);
    let children = crate::tools::popup_composite::select_transient_child_windows(
        pid_wins,
        pid,
        wid,
        base_layer,
        base_bounds,
    );
    children.iter().any(|w| {
        screen_x >= w.bounds.x
            && screen_x <= w.bounds.x + w.bounds.width
            && screen_y >= w.bounds.y
            && screen_y <= w.bounds.y + w.bounds.height
    })
}

/// True when `element` belongs either directly to `requested_wid` OR to an owned
/// transient popup (`AXMenu` / `AXMenuItem` / `AXPopover` ascending to `pid`, or a
/// `select_transient_child_windows` popup window for `(pid, requested_wid)`).
///
/// # Safety
/// `element` must be a valid `AXUIElementRef`.
pub unsafe fn px_hit_element_in_window_or_owned_popup(
    pid: i32,
    requested_wid: u32,
    element: AXUIElementRef,
) -> bool {
    let resolved_window = crate::ax::exact_target::element_window_id(element);
    if resolved_window == Some(requested_wid) {
        return true;
    }

    if let Some(other_wid) = resolved_window.filter(|&id| id != requested_wid) {
        if let Some(base_bounds) = crate::windows::window_bounds_by_id(requested_wid) {
            let pid_wins = crate::windows::pid_on_screen_windows_any_layer(pid);
            let base_layer = pid_wins
                .iter()
                .find(|w| w.window_id == requested_wid)
                .map(|w| w.layer)
                .unwrap_or(0);
            let transient = crate::tools::popup_composite::select_transient_child_windows(
                pid_wins,
                pid,
                requested_wid,
                base_layer,
                &base_bounds,
            );
            if transient.iter().any(|w| w.window_id == other_wid) {
                return true;
            }
        }
    }

    let app = AXUIElementCreateApplication(pid);
    if app.is_null() {
        return false;
    }
    let _ = AXUIElementSetMessagingTimeout(app, 0.25);

    let mut current = element;
    let mut owned = false;
    let mut saw_popup_role = false;
    let mut proven_owner = false;
    for _ in 0..40 {
        let role = copy_string_attr(current, "AXRole");
        if matches!(role.as_deref(), Some("AXMenu" | "AXMenuItem" | "AXPopover")) {
            saw_popup_role = true;
        }
        if saw_popup_role {
            if CFEqual(current as CFTypeRef, app as CFTypeRef) != 0 {
                proven_owner = true;
                break;
            }
            if matches!(role.as_deref(), Some("AXWindow" | "AXSheet"))
                && ax_get_window_id(current) == Some(requested_wid)
            {
                proven_owner = true;
                break;
            }
        }
        if matches!(role.as_deref(), Some("AXApplication") | None) {
            break;
        }
        let parent = copy_element_attr(current, "AXParent");
        if owned {
            CFRelease(current as CFTypeRef);
        }
        match parent {
            Some(parent) => {
                current = parent;
                owned = true;
            }
            None => {
                owned = false;
                if saw_popup_role && resolved_window.is_none() {
                    proven_owner = true;
                }
                break;
            }
        }
    }
    if owned {
        CFRelease(current as CFTypeRef);
    }
    CFRelease(app as CFTypeRef);
    proven_owner
}
