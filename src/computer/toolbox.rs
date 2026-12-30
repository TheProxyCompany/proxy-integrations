//! Native in-process Computer Use toolbox backed by the vendored Rust cua-driver.

#[allow(unused_imports)]
use crate::ToolCallResultExt as _;
use std::sync::{Arc, OnceLock, RwLock};
use std::time::{Duration, Instant};

use cua_driver_core::protocol::Content as CuaContent;
use cua_driver_core::tool::ToolRegistry;
use serde::Deserialize;
use serde_json::{json, Value};

use proxy_node_server::mcp_protocol::{ToolCallResult, ToolContent, ToolDefinition};

static NATIVE_REGISTRY: OnceLock<Arc<ToolRegistry>> = OnceLock::new();
static PERMISSION_STATUS_CACHE: OnceLock<RwLock<Option<(PermissionStatus, Instant)>>> =
    OnceLock::new();

const PERMISSION_GRANTED_TTL: Duration = Duration::from_secs(60);
const PERMISSION_DENIED_TTL: Duration = Duration::from_secs(2);

pub struct DisplayCapture {
    pub bytes: Vec<u8>,
    pub mime_type: String,
    pub width: u32,
    pub height: u32,
    pub capture_id: String,
}

/// Reclaim cursors, snapshots, capture bindings, and orphaned virtual displays
/// of sessions whose owner exited or went quiet.
fn ensure_idle_evictor_spawned() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    STARTED.call_once(|| {
        handle.spawn(async {
            let mut ticker = tokio::time::interval(Duration::from_secs(5));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                ticker.tick().await;
                #[cfg(target_os = "macos")]
                let has_virtual =
                    platform_macos::spaces::SpaceManager::has_active_virtual_displays();
                #[cfg(not(target_os = "macos"))]
                let has_virtual = false;
                if !has_virtual && cua_driver_core::session::active_session_count() == 0 {
                    continue;
                }
                // Session-end hooks and virtual-display window evacuation run
                // inline and may block briefly on SkyLight window moves.
                let _ = tokio::task::spawn_blocking(|| {
                    cua_driver_core::session::evict_idle(
                        cua_driver_core::session::DEFAULT_SESSION_IDLE_TTL,
                    );
                    #[cfg(target_os = "macos")]
                    {
                        platform_macos::spaces::SpaceManager::reap_stale_virtual_displays(
                            cua_driver_core::session::DEFAULT_SESSION_IDLE_TTL,
                        );
                    }
                })
                .await;
            }
        });
    });
}

fn spawn_space_cleanup(job: impl FnOnce() + Send + 'static) {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        drop(handle.spawn_blocking(job));
    } else {
        job();
    }
}

/// Tear down any virtual display Space bound to or owned by the given caller
/// session keys (`seat:<id>`, `cli:<id>`), plus any dead-PID virtual displays.
/// No-op when the native Computer Use registry was never initialized.
pub fn reap_spaces_for_session_keys(keys: &[String]) {
    if NATIVE_REGISTRY.get().is_none() {
        return;
    }
    #[cfg(target_os = "macos")]
    {
        if !platform_macos::spaces::SpaceManager::has_active_virtual_displays() {
            return;
        }
        let owned: Vec<String> = keys
            .iter()
            .map(|k| k.trim())
            .filter(|k| !k.is_empty())
            .map(str::to_owned)
            .collect();
        spawn_space_cleanup(move || {
            for key in &owned {
                platform_macos::spaces::SpaceManager::cleanup_session_space(key);
            }
            platform_macos::spaces::SpaceManager::reap_stale_virtual_displays(
                cua_driver_core::session::DEFAULT_SESSION_IDLE_TTL,
            );
        });
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = keys;
        let _ = spawn_space_cleanup as fn(fn());
    }
}

pub fn reap_spaces_for_seat(id: &str, conversation_id: &str, participant_id: Option<&str>) {
    if NATIVE_REGISTRY.get().is_none() {
        return;
    }
    let mut keys = vec![format!("seat:{id}"), format!("seat:{conversation_id}")];
    if let Some(pid) = participant_id {
        let trimmed = pid.trim();
        if !trimmed.is_empty() {
            keys.push(format!("seat:{trimmed}"));
        }
    }
    reap_spaces_for_session_keys(&keys);
}

pub fn reap_spaces_for_agent_turn(agent_id: &str, pid: Option<u32>) {
    if NATIVE_REGISTRY.get().is_none() {
        return;
    }
    let trimmed = agent_id.trim();
    let mut keys = Vec::new();
    if !trimmed.is_empty() {
        keys.push(format!("seat:{trimmed}"));
        keys.push(format!("seat:proxy.direct.{trimmed}:{trimmed}"));
    }
    if let Some(pid) = pid.filter(|&p| p > 0) {
        keys.push(format!("seat:proxy-harness-{pid}"));
    }
    reap_spaces_for_session_keys(&keys);
}

pub fn reap_child_stopped_spaces(event: &Value) {
    if NATIVE_REGISTRY.get().is_none() {
        return;
    }
    let mut keys = Vec::new();
    if let Some(pid) = event.get("pid").and_then(Value::as_u64).filter(|&p| p > 0) {
        keys.push(format!("seat:proxy-harness-{pid}"));
    }
    for field in ["child_id", "conversation_id"] {
        if let Some(val) = event
            .get(field)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            keys.push(format!("seat:{val}"));
        }
    }
    #[cfg(target_os = "macos")]
    {
        if !platform_macos::spaces::SpaceManager::has_active_virtual_displays() {
            return;
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let keys_first = keys.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    for key in &keys_first {
                        platform_macos::spaces::SpaceManager::cleanup_session_space(key);
                    }
                    platform_macos::spaces::SpaceManager::reap_stale_virtual_displays(
                        cua_driver_core::session::DEFAULT_SESSION_IDLE_TTL,
                    );
                })
                .await;
                if platform_macos::spaces::SpaceManager::has_active_virtual_displays() {
                    tokio::time::sleep(Duration::from_millis(150)).await;
                    let _ = tokio::task::spawn_blocking(move || {
                        platform_macos::spaces::SpaceManager::reap_stale_virtual_displays(
                            cua_driver_core::session::DEFAULT_SESSION_IDLE_TTL,
                        );
                    })
                    .await;
                }
            });
            return;
        }
    }
    reap_spaces_for_session_keys(&keys);
}

pub fn reap_all_virtual_displays() {
    if NATIVE_REGISTRY.get().is_none() {
        return;
    }
    #[cfg(target_os = "macos")]
    {
        if platform_macos::spaces::SpaceManager::has_active_virtual_displays() {
            let _ = platform_macos::spaces::SpaceManager::destroy_all_virtual_displays();
        }
    }
}

fn native_registry() -> Arc<ToolRegistry> {
    let reg = NATIVE_REGISTRY
        .get_or_init(|| {
            #[cfg(target_os = "macos")]
            {
                cua_driver_core::recording::set_screenshot_fn(|window_id, pid| {
                    if let Some(window_id) = window_id {
                        platform_macos::capture::screenshot_window_bytes(window_id as u32).ok()
                    } else if let Some(pid) = pid {
                        platform_macos::windows::resolve_main_window_id(pid as i32)
                            .ok()
                            .and_then(|window_id| {
                                platform_macos::capture::screenshot_window_bytes(window_id).ok()
                            })
                    } else {
                        platform_macos::capture::screenshot_display_bytes().ok()
                    }
                });
                cua_driver_core::recording::set_click_marker_fn(|png_bytes, x, y| {
                    platform_macos::capture::crosshair_png_bytes(png_bytes, x, y).ok()
                });
                cua_driver_core::recording::set_budgeted_ax_snapshot_fn(
                    |window_id, pid, budget| {
                        platform_macos::recording_hooks::app_state_json_for(window_id, pid, budget)
                    },
                );
                cua_driver_core::recording::set_element_bounds_fn(|window_id, pid, index| {
                    platform_macos::recording_hooks::element_window_local_xy(window_id, pid, index)
                });
                cua_driver_core::video::set_video_backend_factory(Box::new(
                    platform_macos::video_sckit::SckitVideoBackendFactory,
                ));
                let mut cursor_cfg = cursor_overlay::CursorConfig::default();
                cursor_cfg.motion.idle_hide_ms = 4_000.0;
                cursor_cfg.motion.style = cursor_overlay::MotionStyle::Classic;
                cursor_cfg.motion.timing = cursor_overlay::MotionTiming::Native;
                cursor_overlay::badge_mode::set_active(cursor_overlay::BadgeMode::Minimal);
                let registry = platform_macos::register_tools_with_cursor_and_provider(
                    None,
                    cursor_cfg,
                    false,
                    true,
                    Some("com.theproxycompany.proxy".to_string()),
                );
                platform_macos::cursor::overlay::start_in_host_app();
                let registry = Arc::new(registry);
                registry.init_self_weak();
                registry
            }
            #[cfg(not(target_os = "macos"))]
            {
                let registry = ToolRegistry::new();
                let registry = Arc::new(registry);
                registry.init_self_weak();
                registry
            }
        })
        .clone();
    ensure_idle_evictor_spawned();
    reg
}

pub fn all_tools() -> Vec<ToolDefinition> {
    let catalog = native_registry().tools_list();
    parse_tool_definitions(catalog).unwrap_or_else(|error| {
        tracing::warn!(error = %error, "Failed to parse native computer-use tool catalog");
        fallback_tools()
    })
}

pub fn tools_list_json() -> Value {
    native_registry().tools_list()
}

pub fn check_permissions_payload(prompt: bool) -> Value {
    #[cfg(target_os = "macos")]
    {
        if prompt {
            let _ = platform_macos::permissions::status::request_accessibility();
            let _ = platform_macos::permissions::status::request_screen_recording();
        }
        let status = platform_macos::permissions::status::current_status();
        json!({
            "accessibility": status.accessibility,
            "screen_recording": status.screen_recording,
            "prompted": prompt,
            "bundle_identifier": default_bundle_identifier(),
            "app_name": default_app_name(),
            "accessibility_settings_path": default_accessibility_settings_path(),
            "screen_recording_settings_path": default_screen_recording_settings_path(),
            "accessibility_instruction": format!("Turn on {} in {}.", default_app_name(), default_accessibility_settings_path()),
            "screen_recording_instruction": format!("Turn on {} in {}.", default_app_name(), default_screen_recording_settings_path()),
        })
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = prompt;
        json!({
            "accessibility": false,
            "screen_recording": false,
            "prompted": false,
            "bundle_identifier": default_bundle_identifier(),
            "app_name": default_app_name(),
            "accessibility_settings_path": default_accessibility_settings_path(),
            "screen_recording_settings_path": default_screen_recording_settings_path(),
        })
    }
}

pub async fn capture_display_png() -> Result<DisplayCapture, crate::IntegrationError> {
    #[cfg(target_os = "macos")]
    {
        let bytes = tokio::task::spawn_blocking(platform_macos::capture::screenshot_display_bytes)
            .await
            .map_err(|error| crate::IntegrationError::Other(error.to_string()))?
            .map_err(|error| crate::IntegrationError::Other(error.to_string()))?;
        let (width, height) = png_dimensions(&bytes).ok_or_else(|| {
            crate::IntegrationError::Other(
                "Display screenshot did not produce valid PNG dimensions".into(),
            )
        })?;
        Ok(DisplayCapture {
            bytes,
            mime_type: "image/png".to_string(),
            width,
            height,
            capture_id: uuid::Uuid::new_v4().to_string(),
        })
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err(crate::IntegrationError::Other(
            "Display capture is only supported on macOS".into(),
        ))
    }
}

fn png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 24 || bytes.get(..8)? != b"\x89PNG\r\n\x1a\n" || bytes.get(12..16)? != b"IHDR"
    {
        return None;
    }
    let width = u32::from_be_bytes(bytes.get(16..20)?.try_into().ok()?);
    let height = u32::from_be_bytes(bytes.get(20..24)?.try_into().ok()?);
    (width > 0 && height > 0 && width <= 32768 && height <= 32768).then_some((width, height))
}

fn ensure_direct_helper_identity(args: &mut Value) {
    let Some(obj) = args.as_object_mut() else {
        return;
    };
    let already_bound = obj
        .get("_session_id")
        .and_then(Value::as_str)
        .is_some_and(|s| s.starts_with("seat:") || s.starts_with("cli:"))
        && obj
            .get("_transport_session_id")
            .and_then(Value::as_str)
            .is_some_and(|s| s.starts_with("seat:") || s.starts_with("cli:"))
        && obj.get("_input_origin").and_then(Value::as_str) == Some("agent");
    if already_bound {
        return;
    }
    obj.retain(|k, _| !k.starts_with('_'));
    obj.insert("_input_origin".to_string(), json!("agent"));
    let raw_session = obj
        .get("session")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("default");
    let clean: String = raw_session
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | ':'))
        .take(64)
        .collect();
    let cli_id = format!("cli:{}", if clean.is_empty() { "default" } else { &clean });
    obj.insert("_session_id".to_string(), json!(cli_id.clone()));
    obj.insert("_transport_session_id".to_string(), json!(cli_id));
}

pub fn window_id_for_element_token(token: &str) -> Option<u64> {
    #[cfg(target_os = "macos")]
    {
        cua_driver_core::snapshot_store::current_runtime_store::<
            platform_macos::ax::snapshot::AxSnapshot,
        >()?
        .window_id_for_token(token)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = token;
        None
    }
}

pub async fn handle_helper_tool_call(name: &str, arguments: Option<Value>) -> ToolCallResult {
    if name == "check_permissions" {
        return handle_permission_check(arguments).await;
    }

    let mut args = arguments.unwrap_or_else(|| json!({}));
    let required = required_permissions(name, Some(&args));
    match load_permission_status(false).await {
        Ok(status) => {
            if let Some(refusal) = permission_gate(&status, required) {
                return refusal;
            }
        }
        Err(error) => return ToolCallResult::error(error.to_string()),
    }
    ensure_direct_helper_identity(&mut args);
    if crate::computer::vault::is_vault_tool(name) {
        return crate::computer::vault::handle_vault_tool_call(name, args).await;
    }
    invoke_native_tool(name, args).await
}

pub async fn invoke_native_tool(name: &str, args: Value) -> ToolCallResult {
    #[cfg(target_os = "macos")]
    let caller_session = args
        .get("_session_id")
        .or_else(|| args.get("session"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    #[cfg(target_os = "macos")]
    if let Some(ref sk) = caller_session {
        platform_macos::spaces::SpaceManager::touch_session_space(sk);
    }
    let result = native_registry()
        .invoke_from_trusted_adapter(name, args)
        .await;
    #[cfg(target_os = "macos")]
    if let Some(ref sk) = caller_session {
        platform_macos::spaces::SpaceManager::touch_session_space(sk);
    }
    convert_native_result(result)
}

fn convert_native_result(result: cua_driver_core::protocol::ToolResult) -> ToolCallResult {
    let content = result
        .content
        .into_iter()
        .map(|item| match item {
            CuaContent::Text { text, .. } => ToolContent::Text { text },
            CuaContent::Image {
                data, mime_type, ..
            } => ToolContent::Image { data, mime_type },
        })
        .collect();
    ToolCallResult {
        content,
        structured_content: result.structured_content,
        is_error: result.is_error,
    }
}

async fn handle_permission_check(arguments: Option<Value>) -> ToolCallResult {
    let prompt = arguments
        .as_ref()
        .and_then(|value| value.get("prompt"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    match load_permission_status(prompt).await {
        Ok(status) => permission_status_result(status),
        Err(error) => ToolCallResult::error(error.to_string()),
    }
}

async fn load_permission_status(prompt: bool) -> Result<PermissionStatus, crate::IntegrationError> {
    let cache = PERMISSION_STATUS_CACHE.get_or_init(|| RwLock::new(None));
    if !prompt {
        if let Ok(guard) = cache.read() {
            if let Some((status, expires_at)) = guard.as_ref() {
                if Instant::now() < *expires_at {
                    return Ok(status.clone());
                }
            }
        }
    }

    let fetched = 'resolve: {
        if let Ok(value) = crate::bridge::call_swift_async(
            "computer.permissions.check",
            &json!({ "prompt": prompt }),
        )
        .await
        {
            if let Ok(status) = serde_json::from_value::<PermissionStatus>(value) {
                break 'resolve status;
            }
        }
        let payload = check_permissions_payload(prompt);
        serde_json::from_value::<PermissionStatus>(payload).map_err(|error| {
            crate::IntegrationError::Other(format!(
                "Invalid Computer Use permission status: {error}"
            ))
        })?
    };

    let ttl = if fetched.is_granted() {
        PERMISSION_GRANTED_TTL
    } else {
        PERMISSION_DENIED_TTL
    };
    if let Ok(mut guard) = cache.write() {
        let mut cached = fetched.clone();
        cached.prompted = false;
        *guard = Some((cached, Instant::now() + ttl));
    }
    Ok(fetched)
}

fn parse_tool_definitions(value: Value) -> Result<Vec<ToolDefinition>, crate::IntegrationError> {
    let tools_value = value.get("tools").cloned().ok_or_else(|| {
        crate::IntegrationError::Other("Computer Use tool catalog missing tools".into())
    })?;
    let tools: Vec<Value> = serde_json::from_value(tools_value)?;
    Ok(tools.into_iter().map(tool_definition_from_value).collect())
}

fn tool_definition_from_value(tool: Value) -> ToolDefinition {
    let name = tool
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("computer_use_tool")
        .to_string();
    let description = tool
        .get("description")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("Computer-use tool")
        .to_string();
    let input_schema = tool
        .get("inputSchema")
        .or_else(|| tool.get("input_schema"))
        .cloned()
        .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
    let annotations = tool
        .get("annotations")
        .cloned()
        .unwrap_or_else(|| default_annotations(&name));

    ToolDefinition {
        name,
        title: None,
        description,
        annotations,
        input_schema,
        output_schema: None,
    }
}

fn fallback_tools() -> Vec<ToolDefinition> {
    vec![ToolDefinition {
        name: "check_permissions".to_string(),
        title: Some("Check Computer Use Permissions".to_string()),
        description: "Report Accessibility and Screen Recording status for Proxy Computer Use."
            .to_string(),
        annotations: json!({
            "readOnlyHint": false,
            "destructiveHint": false,
            "idempotentHint": true,
            "openWorldHint": false
        }),
        input_schema: json!({
            "type": "object",
            "properties": {
                "prompt": {
                    "type": "boolean",
                    "description": "If true, raise the system permission prompts for missing grants."
                }
            }
        }),
        output_schema: None,
    }]
}

pub const SPACE_TOOLS: &[&str] = &[
    "list_spaces",
    "create_space",
    "move_window_to_space",
    "switch_space",
    "destroy_space",
];

pub fn is_space_tool(name: &str) -> bool {
    SPACE_TOOLS.contains(&name)
}

fn default_annotations(name: &str) -> Value {
    let read_only = matches!(
        name,
        "check_permissions"
            | "get_accessibility_tree"
            | "get_agent_cursor_state"
            | "get_config"
            | "get_cursor_position"
            | "get_recording_state"
            | "get_screen_size"
            | "get_window_state"
            | "list_apps"
            | "list_spaces"
            | "list_windows"
            | "screenshot"
    );
    let destructive = name == "destroy_space";
    let idempotent = read_only
        || matches!(
            name,
            "move_window_to_space" | "switch_space" | "destroy_space"
        );
    let open_world = !is_space_tool(name);
    json!({
        "readOnlyHint": read_only,
        "destructiveHint": destructive,
        "idempotentHint": idempotent,
        "openWorldHint": open_world
    })
}

#[derive(Clone, Debug, Deserialize)]
struct PermissionStatus {
    accessibility: bool,
    #[serde(rename = "screen_recording")]
    screen_recording: bool,
    #[serde(default)]
    prompted: bool,
    #[serde(default = "default_bundle_identifier")]
    bundle_identifier: String,
    #[serde(default = "default_app_name")]
    app_name: String,
    #[serde(default = "default_accessibility_settings_path")]
    accessibility_settings_path: String,
    #[serde(default = "default_screen_recording_settings_path")]
    screen_recording_settings_path: String,
}

fn default_bundle_identifier() -> String {
    "com.theproxycompany.proxy".to_string()
}

fn default_app_name() -> String {
    "Proxy".to_string()
}

fn default_accessibility_settings_path() -> String {
    "System Settings > Privacy & Security > Accessibility".to_string()
}

fn default_screen_recording_settings_path() -> String {
    "System Settings > Privacy & Security > Screen & System Audio Recording".to_string()
}

const GRANT_PATH: &str = "Proxy > Roster > Tools > Computer Use > Grant";

impl PermissionStatus {
    fn is_granted(&self) -> bool {
        self.accessibility && self.screen_recording
    }

    fn holder(&self) -> String {
        format!("{} ({})", self.app_name, self.bundle_identifier)
    }
}

fn permission_status_result(status: PermissionStatus) -> ToolCallResult {
    ToolCallResult {
        content: vec![ToolContent::Text {
            text: permission_status_text(&status),
        }],
        structured_content: Some(json!({
            "accessibility": status.accessibility,
            "screen_recording": status.screen_recording,
            "prompted": status.prompted,
            "bundle_identifier": status.bundle_identifier,
            "app_name": status.app_name,
            "accessibility_settings_path": status.accessibility_settings_path,
            "screen_recording_settings_path": status.screen_recording_settings_path,
            "grant_path": GRANT_PATH,
        })),
        is_error: None,
    }
}

/// Which macOS grants one computer use call actually needs.
///
/// A click drives the accessibility tree and never reads a pixel, so demanding
/// Screen Recording for it is a hard block with no benefit. Capture tools read
/// pixels and do demand it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RequiredPermissions {
    pub accessibility: bool,
    pub screen_recording: bool,
}

const NO_GRANT_TOOLS: &[&str] = &[
    "check_permissions",
    "get_config",
    "set_config",
    "get_guide",
    "list_apps",
    "list_windows",
    "list_spaces",
    "list_sessions",
    "get_session",
    "get_session_state",
    "get_cursor_position",
    "get_agent_cursor_state",
    "get_recording_state",
    "get_screen_size",
    "computer_space_status",
];

const ACCESSIBILITY_ONLY_TOOLS: &[&str] = &[
    "click",
    "double_click",
    "right_click",
    "move_cursor",
    "drag",
    "scroll",
    "type_text",
    "press_key",
    "hotkey",
    "set_value",
    "bring_to_front",
    "launch_app",
    "kill_app",
    "invoke_menu",
    "set_window_frame",
    "create_space",
    "destroy_space",
    "switch_space",
    "move_window_to_space",
    "start_session",
    "end_session",
    "get_accessibility_tree",
    "clipboard_read",
    "clipboard_write",
    "vault_autofill",
    "vault_generate_and_fill",
];

const CAPTURE_TOOLS: &[&str] = &[
    "get_window_state",
    "get_desktop_state",
    "screenshot",
    "zoom",
    "verify_state",
    "computer_describe",
    "computer_point",
    "health_report",
    "run_steps",
    "run_script",
    "replay_trajectory",
    "start_recording",
];

/// The argument keys that turn an otherwise AX only call into a capture.
const CAPTURE_ARGUMENT_KEYS: &[&str] = &["capture_after", "screenshot_out_file", "debug_image_out"];

fn bare_tool_name(name: &str) -> &str {
    name.rsplit_once("__").map_or(name, |(_, bare)| bare)
}

pub fn required_permissions(name: &str, arguments: Option<&Value>) -> RequiredPermissions {
    let name = bare_tool_name(name);
    if NO_GRANT_TOOLS.contains(&name) || name.starts_with("browser_") {
        return RequiredPermissions {
            accessibility: false,
            screen_recording: false,
        };
    }
    let capture_arguments = arguments.is_some_and(|arguments| {
        CAPTURE_ARGUMENT_KEYS.iter().any(|key| {
            arguments
                .get(*key)
                .is_some_and(|value| value.as_bool().unwrap_or(true))
        })
    });
    if name.starts_with("omni_perception_") || CAPTURE_TOOLS.contains(&name) || capture_arguments {
        return RequiredPermissions {
            accessibility: true,
            screen_recording: true,
        };
    }
    if ACCESSIBILITY_ONLY_TOOLS.contains(&name) {
        return RequiredPermissions {
            accessibility: true,
            screen_recording: false,
        };
    }
    // An unknown tool keeps the strict gate: never ask for less than before.
    RequiredPermissions {
        accessibility: true,
        screen_recording: true,
    }
}

/// Refuse a call only for the grants it actually needs.
pub fn permission_gate(
    status: &PermissionStatus,
    required: RequiredPermissions,
) -> Option<ToolCallResult> {
    let mut missing = Vec::new();
    if required.accessibility && !status.accessibility {
        missing.push(format!(
            "Accessibility for {} (turn on {} in {})",
            status.holder(),
            status.app_name,
            status.accessibility_settings_path
        ));
    }
    if required.screen_recording && !status.screen_recording {
        missing.push(format!(
            "Screen Recording for {} (turn on {} in {})",
            status.holder(),
            status.app_name,
            status.screen_recording_settings_path
        ));
    }
    if missing.is_empty() {
        return None;
    }
    Some(ToolCallResult::error(format!(
        "Computer Use needs {}. Call check_permissions with prompt=true to raise the macOS prompt, or click {}.",
        missing.join(" and "),
        GRANT_PATH
    )))
}

fn permission_status_text(status: &PermissionStatus) -> String {
    let holder = status.holder();
    let accessibility = if status.accessibility {
        format!("Accessibility: granted to {}.", holder)
    } else {
        format!(
            "Accessibility: NOT granted to {}. Turn on {} in {}.",
            holder, status.app_name, status.accessibility_settings_path
        )
    };
    let screen_recording = if status.screen_recording {
        format!("Screen Recording: granted to {}.", holder)
    } else {
        format!(
            "Screen Recording: NOT granted to {}. Turn on {} in {}.",
            holder, status.app_name, status.screen_recording_settings_path
        )
    };
    let mut text = format!("{}\n{}", accessibility, screen_recording);
    if status.prompted {
        text.push_str("\nmacOS was asked from Proxy's own process. Answer the dialog, then call check_permissions again.");
    }
    text
}

#[cfg(test)]
mod permission_tests {
    use super::*;

    fn status(accessibility: bool, screen_recording: bool) -> PermissionStatus {
        PermissionStatus {
            accessibility,
            screen_recording,
            prompted: false,
            bundle_identifier: default_bundle_identifier(),
            app_name: default_app_name(),
            accessibility_settings_path: default_accessibility_settings_path(),
            screen_recording_settings_path: default_screen_recording_settings_path(),
        }
    }

    #[test]
    fn a_click_needs_accessibility_and_never_screen_recording() {
        let required = required_permissions("click", Some(&json!({"element_token": "s1:4"})));
        assert_eq!(
            required,
            RequiredPermissions {
                accessibility: true,
                screen_recording: false
            }
        );
        assert!(
            permission_gate(&status(true, false), required).is_none(),
            "a click must run with Accessibility alone"
        );
    }

    #[test]
    fn a_click_that_also_captures_needs_screen_recording() {
        for key in ["capture_after", "screenshot_out_file", "debug_image_out"] {
            let arguments = json!({ key: true });
            let required = required_permissions("click", Some(&arguments));
            assert!(
                required.screen_recording,
                "click with {key} reads pixels and must ask for Screen Recording"
            );
            let refusal = permission_gate(&status(true, false), required)
                .expect("a capture click must be refused without Screen Recording");
            let text = format!("{:?}", refusal.content);
            assert!(text.contains("Screen Recording"), "{text}");
            assert!(!text.contains("Accessibility"), "{text}");
        }
        let disabled = required_permissions("click", Some(&json!({"capture_after": false})));
        assert!(
            !disabled.screen_recording,
            "capture_after: false does not capture"
        );
    }

    #[test]
    fn capture_tools_need_both_grants() {
        for name in [
            "get_window_state",
            "get_desktop_state",
            "screenshot",
            "verify_state",
            "run_steps",
            "start_recording",
        ] {
            let required = required_permissions(name, Some(&json!({})));
            assert!(
                required.accessibility && required.screen_recording,
                "{name} reads pixels and must demand Screen Recording"
            );
        }
    }

    #[test]
    fn a_refusal_names_only_the_missing_grant() {
        let refusal = permission_gate(
            &status(false, true),
            RequiredPermissions {
                accessibility: true,
                screen_recording: true,
            },
        )
        .expect("missing accessibility must be refused");
        let text = format!("{:?}", refusal.content);
        assert!(text.contains("Accessibility"), "{text}");
        assert!(!text.contains("Screen Recording"), "{text}");
    }

    #[test]
    fn bookkeeping_tools_need_no_grant_at_all() {
        for name in ["list_apps", "get_config", "browser_click", "browser_prepare"] {
            let required = required_permissions(name, Some(&json!({})));
            assert_eq!(
                required,
                RequiredPermissions {
                    accessibility: false,
                    screen_recording: false
                },
                "{name} needs no macOS grant"
            );
        }
    }

    #[test]
    fn an_unknown_tool_still_demands_both_grants() {
        let required = required_permissions("a_future_tool", Some(&json!({})));
        assert!(required.accessibility && required.screen_recording);
    }

    #[test]
    fn the_mcp_prefix_does_not_change_the_requirement() {
        assert_eq!(
            required_permissions("mcp__proxy_computer_use__click", Some(&json!({}))),
            required_permissions("click", Some(&json!({})))
        );
    }
}
