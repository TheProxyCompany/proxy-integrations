use async_trait::async_trait;
use cua_driver_core::{
    protocol::ToolResult,
    tool::{Tool, ToolDef},
};
use serde_json::Value;
use std::sync::Arc;

use crate::ax::bindings::{
    copy_action_names, copy_string_attr, kAXErrorSuccess, perform_action, AXUIElementRef,
};

use super::ToolState;

pub struct RightClickTool {
    state: Arc<ToolState>,
}

impl RightClickTool {
    pub fn new(state: Arc<ToolState>) -> Self {
        Self { state }
    }
}

static DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

fn def() -> &'static ToolDef {
    DEF.get_or_init(|| ToolDef {
        name: "right_click".into(),
        description:
            "Right-click against a target pid. Two addressing modes:\n\n\
             - `element_token` (from the last `get_window_state` snapshot) - \
               performs `AXShowMenu` on the cached element. Pure AX RPC, works on backgrounded / \
               hidden windows, no cursor move or focus steal. Requires a prior \
               `get_window_state(pid, window_id)` in this turn.\n\n\
             - `x`, `y` - synthesizes `rightMouseDown` / `rightMouseUp` CGEvent pair posted \
               to the pid. Driver converts image-pixel → screen-point internally. \
               `modifier` forces the CGEvent path (AX actions don't propagate modifier keys).\n\n\
             Exactly one of `element_token` or (`x` AND `y`) must be provided. `pid` is \
             required with `x`, `y`; an `element_token` carries its own pid."
            .into(),
        input_schema: serde_json::json!({
            "type": "object",
            "required": [],
            "properties": {
                "session": { "type": "string", "description": "For multi-call work, prefer a short public session label and repeat it on every call that accepts it. Omit it to use the authenticated transport's implicit lifecycle session." },
                "pid": { "type": "integer", "description": "Target process ID. Optional with element_token (the token carries the pid)." },
                "element_token": cua_driver_core::tool_schema::element_token_schema(),
                "match_label": {
                    "type": "string",
                    "description": "Live semantic AX target label inside (pid, window_id)."
                },
                "match_role": {
                    "type": "string",
                    "description": "Optional live semantic AX role filter paired with match_label or standalone when unique."
                },
                "window_id": {
                    "type": "integer",
                    "description": "CGWindowID. Omit when element_token is supplied (the token carries it)."
                },
                "x": {
                    "type": "number",
                    "description": "X in window-local (or desktop) screenshot pixels. Must be provided together with y."
                },
                "y": {
                    "type": "number",
                    "description": "Y in window-local (or desktop) screenshot pixels. Must be provided together with x."
                },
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
                "scope": {
                    "type": "string",
                    "enum": ["window", "desktop"],
                    "default": "window",
                    "description": "Default \"window\". \"desktop\" with no pid/window_id right-clicks at desktop screenshot coordinates."
                },
                "modifier": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Modifier keys held during the right-click: cmd/shift/option/ctrl. Pixel path only."
                },
                "delivery_mode": cua_driver_core::tool_schema::delivery_mode_schema(),
                "capture_id": {"type":"string"},
                "capture_after": super::click::settle::capture_after_schema()
            },
            "additionalProperties": false
        }),
        read_only:   false,
        destructive: true,
        idempotent:  false,
        open_world:  true,
    })
}

#[async_trait]
impl Tool for RightClickTool {
    fn def(&self) -> &ToolDef {
        def()
    }

    async fn invoke(&self, mut args: Value) -> ToolResult {
        use cua_driver_core::tool_args::ArgsExt;

        if args.get("capture_id").is_some() {
            args["button"] = "right".into();
            return super::click::ClickTool::new(self.state.clone())
                .invoke(args)
                .await;
        }

        if let Err(refusal) = super::click::target_helpers::resolve_normalized_xy_args(
            "right_click",
            &self.state,
            &mut args,
        ) {
            return refusal;
        }

        let has_pid = args.get("pid").is_some_and(|v| !v.is_null());
        let has_window_id = args.get("window_id").is_some_and(|v| !v.is_null());
        let has_xy_raw = args.get("x").is_some_and(Value::is_number)
            && args.get("y").is_some_and(Value::is_number);
        if has_xy_raw && !has_pid && !has_window_id {
            let scope = args.str_or("scope", "window");
            if scope != "desktop" {
                return ToolResult::error(
                    "right_click: x,y given with no pid/window_id, but scope is \"window\". \
                     Screen-absolute right-clicks require desktop scope. Pass scope=\"desktop\"."
                        .to_string(),
                )
                .with_structured(serde_json::json!({
                    "code": "desktop_scope_disabled",
                    "scope": scope,
                    "suggestion": "pass scope=\"desktop\"",
                }));
            }
            let mut click_args = args;
            if let Some(map) = click_args.as_object_mut() {
                map.insert("button".into(), serde_json::json!("right"));
            }
            return super::click::ClickTool::new(self.state.clone())
                .invoke(click_args)
                .await;
        }

        let pid = match super::target_pid(&self.state, &args) {
            Ok(v) => v,
            Err(e) => return e,
        };
        let (match_label, match_role, has_semantic_selector) =
            super::click::target_helpers::extract_semantic_selector(&args);
        // delivery_mode: foreground briefly fronts the window before the pixel
        // right-click (the explicit last resort for surfaces that drop
        // background CGEvents), via the same skylight assist click uses. The AX
        // (AXShowMenu) path is background-by-design and untouched.
        let delivery_mode = super::DeliveryMode::parse(args.opt_str("delivery_mode").as_deref());
        let cursor_key = super::cursor_tools::resolve_cursor_key(&args);

        let window_id_arg = args.opt_u64("window_id");
        let resolved = match self.state.snapshots.resolve(pid, &args) {
            Ok(r) => r,
            Err(e) => return e,
        };
        let (mut element_index, window_id, mut element_guard) = resolved.into_parts(window_id_arg);
        if has_semantic_selector
            && (element_guard.is_some()
                || args.get("x").is_some_and(|v| !v.is_null())
                || args.get("y").is_some_and(|v| !v.is_null()))
        {
            return ToolResult::error(
                "right_click: combine match_label/match_role with pid and window_id only, not element_token or x/y.",
            )
            .with_structured(serde_json::json!({ "code": "invalid_arguments" }));
        }
        let mut window_id = match super::native_window_id(window_id) {
            Ok(window_id) => window_id,
            Err(error) => return error,
        };
        if has_semantic_selector {
            match super::click::target_helpers::resolve_semantic_element(
                "right_click",
                pid,
                window_id,
                match_label,
                match_role,
            )
            .await
            {
                Ok((idx, guard, _)) => {
                    element_index = Some(idx);
                    element_guard = Some(guard);
                    if window_id.is_none() {
                        window_id =
                            super::click::target_helpers::resolve_single_window_for_pid(pid);
                    }
                }
                Err(refusal) => return refusal,
            }
        }
        let x = args.opt_f64("x");
        let y = args.opt_f64("y");
        let has_xy = x.is_some() && y.is_some();
        let partial_xy = x.is_some() != y.is_some();
        let modifiers: Vec<String> = args.str_array("modifier");

        if partial_xy {
            return ToolResult::error("Provide both x and y together, not just one.");
        }
        if element_index.is_some() && has_xy {
            return ToolResult::error("Provide either element_token or (x, y), not both.");
        }
        if element_index.is_none() && !has_xy {
            return ToolResult::error(
                "Provide element_token, match_label/match_role, or (x, y) to address the right-click target.",
            );
        }

        // ── AX element path ──────────────────────────────────────────────────
        if let (Some(idx), Some(wid), Some(element_guard)) =
            (element_index, window_id, element_guard)
        {
            let element_ptr = element_guard.as_ptr();

            let _mutation_lease = match super::gate_background_window_action(
                pid,
                wid,
                Some(element_ptr),
                cua_driver_core::background_input::BackgroundAction::AxSemantic,
            )
            .await
            {
                Ok(lease) => lease,
                Err(refusal_result) => return refusal_result,
            };

            let center_guard = element_guard.clone();
            let (center, target_rect) = tokio::task::spawn_blocking(move || unsafe {
                let el = center_guard.as_ptr() as AXUIElementRef;
                (
                    crate::ax::bindings::element_screen_center(el),
                    crate::ax::bindings::element_screen_rect(el),
                )
            })
            .await
            .unwrap_or((None, None));
            if let Some((cx, cy)) = center {
                crate::cursor::overlay::send_command(
                    cursor_key.clone(),
                    cursor_overlay::OverlayCommand::PinAbove(wid as u64),
                );
                crate::cursor::overlay::animate_cursor_to_target(
                    cursor_key.clone(),
                    cx,
                    cy,
                    target_rect,
                )
                .await;
                if let Some(rect) = target_rect {
                    crate::cursor::overlay::send_command(
                        cursor_key.clone(),
                        cursor_overlay::OverlayCommand::ShowFocusRect(Some(rect)),
                    );
                }
                crate::cursor::overlay::send_command(
                    cursor_key.clone(),
                    cursor_overlay::OverlayCommand::ClickPulse { x: cx, y: cy },
                );
                self.state
                    .cursor_registry
                    .update_position(&cursor_key, cx, cy);
                self.state.cursor_registry.note_press(&cursor_key, cx, cy);
            }

            // The context menu steals key focus from the user's app when the
            // target is in the background; the guard hands it back.
            let result = tokio::task::spawn_blocking(move || {
                let _key_focus = crate::key_focus_guard::protect(pid);
                ax_show_menu(element_guard.as_ptr(), idx, pid, wid)
            })
            .await;

            let out = match result {
                Ok(Ok(msg)) => ToolResult::text(msg),
                Ok(Err(e)) => ToolResult::error(format!("Right-click failed: {e}")),
                Err(e) => ToolResult::error(format!("Task error: {e}")),
            };
            return super::click::settle::maybe_append_capture_after(&self.state, &args, out).await;
        }

        // ── Pixel path ───────────────────────────────────────────────────────
        let (mut cx, mut cy) = (x.unwrap(), y.unwrap());
        // Scale back from downscaled-image space to native pixels when needed.
        let ratio = match super::screenshot_scale(&self.state, &args, pid, window_id) {
            Ok(ratio) => ratio,
            Err(refusal) => return refusal,
        };
        cx *= ratio;
        cy *= ratio;

        // Window-local → screen coordinate translation + win-local logical coords
        // for CGEventSetWindowLocation (shared with click.rs via px_frame, which
        // refuses a window with no live frame).
        let (screen_x, screen_y, win_local_x, win_local_y) = if let Some(wid) = window_id {
            match super::px_frame::resolve_or_refuse(wid).await {
                Ok(frame) => {
                    let translated = frame.to_screen(cx, cy);
                    if !delivery_mode.is_foreground()
                        && (translated.2 < 0.0
                            || translated.3 < 0.0
                            || translated.2 > frame.bounds.width
                            || translated.3 > frame.bounds.height)
                    {
                        let bounds_c = frame.bounds.clone();
                        let (sx, sy) = (translated.0, translated.1);
                        let in_popup = tokio::task::spawn_blocking(move || {
                            super::click::target_helpers::screen_point_in_owned_transient_popup(
                                pid, wid, &bounds_c, sx, sy,
                            )
                        })
                        .await
                        .unwrap_or(false);
                        if !in_popup {
                            return ToolResult::error(format!(
                                "right_click: window-local point ({:.1}, {:.1}) pt lies outside \
                                 window {wid}'s {:.0}×{:.0} pt frame; background delivery refused",
                                translated.2, translated.3, frame.bounds.width, frame.bounds.height
                            ));
                        }
                    }
                    translated
                }
                Err(refusal) => return refusal,
            }
        } else {
            (cx, cy, cx, cy)
        };

        let _mutation_lease = if !delivery_mode.is_foreground() {
            if let Some(wid) = window_id {
                match super::gate_background_window_action(
                    pid,
                    wid,
                    None,
                    cua_driver_core::background_input::BackgroundAction::WindowPointer,
                )
                .await
                {
                    Ok(lease) => Some(lease),
                    Err(refusal_result) => return refusal_result,
                }
            } else {
                None
            }
        } else {
            None
        };

        let fg = delivery_mode.is_foreground() && window_id.is_some();
        let route = match super::pixel_route::resolve(pid, fg, window_id, "mouse_right_click").await
        {
            Ok(route) => route,
            Err(refusal) => return refusal,
        };

        // Pin overlay above the target window before animating.
        if let Some(wid) = window_id {
            crate::cursor::overlay::send_command(
                cursor_key.clone(),
                cursor_overlay::OverlayCommand::PinAbove(wid as u64),
            );
        }
        // Animate cursor to the click point; wait for arrival before firing.
        crate::cursor::overlay::animate_cursor_to(cursor_key.clone(), screen_x, screen_y).await;
        crate::cursor::overlay::send_command(
            cursor_key.clone(),
            cursor_overlay::OverlayCommand::ClickPulse {
                x: screen_x,
                y: screen_y,
            },
        );
        self.state
            .cursor_registry
            .update_position(&cursor_key, screen_x, screen_y);
        self.state
            .cursor_registry
            .note_press(&cursor_key, screen_x, screen_y);

        let mod_suffix = if modifiers.is_empty() {
            String::new()
        } else {
            format!(" with {}", modifiers.join("+"))
        };
        let result = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            let _key_focus = (!fg)
                .then(|| crate::key_focus_guard::protect(pid))
                .flatten();
            let do_it = move || -> anyhow::Result<()> {
                let m: Vec<&str> = modifiers.iter().map(String::as_str).collect();
                if route == super::pixel_route::PixelClickRoute::ForegroundHid {
                    // Warp the hardware pointer and post at the HID tap; see
                    // `pixel_route` for the cross-platform foreground contract.
                    return crate::input::mouse::click_at_xy_desktop_with_modifiers(
                        screen_x, screen_y, 1, "right", &m,
                    );
                }
                if let Some(wid) = window_id {
                    crate::input::mouse::right_click_at_xy_with_window_local(
                        pid,
                        screen_x,
                        screen_y,
                        win_local_x,
                        win_local_y,
                        wid,
                        &m,
                    )
                } else {
                    crate::input::mouse::right_click_at_xy(pid, screen_x, screen_y, &m)
                }
            };
            // Foreground rung: front the exact window → HID right-click →
            // restore the prior frontmost. No input is sent unless the exact
            // window is proven focused.
            match (route, window_id) {
                (super::pixel_route::PixelClickRoute::ForegroundHid, Some(wid)) => {
                    crate::input::skylight::with_foreground_hid_activation(
                        pid as libc::pid_t,
                        wid,
                        do_it,
                    )
                }
                _ => do_it(),
            }
        })
        .await;
        let out = match result {
            Ok(Ok(())) => ToolResult::text(format!(
                "Right-clicked{mod_suffix} at ({screen_x:.1}, {screen_y:.1}) ({}).",
                super::pixel_route::delivery_note(route)
            ))
            .with_structured(serde_json::json!({
                "path": super::pixel_route::path_label(route), "verified": false, "effect": "unverifiable"
            })),
            Ok(Err(e)) if route == super::pixel_route::PixelClickRoute::ForegroundHid => {
                super::pixel_route::foreground_unavailable(
                    "Right-click",
                    window_id.unwrap_or_default(),
                    &e.to_string(),
                )
            }
            Ok(Err(e)) => ToolResult::error(format!("Right-click failed: {e}")),
            Err(e) => ToolResult::error(format!("Task error: {e}")),
        };
        super::click::settle::maybe_append_capture_after(&self.state, &args, out).await
    }
}

// ── Blocking AX path ─────────────────────────────────────────────────────────

fn ax_show_menu(element_ptr: usize, idx: usize, pid: i32, wid: u32) -> anyhow::Result<String> {
    let element = element_ptr as AXUIElementRef;

    let role = unsafe { copy_string_attr(element, "AXRole") }.unwrap_or_default();
    let title = unsafe { copy_string_attr(element, "AXTitle") }.unwrap_or_default();

    let advertised = unsafe { copy_action_names(element) };

    // Only attempt the pure-AX AXShowMenu when the element actually advertises
    // it. Plain controls (NSButton, custom NSView click targets, most web
    // nodes) DON'T - calling AXShowMenu on them returns kAXErrorActionUnsupported
    // (-25206), which used to surface as a hard "AXShowMenu failed" error and
    // forced the agent onto raw pixels. Instead, resolve the element's on-screen
    // center and synthesize a REAL pixel right-click there - the same actuation
    // a user performs, delivered to backgrounded windows via the window-local
    // primitive. This makes "right-click element N" land on any element, not
    // just ones with a native context-menu AX action.
    if advertised.iter().any(|a| a == "AXShowMenu") {
        let err = unsafe { perform_action(element, "AXShowMenu") };
        if err == kAXErrorSuccess {
            return Ok(format!(
                "Shown menu for [{idx}] {role} \"{title}\" (AXShowMenu)."
            ));
        }
        // Advertised but the action failed - fall through to the pixel path
        // rather than erroring out.
        tracing::debug!("AXShowMenu returned {err} for [{idx}]; falling back to pixel right-click");
    }

    // Pixel right-click at the element's screen-space center.
    let (cx, cy) =
        unsafe { crate::ax::bindings::element_screen_center(element) }.ok_or_else(|| {
            anyhow::anyhow!(
                "[{idx}] {role} \"{title}\" advertises no AXShowMenu and has no resolvable \
             on-screen center for a pixel right-click. Pass x, y directly."
            )
        })?;
    let (wx, wy) = crate::windows::window_bounds_by_id(wid)
        .map(|b| (cx - b.x, cy - b.y))
        .unwrap_or((cx, cy));
    crate::input::mouse::right_click_at_xy_with_window_local(pid, cx, cy, wx, wy, wid, &[])?;
    Ok(format!(
        "Right-clicked [{idx}] {role} \"{title}\" at element center ({cx:.0}, {cy:.0}) \
         (pixel right-click; element advertises no AXShowMenu)."
    ))
}
