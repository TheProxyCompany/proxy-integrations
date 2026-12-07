//! 2-strike zero-delta no-op circuit-breaker across action tools.
//!
//! Tracks `(session_id, action_kind, target_token_or_16px_cell)`. After 2 consecutive
//! zero-delta calls on the exact same target (excluding `scroll` whenever scroll
//! value or pixel hash changed), hard-refuses the 3rd identical call with
//! `is_error: true`, `code: "repeated_noop_blocked"`, naming the hit-tested AX
//! element/bounds (or popup options) and escalation rung (`element_token` /
//! `set_value` / `zoom` / `foreground`).

use core_foundation::base::{CFRelease, CFTypeRef};
use cua_driver_core::protocol::ToolResult;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use crate::ax::bindings::{
    copy_children, copy_string_attr, element_at_screen_position, element_screen_rect,
    AXUIElementSetMessagingTimeout,
};

const MAX_TRACKED_KEYS: usize = 256;
const STRIKE_LIMIT: u8 = 2;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct NoopKey {
    session_id: String,
    action_kind: String,
    target_cell: String,
}

#[derive(Debug, Clone)]
struct NoopEntry {
    strikes: u8,
    last_detail: String,
    updated_seq: u64,
}

struct NoopStore {
    seq: u64,
    entries: HashMap<NoopKey, NoopEntry>,
}

static STORE: OnceLock<Mutex<NoopStore>> = OnceLock::new();

fn store() -> &'static Mutex<NoopStore> {
    STORE.get_or_init(|| {
        Mutex::new(NoopStore {
            seq: 0,
            entries: HashMap::new(),
        })
    })
}

pub fn session_bucket(args: &Value) -> String {
    cua_driver_core::tool_args::resolve_session_key(args)
}

pub fn target_cell_from_element(pid: i32, window_id: Option<u32>, element_index: usize) -> String {
    format!("ax:{pid}:{}:{element_index}", window_id.unwrap_or(0))
}

pub fn target_cell_from_label(pid: i32, window_id: Option<u32>, label: &str, role: &str) -> String {
    format!(
        "sem:{pid}:{}:{}:{}",
        window_id.unwrap_or(0),
        role.to_ascii_lowercase(),
        label.to_ascii_lowercase()
    )
}

pub fn target_cell_from_pixels(pid: Option<i32>, window_id: Option<u32>, x: f64, y: f64) -> String {
    let gx = (x.max(0.0) as i64) / 16;
    let gy = (y.max(0.0) as i64) / 16;
    format!(
        "px:{}:{}:{gx}:{gy}",
        pid.unwrap_or(0),
        window_id.unwrap_or(0)
    )
}

/// Inspect the AX element at `(screen_x, screen_y)` (or `element_ptr`) to produce
/// a rich diagnostic string naming the hit-tested AX element/bounds or popup options,
/// plus the recommended escalation rung.
pub fn describe_hit_target_and_escalation(
    pid: Option<i32>,
    window_id: Option<u32>,
    element_ptr: Option<usize>,
    screen_point: Option<(f64, f64)>,
) -> (String, &'static str) {
    let Some(pid) = pid else {
        return ("desktop pixel cell (no AX target)".to_owned(), "zoom");
    };

    unsafe {
        let (el, owns) = if let Some(ptr) = element_ptr {
            (Some(ptr as crate::ax::bindings::AXUIElementRef), false)
        } else if let Some((sx, sy)) = screen_point {
            (element_at_screen_position(pid, sx, sy), true)
        } else {
            (None, false)
        };

        let Some(element) = el else {
            return (
                format!(
                    "no AX element hit-tested in pid {pid} window {:?}",
                    window_id
                ),
                "foreground",
            );
        };
        let _ = AXUIElementSetMessagingTimeout(element, 0.20);
        let role = copy_string_attr(element, "AXRole").unwrap_or_else(|| "AXUnknown".into());
        let title = copy_string_attr(element, "AXTitle")
            .filter(|s| !s.trim().is_empty())
            .or_else(|| copy_string_attr(element, "AXDescription").filter(|s| !s.trim().is_empty()))
            .unwrap_or_default();
        let rect = element_screen_rect(element);
        let mut options = Vec::new();
        if matches!(role.as_str(), "AXPopUpButton" | "AXComboBox" | "AXMenu") {
            for child in copy_children(element) {
                let _ = AXUIElementSetMessagingTimeout(child, 0.15);
                if let Some(t) = copy_string_attr(child, "AXTitle")
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                {
                    if options.len() < 8 && !options.contains(&t) {
                        options.push(t);
                    }
                }
                CFRelease(child as CFTypeRef);
            }
        }
        if owns {
            CFRelease(element as CFTypeRef);
        }

        let bounds_str = match rect {
            Some([x, y, w, h]) => format!("bounds=({x:.0},{y:.0} {w:.0}x{h:.0})"),
            None => "bounds=unreadable".to_owned(),
        };
        let label_str = if title.is_empty() {
            String::new()
        } else {
            format!(" \"{title}\"")
        };
        let opts_str = if options.is_empty() {
            String::new()
        } else {
            format!(" options=[{}]", options.join(", "))
        };
        let desc = format!("{role}{label_str} {bounds_str}{opts_str}");

        let rung = if matches!(role.as_str(), "AXPopUpButton" | "AXComboBox" | "AXSlider") {
            "set_value"
        } else if element_ptr.is_none()
            && !matches!(role.as_str(), "AXUnknown" | "AXWindow" | "AXGroup")
        {
            "element_token"
        } else if screen_point.is_some() {
            "zoom"
        } else {
            "foreground"
        };
        (desc, rung)
    }
}

/// Pre-flight check: if `(session_id, action_kind, target_cell)` already has
/// 2 consecutive zero-delta strikes, immediately return a hard `repeated_noop_blocked`
/// refusal `ToolResult`.
pub fn check_circuit_breaker(
    session_id: &str,
    action_kind: &str,
    target_cell: &str,
    pid: Option<i32>,
    window_id: Option<u32>,
    element_ptr: Option<usize>,
    screen_point: Option<(f64, f64)>,
) -> Option<ToolResult> {
    let key = NoopKey {
        session_id: session_id.to_owned(),
        action_kind: action_kind.to_owned(),
        target_cell: target_cell.to_owned(),
    };
    let strikes_and_detail = {
        let guard = store().lock().unwrap_or_else(|e| e.into_inner());
        guard
            .entries
            .get(&key)
            .filter(|e| e.strikes >= STRIKE_LIMIT)
            .map(|e| (e.strikes, e.last_detail.clone()))
    }?;

    let (hit_desc, escalation_rung) =
        describe_hit_target_and_escalation(pid, window_id, element_ptr, screen_point);
    let (strikes, last_detail) = strikes_and_detail;
    let message = format!(
        "{action_kind} blocked by 2-strike no-op circuit-breaker (`repeated_noop_blocked`): \
         {strikes} consecutive zero-delta calls on `{target_cell}` ({last_detail}). \
         Hit-tested target: {hit_desc}. Escalate instead of repeating the same call: \
         recommended rung `{escalation_rung}` (use `element_token` / `match_label`, `set_value` \
         for popups/sliders, `zoom` to inspect exact pixels, or `delivery_mode:\"foreground\"`)."
    );
    Some(
        ToolResult::error(message).with_structured(serde_json::json!({
            "code": "repeated_noop_blocked",
            "effect": "refused",
            "strikes": strikes,
            "action": action_kind,
            "target": target_cell,
            "hit_element": hit_desc,
            "escalation": {
                "recommended": escalation_rung,
                "reason": "2 consecutive zero-delta calls on the identical target produced no UI change"
            }
        })),
    )
}

/// Record the outcome of an action on `(session_id, action_kind, target_cell)`.
/// - `zero_delta == true`: increments consecutive strike count.
/// - `zero_delta == false`: resets consecutive strike count (and clears any prior strike on this target).
pub fn record_outcome(
    session_id: &str,
    action_kind: &str,
    target_cell: &str,
    zero_delta: bool,
    detail: impl Into<String>,
) {
    let mut guard = store().lock().unwrap_or_else(|e| e.into_inner());
    guard.seq = guard.seq.wrapping_add(1);
    let seq = guard.seq;
    let key = NoopKey {
        session_id: session_id.to_owned(),
        action_kind: action_kind.to_owned(),
        target_cell: target_cell.to_owned(),
    };

    if !zero_delta {
        guard.entries.remove(&key);
        return;
    }

    if guard.entries.len() >= MAX_TRACKED_KEYS && !guard.entries.contains_key(&key) {
        if let Some(oldest_key) = guard
            .entries
            .iter()
            .min_by_key(|(_, v)| v.updated_seq)
            .map(|(k, _)| k.clone())
        {
            guard.entries.remove(&oldest_key);
        }
    }

    let detail_str = detail.into();
    match guard.entries.get_mut(&key) {
        Some(entry) => {
            entry.strikes = entry.strikes.saturating_add(1);
            entry.last_detail = detail_str;
            entry.updated_seq = seq;
        }
        None => {
            guard.entries.insert(
                key,
                NoopEntry {
                    strikes: 1,
                    last_detail: detail_str,
                    updated_seq: seq,
                },
            );
        }
    }
}
