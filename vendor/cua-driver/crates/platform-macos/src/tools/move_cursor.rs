use async_trait::async_trait;
use cua_driver_contract::MoveCursorInput;
use cua_driver_core::{
    protocol::ToolResult,
    tool::{Tool, ToolDef},
    tool_args::parse_typed_projection,
};
use serde_json::Value;
use std::sync::Arc;

use super::ToolState;

pub struct MoveCursorTool {
    state: Arc<ToolState>,
}

impl MoveCursorTool {
    pub fn new(state: Arc<ToolState>) -> Self {
        Self { state }
    }
}

static DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

fn def() -> &'static ToolDef {
    DEF.get_or_init(|| ToolDef {
        name: "move_cursor".into(),
        description: "Move a cursor to (x, y). With target {kind: \"window\", pid, window_id}, \
            x/y are window screenshot pixels (as for click) and only the agent cursor moves \
            there; in a background app it also hovers through a route that leaves the real \
            pointer alone where one exists (AXShowAlternateUI on the element under the point, \
            or an Electron page) and says so. Without a target, moves only the agent cursor \
            overlay, in screen points. Other macOS hover and tooltips follow the real pointer, \
            so most background apps see no hover; for a web page in Chrome, Edge or Brave use \
            browser_pointer hover instead. With scope=desktop, moves the user's real OS pointer \
            in native get_desktop_state screenshot coordinates; over a window of an app that is \
            not in front it refuses unless delivery_mode is \"foreground\".".into(),
        input_schema: serde_json::json!({
            "type": "object",
            "required": [],
            "properties": {
                "session": { "type": "string", "description": "For multi-call work, prefer a short public session label and repeat it on every call that accepts it. Omit it to use the authenticated transport's implicit lifecycle session." },
                "pid": { "type": "integer", "description": "Target process ID for window-scoped cursor moves." },
                "window_id": { "type": "integer", "description": "Target window ID for window-scoped cursor moves." },
                "element_token": cua_driver_core::tool_schema::element_token_schema(),
                "capture_id": {"type":"string"},
                "match_label": {
                    "type": "string",
                    "description": "Live semantic AX target label inside (pid, window_id)."
                },
                "match_role": {
                    "type": "string",
                    "description": "Optional live semantic AX role filter paired with match_label or standalone when unique."
                },
                "x": { "type": "number", "description": "Destination X. Window target: window screenshot pixels. No target: screen points for the agent cursor overlay. Desktop scope: native get_desktop_state screenshot pixels." },
                "y": { "type": "number", "description": "Destination Y, in the same space as x." },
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
                "scope": { "type": "string", "enum": ["window", "desktop"], "default": "window", "description": "\"window\" (default) moves only the agent cursor overlay; \"desktop\" moves the real OS pointer." },
                "cursor_id": { "type": "string", "description": "Cursor instance to move. Default: 'default'." },
                "delivery_mode": cua_driver_core::tool_schema::delivery_mode_schema_with("Desktop scope only. Default \"background\": refuses, before moving anything, when the point is over a window of an app that is not in front, since that would move the user's pointer. \"foreground\": move the real pointer anyway; only when nobody is using this screen or the user agreed.")
            },
            "additionalProperties": false
        }),
        read_only: false,
        destructive: false,
        idempotent: true,
        open_world: false,
    })
}

#[async_trait]
impl Tool for MoveCursorTool {
    fn def(&self) -> &ToolDef {
        def()
    }

    async fn invoke(&self, mut args: Value) -> ToolResult {
        use cua_driver_core::tool_args::ArgsExt;

        let cursor_id = super::cursor_tools::resolve_cursor_key(&args);
        self.state.cursor_registry.clear_parked_window(&cursor_id);

        if args.get("capture_id").is_some()
            && (!args["pid"].is_number()
                || !args["window_id"].is_number()
                || !args["x"].is_number()
                || !args["y"].is_number()
                || ["element_token", "match_label", "match_role"]
                    .iter()
                    .any(|key| args.get(*key).is_some()))
        {
            return ToolResult::error("A capture-bound move requires window pixel coordinates.");
        }

        if let Err(refusal) = super::click::target_helpers::resolve_normalized_xy_args(
            "move_cursor",
            &self.state,
            &mut args,
        ) {
            return refusal;
        }

        if args.opt_str("scope").as_deref() == Some("desktop") {
            let cursor_id = super::cursor_tools::resolve_cursor_key(&args);
            self.state.cursor_registry.clear_parked_window(&cursor_id);
            let input = match parse_typed_projection::<MoveCursorInput>("move_cursor", &args) {
                Ok(input) => input,
                Err(result) => return result,
            };
            let (Some(x), Some(y)) = (input.x, input.y) else {
                return ToolResult::error(
                    "move_cursor with scope=\"desktop\" requires x and y (or x_norm and y_norm).",
                )
                .with_structured(serde_json::json!({ "code": "invalid_arguments" }));
            };
            let (x, y) = super::desktop_screenshot_point(x, y);
            if let Some(refusal) =
                super::desktop_pointer_guard::check("move_cursor", &args, vec![(x, y)]).await
            {
                return refusal;
            }
            let result =
                tokio::task::spawn_blocking(move || crate::input::mouse::move_cursor_desktop(x, y))
                    .await;
            let note = tokio::task::spawn_blocking(move || inactive_app_under_point(x, y))
                .await
                .ok()
                .flatten()
                .map(|app| inactive_app_note(&app))
                .unwrap_or_default();
            return match result {
                Ok(Ok(())) => {
                    self.state.cursor_registry.update_position(&cursor_id, x, y);
                    ToolResult::text(format!(
                        "Moved the real desktop pointer to ({x:.1}, {y:.1}).{note}"
                    ))
                    .with_structured(serde_json::json!({
                        "scope": "desktop",
                        "x": x,
                        "y": y,
                        "effect": "unverifiable"
                    }))
                }
                Ok(Err(error)) => {
                    ToolResult::error(format!("desktop pointer move failed: {error}"))
                }
                Err(error) => ToolResult::error(format!("desktop pointer task failed: {error}")),
            };
        }
        let (match_label, match_role, has_semantic_selector) =
            super::click::target_helpers::extract_semantic_selector(&args);
        if args.get("element_token").is_some_and(|v| !v.is_null()) || has_semantic_selector {
            let cursor_id = super::cursor_tools::resolve_cursor_key(&args);
            self.state.cursor_registry.clear_parked_window(&cursor_id);
            let pid = match super::target_pid(&self.state, &args) {
                Ok(v) => v,
                Err(e) => return e,
            };
            let wid_arg = args.opt_u64("window_id");
            let resolved = match self.state.snapshots.resolve(pid, &args) {
                Ok(r) => r,
                Err(e) => return e,
            };
            let (_, wid_opt, mut guard) = resolved.into_parts(wid_arg);
            if has_semantic_selector && guard.is_some() {
                return ToolResult::error(
                    "move_cursor: pass either element_token or match_label/match_role, not both.",
                )
                .with_structured(serde_json::json!({ "code": "invalid_arguments" }));
            }
            if args.get("x").is_some_and(|v| !v.is_null())
                || args.get("y").is_some_and(|v| !v.is_null())
            {
                return ToolResult::error(
                    "move_cursor: pass either element_token / match_label / match_role or (x, y), not both.",
                )
                .with_structured(serde_json::json!({ "code": "invalid_arguments" }));
            }
            let mut wid = match super::native_window_id(wid_opt) {
                Ok(w) => w,
                Err(e) => return e,
            };
            if has_semantic_selector {
                match super::click::target_helpers::resolve_semantic_element(
                    "move_cursor",
                    pid,
                    wid,
                    match_label,
                    match_role,
                )
                .await
                {
                    Ok((_, found_guard, _)) => {
                        guard = Some(found_guard);
                        if wid.is_none() {
                            wid = super::click::target_helpers::resolve_single_window_for_pid(pid);
                        }
                    }
                    Err(refusal) => return refusal,
                }
            }
            let (Some(wid), Some(element)) = (wid, guard) else {
                return ToolResult::error(
                    "move_cursor with element_token or match_label/match_role requires a resolvable window_id.",
                )
                .with_structured(serde_json::json!({ "code": "window_id_required" }));
            };
            let ((native_x, native_y), frame) =
                match super::click::target_helpers::element_window_native_xy(
                    "move_cursor",
                    wid,
                    element,
                )
                .await
                {
                    Ok(pt) => pt,
                    Err(refusal) => return refusal,
                };
            let (_, _, local_x, local_y) = frame.to_screen(native_x, native_y);
            return self
                .move_over_window_native(
                    &args,
                    pid,
                    wid,
                    (native_x, native_y),
                    (local_x, local_y),
                    frame,
                )
                .await;
        }
        if args.opt_i64("pid").is_some() && args.opt_u64("window_id").is_none() {
            super::default_window_for_pid(&mut args);
        }
        if let (Some(pid), Some(wid)) = (args.opt_i64("pid"), args.opt_u64("window_id")) {
            return self.move_over_window(&args, pid as i32, wid as u32).await;
        }
        let cursor_id = super::cursor_tools::resolve_cursor_key(&args);
        self.state.cursor_registry.clear_parked_window(&cursor_id);
        if !self.state.cursor_overlay_available {
            return super::cursor_overlay_unavailable();
        }
        let x = match args.require_f64("x") {
            Ok(v) => v,
            Err(e) => return e,
        };
        let y = match args.require_f64("y") {
            Ok(v) => v,
            Err(e) => return e,
        };

        self.state.cursor_registry.update_position(&cursor_id, x, y);
        // Drive the DRAWN cursor via the same path as click's animation. A raw
        // `MoveTo` doesn't reliably bring a brand-new session cursor on-screen;
        // it sits at the off-screen sentinel until a click seeds it, so the
        // visible cursor wouldn't move (the reported position would, but the
        // overlay wouldn't). `animate_cursor_to_paced` seeds the sentinel
        // on-screen then glides in while allowing batched steps to continue.
        crate::cursor::overlay::animate_cursor_to_paced(cursor_id.clone(), x, y).await;
        ToolResult::text(format!(
            "Agent cursor '{cursor_id}' moved to ({x:.1}, {y:.1})."
        ))
    }
}

impl MoveCursorTool {
    async fn move_over_window(&self, args: &Value, pid: i32, wid: u32) -> ToolResult {
        use cua_driver_core::tool_args::ArgsExt;
        let cursor_id = super::cursor_tools::resolve_cursor_key(args);
        self.state.cursor_registry.clear_parked_window(&cursor_id);
        if !self.state.cursor_overlay_available {
            return super::cursor_overlay_unavailable();
        }
        let (x, y) = match (args.require_f64("x"), args.require_f64("y")) {
            (Ok(x), Ok(y)) => (x, y),
            (Err(e), _) | (_, Err(e)) => return e,
        };
        let native = if let Some(id) = args["capture_id"].as_str() {
            self.state
                .capture_bindings
                .admit_window_click(id, args, pid, wid, x, y)
        } else {
            super::screenshot_scale(&self.state, args, pid, Some(wid))
                .map(|ratio| (x * ratio, y * ratio))
        };
        let (native_x, native_y) = match native {
            Ok(point) => point,
            Err(refusal) => return refusal,
        };
        let frame = match super::px_frame::resolve_or_refuse(wid).await {
            Ok(frame) => frame,
            Err(refusal) => return refusal,
        };
        self.move_over_window_native(args, pid, wid, (native_x, native_y), (x, y), frame)
            .await
    }

    async fn move_over_window_native(
        &self,
        args: &Value,
        pid: i32,
        wid: u32,
        (native_x, native_y): (f64, f64),
        (display_x, display_y): (f64, f64),
        frame: super::px_frame::WindowPxFrame,
    ) -> ToolResult {
        let cursor_id = super::cursor_tools::resolve_cursor_key(args);
        self.state.cursor_registry.clear_parked_window(&cursor_id);
        if !self.state.cursor_overlay_available {
            return super::cursor_overlay_unavailable();
        }
        let (screen_x, screen_y, local_x, local_y) = frame.to_screen(native_x, native_y);
        if !frame.contains_or_owned_popup(pid, wid, screen_x, screen_y) {
            return ToolResult::error(format!(
                "move_cursor: window-local point ({local_x:.1}, {local_y:.1}) pt lies outside \
                 window {wid}'s {:.0}×{:.0} pt frame. Re-read coordinates from a fresh \
                 get_window_state screenshot.",
                frame.bounds.width, frame.bounds.height
            ));
        }
        let lease = match super::gate_background_window_action(
            pid,
            wid,
            None,
            cua_driver_core::background_input::BackgroundAction::WindowPointer,
        )
        .await
        {
            Ok(lease) => lease,
            Err(result) => return result,
        };
        crate::cursor::overlay::send_command(
            cursor_id.clone(),
            cursor_overlay::OverlayCommand::PinAbove(wid as u64),
        );
        crate::cursor::overlay::animate_cursor_to(cursor_id.clone(), screen_x, screen_y).await;
        if let Err(refusal) = lease
            .gate_again(
                wid,
                None,
                cua_driver_core::background_input::BackgroundAction::WindowPointer,
            )
            .await
        {
            return refusal;
        }
        if let Err(refusal) = super::px_frame::recheck_grounded_point(screen_x, screen_y).await {
            return refusal;
        }
        let route = match tokio::task::spawn_blocking(move || {
            crate::input::mouse::hover_window(pid, wid, (screen_x, screen_y), (local_x, local_y))
        })
        .await
        {
            Ok(Ok(route)) => route,
            Ok(Err(error)) => return ToolResult::error(error.to_string()),
            Err(error) => return ToolResult::error(format!("Hover task failed: {error}")),
        };
        let parked = match frame.parked(pid, wid, [native_x, native_y]).await {
            Ok(parked) => parked,
            Err(refusal) => return refusal,
        };
        self.state
            .cursor_registry
            .park(&cursor_id, screen_x, screen_y, Some(parked));
        super::click::noop_guard::clear_pixels(args);
        if crate::apps::frontmost_pid() == Some(pid) {
            return ToolResult::text(format!(
                "Agent cursor '{cursor_id}' moved over window {wid} at ({display_x:.0}, {display_y:.0}); the real \
                 pointer did not move."
            ))
            .with_structured(serde_json::json!({
                "scope": "window",
                "hover_post_route": route,
                "window_id": wid,
                "screen_point": [screen_x, screen_y],
                "hover_delivered": false,
                "effect": "unverifiable"
            }));
        }
        // Background app: try the hover routes that leave the real pointer alone.
        let chromium = tokio::task::spawn_blocking(move || {
            super::type_text::is_chromium_identity(
                &crate::apps::bundle_id_for_pid(pid).unwrap_or_default(),
            )
        })
        .await
        .unwrap_or(false);
        let ax = tokio::task::spawn_blocking(move || {
            crate::input::hover::reveal_alternate_ui(pid, wid, screen_x, screen_y)
        })
        .await
        .ok()
        .flatten();
        if let Some(reveal) = ax {
            let label = if reveal.label.is_empty() {
                String::new()
            } else {
                format!(" \"{}\"", reveal.label)
            };
            let revealed = reveal.revealed_new_controls();
            if !revealed && chromium {
                return browser_hover_result(
                    &cursor_id,
                    pid,
                    wid,
                    display_x,
                    display_y,
                    screen_x,
                    screen_y,
                    route,
                );
            }
            let outcome = if revealed {
                format!(
                    "Revealed the hover-only controls of {}{label} through AXShowAlternateUI \
                     ({} new element(s)), without the real pointer, focus or raise. Call \
                     get_window_state to see them; hovering elsewhere hides them again.",
                    reveal.role,
                    reveal.elements_after.saturating_sub(reveal.elements_before)
                )
            } else {
                format!(
                    "Sent AXShowAlternateUI to {}{label}, the background hover route, but no new \
                     control appeared in its accessibility tree, so it may have no hover-only \
                     controls. The real pointer did not move.",
                    reveal.role
                )
            };
            return ToolResult::text(format!(
                "Agent cursor '{cursor_id}' moved over window {wid} at ({display_x:.0}, {display_y:.0}). {outcome}"
            ))
            .with_structured(serde_json::json!({
                "scope": "window",
                "window_id": wid,
                "screen_point": [screen_x, screen_y],
                "hover_delivered": true,
                "hover_route": "ax_alternate_ui",
                "hover_post_route": route,
                "alternate_ui_visible": reveal.visible,
                "new_elements": reveal.elements_after.saturating_sub(reveal.elements_before),
                "effect": if revealed { "confirmed" } else { "unverifiable" }
            }));
        }
        if tokio::task::spawn_blocking(move || crate::browser::ElectronJs::is_electron(pid))
            .await
            .unwrap_or(false)
        {
            let js = crate::input::hover::electron_hover_js(wid, local_x, local_y);
            if let Ok(reply) = crate::browser::ElectronJs::execute_main(&js, pid).await {
                if crate::input::hover::electron_hover_delivered(&reply) {
                    return ToolResult::text(format!(
                        "Agent cursor '{cursor_id}' moved over window {wid} at ({display_x:.0}, {display_y:.0}). \
                         Hovered the Electron page there with webContents.sendInputEvent, without \
                         the real pointer, focus or raise. Hover effects in the page update; \
                         native tooltips do not show."
                    ))
                    .with_structured(serde_json::json!({
                        "scope": "window",
                        "window_id": wid,
                        "screen_point": [screen_x, screen_y],
                        "hover_delivered": true,
                        "hover_route": "electron_input",
                        "hover_post_route": route,
                        "effect": "unverifiable"
                    }));
                }
            }
        }
        if chromium {
            return browser_hover_result(
                &cursor_id,
                pid,
                wid,
                display_x,
                display_y,
                screen_x,
                screen_y,
                route,
            );
        }
        ToolResult::text(format!(
            "Agent cursor '{cursor_id}' moved over window {wid} at ({display_x:.0}, {display_y:.0}); the real \
             pointer did not move. Posted a window hover via {route}; its effect is unverified."
        ))
        .with_structured(serde_json::json!({
            "scope": "window",
            "window_id": wid,
            "screen_point": [screen_x, screen_y],
            "hover_delivered": false,
            "hover_post_route": route,
            "effect": "unverifiable"
        }))
    }
}

fn browser_hover_result(
    cursor_id: &str,
    pid: i32,
    wid: u32,
    x: f64,
    y: f64,
    screen_x: f64,
    screen_y: f64,
    route: &str,
) -> ToolResult {
    ToolResult::text(format!(
        "Agent cursor '{cursor_id}' moved over window {wid} at ({x:.0}, {y:.0}); the real \
         pointer did not move. A {route} hover was posted; page response is unverified. {BROWSER_HOVER_NOTE}"
    ))
    .with_structured(serde_json::json!({
        "scope": "window",
        "window_id": wid,
        "screen_point": [screen_x, screen_y],
        "hover_delivered": false,
        "hover_post_route": route,
        "effect": "unverifiable",
        "next_call": {
            "tool": "get_browser_state",
            "arguments": { "pid": pid, "window_id": wid },
        },
    }))
}

/// The browser route for hover on a background web page.
const BROWSER_HOVER_NOTE: &str = "This is a web browser page: hover it with the browser tools, \
     which reach the page without the user's pointer. Call get_browser_state with this pid and \
     window_id, then browser_pointer with action \"hover\" and the element's ref (or viewport \
     x,y) from that snapshot. If get_browser_state refuses, make the browser_prepare call in its \
     detail.next_call. A desktop-scope move_cursor would move the user's pointer and refuses \
     over a background app.";

/// The app that owns the frontmost ordinary window under a desktop point,
/// when that app is not the active one. The driver's own windows (cursor
/// overlay) are skipped.
fn inactive_app_under_point(x: f64, y: f64) -> Option<String> {
    let own = std::process::id() as i32;
    let under = crate::windows::visible_windows()
        .into_iter()
        .filter(|w| w.layer == 0 && w.is_on_screen && w.pid != own)
        .filter(|w| {
            let b = &w.bounds;
            x >= b.x && x < b.x + b.width && y >= b.y && y < b.y + b.height
        })
        .max_by_key(|w| w.z_index)?;
    (crate::apps::frontmost_pid() != Some(under.pid)).then_some(under.app_name)
}

/// Hover tracking reaches an inactive app, but AppKit shows native tooltips
/// only in the active one (VM check: 3/3 with the app active, 0/3 without).
fn inactive_app_note(app: &str) -> String {
    format!(
        " {app} is not the active app: hover effects update, but native tooltips only \
         appear in the active app. To read a tooltip, bring_to_front its window first, \
         move the pointer onto the control and wait about a second before looking."
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_browser_hover_note_routes_to_the_browser_tools_not_the_desktop() {
        let result = super::browser_hover_result(
            "default", 8601, 659, 344.0, 450.0, 384.0, 490.0, "skylight",
        );
        let value = serde_json::to_value(&result).unwrap();
        let text = value["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("get_browser_state"));
        assert!(text.contains("browser_pointer with action \"hover\""));
        assert!(text.contains("detail.next_call"));
        assert!(!text.contains("scope:\"desktop\""));
        let structured = result.structured_content.unwrap();
        assert_eq!(structured["hover_delivered"], false);
        assert_eq!(structured["hover_post_route"], "skylight");
        assert_eq!(structured["next_call"]["tool"], "get_browser_state");
        assert_eq!(structured["next_call"]["arguments"]["pid"], 8601);
    }

    #[test]
    fn desktop_scope_advertises_the_foreground_opt_in() {
        let def = super::def();
        assert!(def
            .description
            .contains("refuses unless delivery_mode is \"foreground\""));
        assert!(def.description.contains("browser_pointer hover"));
        let mode = &def.input_schema["properties"]["delivery_mode"];
        assert_eq!(
            mode["enum"],
            serde_json::json!(["background", "foreground"])
        );
    }

    #[test]
    fn the_inactive_app_note_names_the_route_to_a_tooltip() {
        let note = super::inactive_app_note("BenchLab");
        assert!(note.starts_with(" BenchLab is not the active app"));
        assert!(note.contains("bring_to_front"));
    }
}
