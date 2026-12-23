//! Data types and `CFDictionary` parsing helpers for macOS `SpaceManager`.

use core_foundation::{
    array::CFArray,
    base::{CFGetTypeID, CFTypeRef, TCFType},
    dictionary::CFDictionary,
    number::CFNumber,
    string::CFString,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::ffi::c_void;

use crate::windows::WindowInfo;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpaceWindowSummary {
    pub window_id: u32,
    pub pid: i32,
    pub app_name: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub space_ids: Vec<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpaceInfo {
    pub space_id: u64,
    pub index: usize,
    pub display_id: String,
    pub space_type: String,
    pub raw_type: i64,
    pub active: bool,
    pub current_on_display: bool,
    pub agent_created: bool,
    pub label: Option<String>,
    pub virtual_display_id: Option<u32>,
    pub fullscreen_window_id: Option<u32>,
    pub fullscreen_pid: Option<i32>,
    pub fullscreen_app_name: Option<String>,
    pub window_ids: Vec<u32>,
    pub windows: Vec<SpaceWindowSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DisplaySpacesInfo {
    pub display_id: String,
    pub current_space_id: Option<u64>,
    pub is_virtual_agent_display: bool,
    pub spaces: Vec<SpaceInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManagedSpacesSnapshot {
    pub available: bool,
    #[serde(default)]
    pub window_inventory_complete: bool,
    pub move_supported: bool,
    pub active_space_id: Option<u64>,
    pub session_bound_space_id: Option<u64>,
    pub displays: Vec<DisplaySpacesInfo>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CreateSpaceMode {
    VirtualDisplay,
    FullscreenWindow,
    MissionControlDesktop,
}

#[derive(Debug, Clone)]
pub struct CreateSpaceOptions {
    pub mode: CreateSpaceMode,
    pub label: Option<String>,
    pub width: u32,
    pub height: u32,
    pub window_id: Option<u32>,
    pub pid: Option<i32>,
    pub app_name: Option<String>,
    pub session_key: Option<String>,
    pub bind_session: bool,
    pub allow_foreground_exit: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct CreatedSpaceInfo {
    pub space_id: u64,
    pub display_id: String,
    pub mode: String,
    pub virtual_display_id: Option<u32>,
    pub bounds: Option<[f64; 4]>,
    pub label: Option<String>,
    pub moved_window_id: Option<u32>,
    pub active_space_id: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct MoveWindowRequest {
    pub window_id: Option<u32>,
    pub pid: Option<i32>,
    pub app_name: Option<String>,
    pub target_space_id: u64,
    pub session_key: Option<String>,
    pub bind_session: bool,
    pub allow_foreground_exit: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct MoveWindowOutcome {
    pub window_id: u32,
    pub pid: i32,
    pub app_name: String,
    pub title: String,
    pub previous_space_ids: Vec<u64>,
    pub space_ids: Vec<u64>,
    pub target_space_id: u64,
    pub verified: bool,
    pub active_space_id: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SwitchSpaceOutcome {
    pub previous_space_id: Option<u64>,
    pub active_space_id: Option<u64>,
    pub target_space_id: u64,
    pub already_active: bool,
    pub method: String,
    pub verified: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct DestroySpaceOutcome {
    pub space_id: u64,
    pub evacuated_window_ids: Vec<u32>,
    pub unverified_placement_window_ids: Vec<u32>,
    pub failed_evacuation_window_ids: Vec<u32>,
    pub multi_space_skipped_window_ids: Vec<u32>,
    pub window_inventory_complete: bool,
    pub space_removed: bool,
    pub method: String,
    pub verified: bool,
    pub active_space_id: Option<u64>,
}

#[derive(Debug, thiserror::Error)]
pub enum SpaceError {
    #[error("SkyLight Space SPI is unavailable on this macOS host")]
    Unavailable,
    #[error("All virtual displays are in use")]
    Busy,
    #[error("All {max_displays} virtual displays are in use and the FIFO wait queue is full ({max_waiters} waiters)")]
    QueueFull {
        max_displays: usize,
        max_waiters: usize,
    },
    #[error("Timed out after {waited_secs}s waiting in the virtual display FIFO queue ({max_displays} displays in use)")]
    WaitTimeout {
        max_displays: usize,
        waited_secs: u64,
    },
    #[error("Window {window_id} is in native fullscreen; a background move cannot take it out of fullscreen")]
    WindowInNativeFullscreen {
        window_id: u32,
        pid: i32,
        space_id: Option<u64>,
    },
    #[error("{0}")]
    InvalidTarget(String),
    #[error("{0}")]
    OperationFailed(String),
}

pub(super) fn cf_u64_array(ids: &[u64]) -> CFArray<CFTypeRef> {
    let nums: Vec<CFNumber> = ids.iter().map(|&id| CFNumber::from(id as i64)).collect();
    let ptrs: Vec<*const c_void> = nums
        .iter()
        .map(|n| n.as_concrete_TypeRef() as *const c_void)
        .collect();
    CFArray::<CFTypeRef>::from_copyable(&ptrs)
}

pub(super) fn cf_dict_str(d: &CFDictionary<*const c_void, *const c_void>, key: &str) -> String {
    let k = CFString::new(key);
    d.find(k.as_concrete_TypeRef() as *const c_void)
        .and_then(|v| unsafe {
            let v = *v;
            (CFGetTypeID(v) == CFString::type_id())
                .then(|| CFString::wrap_under_get_rule(v as _).to_string())
        })
        .unwrap_or_default()
}

pub(super) fn cf_dict_i64(
    d: &CFDictionary<*const c_void, *const c_void>,
    key: &str,
) -> Option<i64> {
    let k = CFString::new(key);
    d.find(k.as_concrete_TypeRef() as *const c_void)
        .and_then(|v| unsafe {
            let v = *v;
            (CFGetTypeID(v) == CFNumber::type_id())
                .then(|| CFNumber::wrap_under_get_rule(v as _).to_i64())
                .flatten()
        })
}

pub(super) fn cf_dict_u64(
    d: &CFDictionary<*const c_void, *const c_void>,
    key: &str,
) -> Option<u64> {
    cf_dict_i64(d, key)
        .and_then(|v| u64::try_from(v).ok())
        .filter(|&v| v != 0)
}

pub(super) fn cf_dict_subdict(
    d: &CFDictionary<*const c_void, *const c_void>,
    key: &str,
) -> Option<CFDictionary<*const c_void, *const c_void>> {
    let k = CFString::new(key);
    d.find(k.as_concrete_TypeRef() as *const c_void)
        .and_then(|v| unsafe {
            let v = *v;
            (CFGetTypeID(v) == CFDictionary::<*const c_void, *const c_void>::type_id())
                .then(|| CFDictionary::wrap_under_get_rule(v as _))
        })
}

pub(super) fn cf_dict_array(
    d: &CFDictionary<*const c_void, *const c_void>,
    key: &str,
) -> Option<CFArray<CFTypeRef>> {
    let k = CFString::new(key);
    d.find(k.as_concrete_TypeRef() as *const c_void)
        .and_then(|v| unsafe {
            let v = *v;
            (CFGetTypeID(v) == CFArray::<CFTypeRef>::type_id())
                .then(|| CFArray::wrap_under_get_rule(v as _))
        })
}

pub(super) fn extract_tile_app_name(
    s_dict: &CFDictionary<*const c_void, *const c_void>,
) -> Option<String> {
    let direct = cf_dict_str(s_dict, "appName");
    if !direct.is_empty() {
        return Some(direct);
    }
    let mgr = cf_dict_subdict(s_dict, "TileLayoutManager")?;
    let tiles = cf_dict_array(&mgr, "TileSpaces")?;
    let first = *tiles.get(0)?;
    if unsafe { CFGetTypeID(first) } != CFDictionary::<*const c_void, *const c_void>::type_id() {
        return None;
    }
    let td: CFDictionary<*const c_void, *const c_void> =
        unsafe { CFDictionary::wrap_under_get_rule(first as _) };
    let name = cf_dict_str(&td, "appName");
    (!name.is_empty()).then_some(name)
}

pub(super) fn parse_display_spaces(
    d_ptr: CFTypeRef,
    dict_tid: core_foundation::base::CFTypeID,
    active_space_id: Option<u64>,
    own_pid: i32,
    all_wins: &[WindowInfo],
    vmap: &HashMap<u64, (u32, Option<String>)>,
) -> Option<DisplaySpacesInfo> {
    if unsafe { CFGetTypeID(d_ptr) } != dict_tid {
        return None;
    }
    let d_dict: CFDictionary<*const c_void, *const c_void> =
        unsafe { CFDictionary::wrap_under_get_rule(d_ptr as _) };
    let display_id = cf_dict_str(&d_dict, "Display Identifier");
    let current_space_id = cf_dict_subdict(&d_dict, "Current Space")
        .and_then(|cs| cf_dict_u64(&cs, "id64").or_else(|| cf_dict_u64(&cs, "ManagedSpaceID")));

    let mut spaces = Vec::new();
    if let Some(s_arr) = cf_dict_array(&d_dict, "Spaces") {
        for (idx, s_item) in s_arr.iter().enumerate() {
            let s_ptr = *s_item;
            if unsafe { CFGetTypeID(s_ptr) } != dict_tid {
                continue;
            }
            let s_dict: CFDictionary<*const c_void, *const c_void> =
                unsafe { CFDictionary::wrap_under_get_rule(s_ptr as _) };
            let Some(space_id) =
                cf_dict_u64(&s_dict, "id64").or_else(|| cf_dict_u64(&s_dict, "ManagedSpaceID"))
            else {
                continue;
            };
            let raw_type = cf_dict_i64(&s_dict, "type").unwrap_or(0);
            let vinfo = vmap.get(&space_id);
            let space_type = if vinfo.is_some() {
                "virtual_display"
            } else {
                match raw_type {
                    0 => "desktop",
                    4 => "fullscreen",
                    5 => "tiled",
                    _ => "system",
                }
            }
            .to_owned();
            let fs_wid = cf_dict_u64(&s_dict, "fs_wid").and_then(|v| u32::try_from(v).ok());
            let fs_pid = cf_dict_i64(&s_dict, "pid").and_then(|v| i32::try_from(v).ok());
            let fs_app = extract_tile_app_name(&s_dict);
            let wins: Vec<SpaceWindowSummary> = all_wins
                .iter()
                .filter(|w| {
                    w.pid != own_pid
                        && w.space_ids
                            .as_deref()
                            .is_some_and(|ids| ids.contains(&space_id))
                })
                .map(|w| SpaceWindowSummary {
                    window_id: w.window_id,
                    pid: w.pid,
                    app_name: w.app_name.clone(),
                    title: w.title.clone(),
                    space_ids: w.space_ids.clone().unwrap_or_default(),
                })
                .collect();
            let window_ids = wins.iter().map(|w| w.window_id).collect();
            spaces.push(SpaceInfo {
                space_id,
                index: idx + 1,
                display_id: display_id.clone(),
                space_type,
                raw_type,
                active: active_space_id == Some(space_id),
                current_on_display: current_space_id == Some(space_id),
                agent_created: vinfo.is_some(),
                label: vinfo.and_then(|(_, l)| l.clone()),
                virtual_display_id: vinfo.map(|(id, _)| *id),
                fullscreen_window_id: fs_wid,
                fullscreen_pid: fs_pid,
                fullscreen_app_name: fs_app,
                window_ids,
                windows: wins,
            });
        }
    }
    let is_virtual = spaces.iter().any(|s| s.agent_created);
    Some(DisplaySpacesInfo {
        display_id,
        current_space_id,
        is_virtual_agent_display: is_virtual,
        spaces,
    })
}

pub(super) fn resolve_target_window(
    window_id: Option<u32>,
    pid: Option<i32>,
    app_name: Option<&str>,
) -> Result<WindowInfo, SpaceError> {
    let all = crate::windows::all_windows_with_space_snapshot().windows;
    if let Some(wid) = window_id {
        return all
            .into_iter()
            .find(|w| w.window_id == wid)
            .or_else(|| crate::windows::window_info_by_id(wid))
            .filter(|w| pid.is_none_or(|expected| w.pid == expected))
            .ok_or_else(|| SpaceError::InvalidTarget(format!("window_id {wid} not found.")));
    }
    all.into_iter()
        .filter(|w| w.layer == 0 && w.bounds.width >= 2.0 && w.bounds.height >= 2.0)
        .filter(|w| pid.is_none_or(|p| w.pid == p))
        .filter(|w| {
            app_name.is_none_or(|f| {
                let bid = crate::apps::bundle_id_for_pid(w.pid);
                cua_driver_core::tool_args::app_filter_matches(f, &w.app_name, bid.as_deref())
            })
        })
        .max_by_key(|w| (w.is_on_screen, w.z_index))
        .ok_or_else(|| {
            SpaceError::InvalidTarget(
                "No matching layer-0 window found for window_id/pid/app_name.".to_owned(),
            )
        })
}

pub(super) fn post_sls_window_move(
    cid: u32,
    wid: u32,
    target_space_id: u64,
    prev_spaces: &[u64],
    deadline: Option<std::time::Instant>,
) -> Result<Vec<u64>, SpaceError> {
    use super::lifecycle::{
        move_windows_fn, sym_fn, AddWindowsToSpacesFn, RemoveWindowsFromSpacesFn,
    };
    let limit = std::time::Instant::now() + std::time::Duration::from_millis(1500);
    let deadline = deadline.map_or(limit, |end| end.min(limit));
    if std::time::Instant::now() >= deadline {
        return Err(SpaceError::OperationFailed(format!(
            "Window {wid} move deadline expired"
        )));
    }
    let w_num = CFNumber::from(wid as i64);
    let w_arr =
        CFArray::<CFTypeRef>::from_copyable(&[w_num.as_concrete_TypeRef() as *const c_void]);
    if let Some(mv) = move_windows_fn() {
        unsafe {
            mv(
                cid,
                w_arr.as_concrete_TypeRef() as *const c_void,
                target_space_id,
            )
        };
    }
    unsafe {
        if let Some(add) = sym_fn::<AddWindowsToSpacesFn>(b"SLSAddWindowsToSpaces\0", None) {
            let s_arr = cf_u64_array(&[target_space_id]);
            add(
                cid,
                w_arr.as_concrete_TypeRef() as *const c_void,
                s_arr.as_concrete_TypeRef() as *const c_void,
            );
        }
        let (present, observed) = super::poll_window_in_space(wid, target_space_id, deadline);
        if !present {
            return Err(SpaceError::OperationFailed(format!(
                "Window {wid} did not arrive in Space {target_space_id} (observed {observed:?})"
            )));
        }
        let stale: Vec<u64> = prev_spaces
            .iter()
            .copied()
            .filter(|&s| s != target_space_id)
            .collect();
        if !stale.is_empty() {
            if let Some(rem) =
                sym_fn::<RemoveWindowsFromSpacesFn>(b"SLSRemoveWindowsFromSpaces\0", None)
            {
                let r_arr = cf_u64_array(&stale);
                rem(
                    cid,
                    w_arr.as_concrete_TypeRef() as *const c_void,
                    r_arr.as_concrete_TypeRef() as *const c_void,
                );
            }
        }
        Ok(observed)
    }
}
