//! MCP tools exposing the full macOS Space lifecycle (`list_spaces`,
//! `create_space`, `move_window_to_space`, `switch_space`, `destroy_space`).

use async_trait::async_trait;
use cua_driver_core::{
    protocol::ToolResult,
    tool::{Tool, ToolDef, ToolRegistry},
    tool_args::ArgsExt,
};
use serde_json::{json, Value};

use crate::spaces::{
    CreateSpaceMode, CreateSpaceOptions, MoveWindowRequest, SpaceError, SpaceManager,
};

pub fn register_space_tools(registry: &mut ToolRegistry) {
    registry.register(Box::new(ListSpacesTool));
    registry.register(Box::new(CreateSpaceTool));
    registry.register(Box::new(MoveWindowToSpaceTool));
    registry.register(Box::new(SwitchSpaceTool));
    registry.register(Box::new(DestroySpaceTool));
}

/// Pulls windows a tool call opened into the caller's session Space. Inert
/// when the call names no pid or the session has no bound Space.
pub(crate) struct NewWindowAdoption(Option<(String, i32, std::collections::HashSet<u32>)>);

impl NewWindowAdoption {
    pub(crate) async fn begin(args: &Value) -> Self {
        let pid = args
            .get("pid")
            .and_then(Value::as_i64)
            .and_then(|pid| i32::try_from(pid).ok());
        let session_key =
            session_key_from_args(args).filter(|key| SpaceManager::session_space(key).is_some());
        let (Some(pid), Some(session_key)) = (pid, session_key) else {
            return Self(None);
        };
        let before = tokio::task::spawn_blocking(move || SpaceManager::pid_window_ids(pid))
            .await
            .unwrap_or_default();
        Self(Some((session_key, pid, before)))
    }

    pub(crate) async fn finish(self, result: ToolResult) -> ToolResult {
        if let (Some((session_key, pid, before)), false) =
            (self.0, result.is_error.unwrap_or(false))
        {
            let _ = tokio::task::spawn_blocking(move || {
                SpaceManager::adopt_new_windows(
                    Some(&session_key),
                    pid,
                    &before,
                    std::time::Duration::from_millis(320),
                )
            })
            .await;
        }
        result
    }
}

/// Pid of the named app when it is already running with no window in
/// `space_id`. Blocking: reads the running-app and window lists.
pub(crate) fn running_app_outside_space(
    bundle_id: Option<&str>,
    name: Option<&str>,
    space_id: u64,
) -> Option<i32> {
    let pid = crate::apps::list_running_apps()
        .into_iter()
        .find(|app| match (bundle_id, name) {
            (Some(bundle_id), _) => app.bundle_id.as_deref() == Some(bundle_id),
            (None, Some(name)) => app.name.eq_ignore_ascii_case(name),
            (None, None) => false,
        })?
        .pid;
    let in_space = crate::windows::pid_windows_with_space_snapshot(pid, false)
        .windows
        .iter()
        .any(|w| {
            w.space_ids
                .as_deref()
                .is_some_and(|ids| ids.contains(&space_id))
        });
    (!in_space).then_some(pid)
}

pub(crate) fn url_outside_space_refusal(pid: i32) -> ToolResult {
    ToolResult::error(format!(
        "The app is already running (pid {pid}) with no window in your session Space, so the \
         URL was not opened: it would have loaded in a window outside your Space. Open a \
         window with invoke_menu or hotkey (New Window), which places it in your Space, then \
         navigate there."
    ))
    .with_structured(json!({ "error": "APP_OUTSIDE_SESSION_SPACE", "pid": pid }))
}

pub(crate) fn session_key_from_args(args: &Value) -> Option<String> {
    args.opt_str("_session_id")
        .or_else(|| args.opt_str("session"))
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn space_error_result(tool: &str, error: SpaceError) -> ToolResult {
    let code = match &error {
        SpaceError::Unavailable => "spaces_unavailable",
        SpaceError::Busy => "virtual_display_busy",
        SpaceError::QueueFull { .. } => "virtual_display_queue_full",
        SpaceError::WaitTimeout { .. } => "virtual_display_wait_timeout",
        SpaceError::WindowInNativeFullscreen {
            window_id,
            pid,
            space_id,
        } => {
            return ToolResult::error(format!("{tool}: {error}")).with_structured(json!({"code":"window_in_native_fullscreen", "window_id":window_id, "pid":pid, "space_id":space_id}));
        }
        SpaceError::InvalidTarget(_) => "invalid_arguments",
        SpaceError::OperationFailed(_) => "space_operation_failed",
    };
    ToolResult::error(format!("{tool}: {error}")).with_structured(json!({ "code": code }))
}

pub struct ListSpacesTool;

#[async_trait]
impl Tool for ListSpacesTool {
    fn def(&self) -> &ToolDef {
        static DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();
        DEF.get_or_init(|| ToolDef {
            name: "list_spaces".into(),
            description: "List all macOS Spaces across every display (Mission Control Desktops, Full-Screen tiles, and agent-created virtual_display Spaces) with space_id, index, type, active flag, and assigned windows.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "session": { "type": "string", "description": "Optional session label to inspect session_bound_space_id." },
                    "display_id": { "type": "string", "description": "Optional Display Identifier filter." }
                },
                "additionalProperties": false
            }),
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        })
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        let sk = session_key_from_args(&args);
        let display_filter = args.opt_str("display_id");
        let snap =
            match tokio::task::spawn_blocking(move || SpaceManager::list_spaces(sk.as_deref()))
                .await
            {
                Ok(mut s) => {
                    if let Some(ref df) = display_filter {
                        s.displays.retain(|d| d.display_id.eq_ignore_ascii_case(df));
                    }
                    s
                }
                Err(e) => return ToolResult::error(format!("list_spaces failed: {e}")),
            };
        let mut lines = vec![format!(
            "Active Space: {:?} (displays: {}, session_bound_space_id: {:?})",
            snap.active_space_id,
            snap.displays.len(),
            snap.session_bound_space_id
        )];
        for d in &snap.displays {
            let tag = if d.is_virtual_agent_display {
                " [agent-virtual]"
            } else {
                ""
            };
            lines.push(format!(
                "Display {}{tag} (current_space_id: {:?}):",
                d.display_id, d.current_space_id
            ));
            for s in &d.spaces {
                let act = if s.active {
                    " [ACTIVE]"
                } else if s.current_on_display {
                    " [current]"
                } else {
                    ""
                };
                let lbl = s
                    .label
                    .as_deref()
                    .map(|l| format!(" \"{l}\""))
                    .unwrap_or_default();
                lines.push(format!(
                    "  - Space #{} [space_id: {}] ({}){}{} windows={:?}",
                    s.index, s.space_id, s.space_type, lbl, act, s.window_ids
                ));
            }
        }
        ToolResult::text(lines.join("\n"))
            .with_structured(serde_json::to_value(&snap).unwrap_or_default())
    }
}

pub struct CreateSpaceTool;

#[async_trait]
impl Tool for CreateSpaceTool {
    fn def(&self) -> &ToolDef {
        static DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();
        DEF.get_or_init(|| ToolDef {
            name: "create_space".into(),
            description: "Create a dedicated macOS Space for an agent or worktree without disturbing the user's active Space. Default mode \"virtual_display\" provisions a SIP-safe headless display with its own live composited Space (no App Nap or AX freeze, zero Space switch) and optionally relocates `window_id` / `pid` / `app` onto it immediately.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "session": { "type": "string", "description": "Optional session label." },
                    "label": { "type": "string", "description": "Human-readable Space label (e.g. \"wt-42\" or \"qa-agent\")." },
                    "delivery_mode": { "type": "string", "enum": ["background", "foreground"], "description": "Foreground permits leaving native fullscreen when moving the requested window." },
                    "mode": {
                        "type": "string",
                        "enum": ["virtual_display", "fullscreen_window", "mission_control_desktop"],
                        "description": "Creation backend: \"virtual_display\" (default, silent SIP-safe headless display Space), \"fullscreen_window\" (native macOS FullScreen tile for window_id/pid/app), or \"mission_control_desktop\" (Dock Mission Control desktop)."
                    },
                    "width": { "type": "integer", "minimum": 800, "maximum": 3840, "description": "Logical width in points for virtual_display mode (default 1920)." },
                    "height": { "type": "integer", "minimum": 600, "maximum": 2160, "description": "Logical height in points for virtual_display mode (default 1080)." },
                    "window_id": { "type": "integer", "description": "Optional CGWindowID to move into the new Space immediately." },
                    "pid": { "type": "integer", "description": "Optional target PID whose main window is moved into the new Space." },
                    "app": { "type": "string", "description": "Optional app name/bundle filter whose main window is moved into the new Space." },
                    "bind_session": { "type": "boolean", "description": "Bind this session's default space_id to the created Space (default true)." }
                },
                "additionalProperties": false
            }),
            read_only: false,
            destructive: false,
            idempotent: false,
            open_world: false,
        })
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        let mode = match args.str_or("mode", "virtual_display").as_str() {
            "virtual_display" => CreateSpaceMode::VirtualDisplay,
            "fullscreen_window" => CreateSpaceMode::FullscreenWindow,
            "mission_control_desktop" => CreateSpaceMode::MissionControlDesktop,
            other => {
                return ToolResult::error(format!(
                    "create_space: unknown mode \"{other}\" (expected virtual_display, fullscreen_window, or mission_control_desktop)."
                ))
                .with_structured(json!({ "code": "invalid_arguments" }));
            }
        };
        let opts = CreateSpaceOptions {
            mode,
            label: args.opt_str("label"),
            width: args.u64_or("width", 1920) as u32,
            height: args.u64_or("height", 1080) as u32,
            window_id: args
                .opt_u64("window_id")
                .and_then(|v| u32::try_from(v).ok()),
            pid: args.opt_i64("pid").and_then(|v| i32::try_from(v).ok()),
            app_name: args.opt_str("app"),
            session_key: session_key_from_args(&args),
            bind_session: args.bool_or("bind_session", true),
            allow_foreground_exit: args.opt_str("delivery_mode").as_deref() == Some("foreground"),
        };
        match SpaceManager::create_space_async(opts).await {
            Ok(info) => ToolResult::text(format!(
                "Created Space {} (mode={}, display={}, moved_window_id={:?}, user_active_space={:?}).",
                info.space_id, info.mode, info.display_id, info.moved_window_id, info.active_space_id
            ))
            .with_structured(serde_json::to_value(&info).unwrap_or_default()),
            Err(err) => space_error_result("create_space", err),
        }
    }
}

pub struct MoveWindowToSpaceTool;

#[async_trait]
impl Tool for MoveWindowToSpaceTool {
    fn def(&self) -> &ToolDef {
        static DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();
        DEF.get_or_init(|| ToolDef {
            name: "move_window_to_space".into(),
            description: "Assign and move a window (by `window_id`, `pid`, or `app`) onto `space_id` without switching the user's visible Space or stealing focus.".into(),
            input_schema: json!({
                "type": "object",
                "required": ["space_id"],
                "properties": {
                    "session": { "type": "string", "description": "Optional session label." },
                    "space_id": { "type": "integer", "description": "Destination macOS Space ID (from list_spaces or create_space)." },
                    "delivery_mode": { "type": "string", "enum": ["background", "foreground"], "description": "Foreground permits leaving native fullscreen before moving this window." },
                    "window_id": { "type": "integer", "description": "Target CGWindowID (recommended)." },
                    "pid": { "type": "integer", "description": "Target process ID when window_id is omitted." },
                    "app": { "type": "string", "description": "App name or bundle ID filter when window_id is omitted." },
                    "bind_session": { "type": "boolean", "description": "Bind this session's default space_id to space_id (default true)." }
                },
                "additionalProperties": false
            }),
            read_only: false,
            destructive: false,
            idempotent: true,
            open_world: false,
        })
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        let space_id = match args.require_u64("space_id") {
            Ok(v) => v,
            Err(e) => return e,
        };
        let req = MoveWindowRequest {
            window_id: args
                .opt_u64("window_id")
                .and_then(|v| u32::try_from(v).ok()),
            pid: args.opt_i64("pid").and_then(|v| i32::try_from(v).ok()),
            app_name: args.opt_str("app"),
            target_space_id: space_id,
            session_key: session_key_from_args(&args),
            bind_session: args.bool_or("bind_session", true),
            allow_foreground_exit: args.opt_str("delivery_mode").as_deref() == Some("foreground"),
        };
        if req.window_id.is_none() && req.pid.is_none() && req.app_name.is_none() {
            return ToolResult::error(
                "move_window_to_space: provide window_id, pid, or app to identify the window.",
            )
            .with_structured(json!({ "code": "invalid_arguments" }));
        }
        match tokio::task::spawn_blocking(move || SpaceManager::move_window_to_space(req)).await {
            Ok(Ok(out)) => ToolResult::text(format!(
                "Moved window {} (\"{}\", {}) from {:?} -> {:?} (target space_id={}, verified={}, active_space={:?}).",
                out.window_id, out.title, out.app_name, out.previous_space_ids, out.space_ids, out.target_space_id, out.verified, out.active_space_id
            ))
            .with_structured(serde_json::to_value(&out).unwrap_or_default()),
            Ok(Err(err)) => space_error_result("move_window_to_space", err),
            Err(err) => ToolResult::error(format!("move_window_to_space task failed: {err}")),
        }
    }
}

pub struct SwitchSpaceTool;

#[async_trait]
impl Tool for SwitchSpaceTool {
    fn def(&self) -> &ToolDef {
        static DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();
        DEF.get_or_init(|| ToolDef {
            name: "switch_space".into(),
            description: "Explicitly switch the display's active visible Space to `space_id`. Only call this when the user or workflow explicitly asks to view another Space; background click, scroll, drag, and typing work across Spaces without switching.".into(),
            input_schema: json!({
                "type": "object",
                "required": ["space_id"],
                "properties": {
                    "session": { "type": "string", "description": "Optional session label." },
                    "space_id": { "type": "integer", "description": "Target macOS Space ID to make active." }
                },
                "additionalProperties": false
            }),
            read_only: false,
            destructive: false,
            idempotent: true,
            open_world: false,
        })
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        let space_id = match args.require_u64("space_id") {
            Ok(v) => v,
            Err(e) => return e,
        };
        match tokio::task::spawn_blocking(move || SpaceManager::switch_space(space_id)).await {
            Ok(Ok(out)) => ToolResult::text(format!(
                "Switched Space {:?} -> {:?} (target={}, method={}, verified={}).",
                out.previous_space_id,
                out.active_space_id,
                out.target_space_id,
                out.method,
                out.verified
            ))
            .with_structured(serde_json::to_value(&out).unwrap_or_default()),
            Ok(Err(err)) => space_error_result("switch_space", err),
            Err(err) => ToolResult::error(format!("switch_space task failed: {err}")),
        }
    }
}

pub struct DestroySpaceTool;

#[async_trait]
impl Tool for DestroySpaceTool {
    fn def(&self) -> &ToolDef {
        static DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();
        DEF.get_or_init(|| ToolDef {
            name: "destroy_space".into(),
            description: "Tear down an agent Space and attempt to move its layer-0 application windows to a non-virtual desktop. Check space_removed separately from verified: verified placement covers non-self layer-0 application windows, and a Space can disappear even when a window could not be moved or its placement could not be confirmed.".into(),
            input_schema: json!({
                "type": "object",
                "required": ["space_id"],
                "properties": {
                    "session": { "type": "string", "description": "Optional session label." },
                    "space_id": { "type": "integer", "description": "Space ID to destroy." }
                },
                "additionalProperties": false
            }),
            read_only: false,
            destructive: true,
            idempotent: true,
            open_world: false,
        })
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        let space_id = match args.require_u64("space_id") {
            Ok(v) => v,
            Err(e) => return e,
        };
        let session = session_key_from_args(&args);
        match tokio::task::spawn_blocking(move || {
            SpaceManager::destroy_session_space(space_id, session.as_deref())
        }).await {
            Ok(Ok(out)) => {
                let summary = format!(
                    concat!("Space {} teardown via {}: space_removed={}, verified={}, ",
                        "window_inventory_complete={}, evacuated_windows={:?}, ",
                        "unverified_placement_windows={:?}, failed_evacuation_windows={:?}, ",
                        "multi_space_skipped_windows={:?}, active_space={:?}."),
                    out.space_id, out.method, out.space_removed, out.verified,
                    out.window_inventory_complete, out.evacuated_window_ids,
                    out.unverified_placement_window_ids, out.failed_evacuation_window_ids,
                    out.multi_space_skipped_window_ids, out.active_space_id,
                );
                let result = if out.verified {
                    ToolResult::text(summary)
                } else {
                    ToolResult::error(summary)
                };
                result.with_structured(serde_json::to_value(&out).unwrap_or_default())
            }
            Ok(Err(err)) => space_error_result("destroy_space", err),
            Err(err) => ToolResult::error(format!("destroy_space task failed: {err}")),
        }
    }
}
