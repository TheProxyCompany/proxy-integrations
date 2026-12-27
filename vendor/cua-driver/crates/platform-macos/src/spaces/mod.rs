//! macOS Space lifecycle manager (`SpaceManager`) for multi-Space Computer Use.
//!
//! Provides `list_spaces`, `create_space`, `move_window_to_space`,
//! `switch_space`, and `destroy_space` on macOS 27 with SIP enabled.
//! Background input (`click`, `scroll`, `drag`, `type_text`) never switches
//! Spaces; only an explicit `switch_space` call changes the visible Space.

mod lifecycle;
mod types;

pub use types::{
    CreateSpaceMode, CreateSpaceOptions, CreatedSpaceInfo, DestroySpaceOutcome, DisplaySpacesInfo,
    ManagedSpacesSnapshot, MoveWindowOutcome, MoveWindowRequest, SpaceError, SpaceInfo,
    SpaceWindowSummary, SwitchSpaceOutcome,
};

use core_foundation::{
    array::CFArray,
    base::{CFTypeRef, TCFType},
    dictionary::CFDictionary,
    string::CFString,
};
use std::collections::HashMap;
use std::ffi::c_void;
use std::time::Duration;

use lifecycle::{
    copy_managed_spaces_fn, create_fullscreen_window_space, create_mission_control_desktop_space,
    create_virtual_display_space, is_own_pid, is_pid_alive, move_windows_fn, poll_active_space,
    poll_space_absent, poll_window_in_space, registry, send_ctrl_arrow_hid, session_keys_match,
    set_ax_window_frame, set_ax_window_fullscreen, set_ax_window_position, set_current_space_fn,
    sym_fn, ShowHideSpacesFn, SpaceDestroyFn,
};
use types::{cf_u64_array, parse_display_spaces, post_sls_window_move, resolve_target_window};

impl SpaceInfo {
    fn fullscreen_owner(&self) -> Option<i32> {
        self.fullscreen_pid.filter(|pid| *pid > 0).or_else(|| {
            crate::windows::window_info_by_id(self.fullscreen_window_id?).map(|w| w.pid)
        })
    }

    fn fullscreen_to_exit(&self) -> Result<Option<(i32, u32)>, SpaceError> {
        if self.raw_type != 4 || self.agent_created {
            return Ok(None);
        }
        let space_id = self.space_id;
        let owner = self.fullscreen_owner();
        if owner.is_some_and(is_own_pid) {
            return Err(SpaceError::InvalidTarget(format!(
                "Refusing to destroy native FullScreen space_id {space_id} owned by Cua Driver's own process (pid {}).",
                std::process::id()
            )));
        }
        owner
            .zip(self.fullscreen_window_id)
            .map(Some)
            .ok_or_else(|| {
                SpaceError::OperationFailed(format!(
                    "Cannot identify the FullScreen window for space_id {space_id}."
                ))
            })
    }
}

fn remove_virtual_space_entry(space_id: u64) -> Option<lifecycle::VirtualDisplayEntry> {
    let mut reg = registry()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let entry = reg.virtual_spaces.remove(&space_id)?;
    reg.session_spaces.retain(|_, sid| *sid != space_id);
    Some(entry)
}

pub struct SpaceManager;

impl SpaceManager {
    pub fn is_available() -> bool {
        crate::input::skylight::main_connection_id().is_some() && copy_managed_spaces_fn().is_some()
    }

    pub fn bind_session_space(session_key: &str, space_id: u64) {
        let trimmed = session_key.trim();
        if !trimmed.is_empty() && space_id != 0 {
            let mut reg = registry()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            reg.session_spaces.insert(trimmed.to_owned(), space_id);
            if let Some(entry) = reg.virtual_spaces.get_mut(&space_id) {
                entry.last_active_at = std::time::Instant::now();
            }
        }
    }

    pub fn session_space(session_key: &str) -> Option<u64> {
        let trimmed = session_key.trim();
        if trimmed.is_empty() {
            return None;
        }
        let mut reg = registry()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let sid = reg.session_spaces.get(trimmed).copied().or_else(|| {
            reg.session_spaces
                .iter()
                .find(|(k, _)| session_keys_match(k, trimmed))
                .map(|(_, &sid)| sid)
        })?;
        if let Some(entry) = reg.virtual_spaces.get_mut(&sid) {
            entry.last_active_at = std::time::Instant::now();
        }
        Some(sid)
    }

    /// The virtual display behind the Space bound to `session_key`, if any.
    pub fn session_display_id(session_key: &str) -> Option<u32> {
        let trimmed = session_key.trim();
        if trimmed.is_empty() {
            return None;
        }
        let mut reg = registry()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let space_id = reg.session_spaces.get(trimmed).copied().or_else(|| {
            reg.session_spaces
                .iter()
                .find(|(k, _)| session_keys_match(k, trimmed))
                .map(|(_, &sid)| sid)
        })?;
        let entry = reg.virtual_spaces.get_mut(&space_id)?;
        entry.last_active_at = std::time::Instant::now();
        Some(entry.cg_display_id)
    }

    pub fn touch_session_space(session_key: &str) {
        let trimmed = session_key.trim();
        if trimmed.is_empty() {
            return;
        }
        let mut reg = registry()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = std::time::Instant::now();
        let bound_sids: Vec<u64> = reg
            .session_spaces
            .iter()
            .filter(|(k, _)| session_keys_match(k, trimmed))
            .map(|(_, &sid)| sid)
            .collect();
        for (sid, entry) in &mut reg.virtual_spaces {
            if bound_sids.contains(sid)
                || entry
                    .owner_session
                    .as_deref()
                    .is_some_and(|owner| session_keys_match(owner, trimmed))
            {
                entry.last_active_at = now;
            }
        }
    }

    pub fn has_active_virtual_displays() -> bool {
        !registry()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .virtual_spaces
            .is_empty()
    }

    pub fn cleanup_session_space(session_key: &str) {
        let trimmed = session_key.trim();
        if trimmed.is_empty() {
            return;
        }
        let owned_virtual_sids: Vec<u64> = {
            let mut reg = registry()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut bound_sids = Vec::new();
            reg.session_spaces.retain(|k, sid| {
                if session_keys_match(k, trimmed) {
                    bound_sids.push(*sid);
                    false
                } else {
                    true
                }
            });
            let mut sids: Vec<u64> = reg
                .virtual_spaces
                .iter()
                .filter(|(sid, entry)| {
                    let owned = entry
                        .owner_session
                        .as_deref()
                        .is_some_and(|owner| session_keys_match(owner, trimmed))
                        || bound_sids.contains(sid);
                    owned && !reg.session_spaces.values().any(|other| other == *sid)
                })
                .map(|(&sid, _)| sid)
                .collect();
            sids.sort_unstable();
            sids.dedup();
            sids
        };
        for sid in owned_virtual_sids {
            let _ = Self::destroy_space(sid);
            let mut reg = registry()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            reg.session_spaces.retain(|_, bound_sid| *bound_sid != sid);
            reg.virtual_spaces.remove(&sid);
        }
    }

    /// Reap any virtual display whose owning OS process exited or whose idle
    /// age exceeded `idle_ttl` across both `SpaceManager` and `cua_driver_core`.
    pub fn reap_stale_virtual_displays(idle_ttl: Duration) -> Vec<u64> {
        let stale_sids: Vec<u64> = {
            let reg = registry()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if reg.virtual_spaces.is_empty() {
                return Vec::new();
            }
            reg.virtual_spaces
                .iter()
                .filter_map(|(&sid, entry)| {
                    let pid_dead = entry.owner_pid.is_some_and(|pid| !is_pid_alive(pid));
                    let session_idle = entry
                        .owner_session
                        .as_deref()
                        .and_then(cua_driver_core::session::session_idle_duration);
                    let ttl_expired = entry.last_active_at.elapsed() >= idle_ttl
                        && session_idle.is_none_or(|d| d >= idle_ttl);
                    (pid_dead || ttl_expired).then_some(sid)
                })
                .collect()
        };
        for &sid in &stale_sids {
            let _ = Self::destroy_space(sid);
            let mut reg = registry()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            reg.session_spaces.retain(|_, bound_sid| *bound_sid != sid);
            reg.virtual_spaces.remove(&sid);
        }
        stale_sids
    }

    pub fn destroy_all_virtual_displays() -> Vec<u64> {
        let all_sids: Vec<u64> = {
            let reg = registry()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if reg.virtual_spaces.is_empty() {
                return Vec::new();
            }
            reg.virtual_spaces.keys().copied().collect()
        };
        for &sid in &all_sids {
            let _ = Self::destroy_space(sid);
            let mut reg = registry()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            reg.session_spaces.retain(|_, bound_sid| *bound_sid != sid);
            reg.virtual_spaces.remove(&sid);
        }
        all_sids
    }

    pub fn list_spaces(session_key: Option<&str>) -> ManagedSpacesSnapshot {
        let session_bound_space_id = session_key.and_then(Self::session_space);
        let (Some(cid), Some(copy_fn)) = (
            crate::input::skylight::main_connection_id(),
            copy_managed_spaces_fn(),
        ) else {
            return ManagedSpacesSnapshot {
                available: false,
                move_supported: false,
                active_space_id: None,
                session_bound_space_id,
                displays: Vec::new(),
            };
        };

        let active_space_id = crate::input::skylight::get_active_space();
        let all_wins = crate::windows::all_windows_with_space_snapshot().windows;
        let own_pid = std::process::id() as i32;
        let vmap: HashMap<u64, (u32, Option<String>)> = registry()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .virtual_spaces
            .iter()
            .map(|(&sid, e)| (sid, (e.cg_display_id, e.label.clone())))
            .collect();

        let arr_ptr = unsafe { copy_fn(cid) };
        if arr_ptr.is_null() {
            return ManagedSpacesSnapshot {
                available: false,
                move_supported: move_windows_fn().is_some(),
                active_space_id,
                session_bound_space_id,
                displays: Vec::new(),
            };
        }
        let raw_displays: CFArray<CFTypeRef> =
            unsafe { CFArray::wrap_under_create_rule(arr_ptr as _) };
        let dict_tid = CFDictionary::<*const c_void, *const c_void>::type_id();
        let mut displays = Vec::new();
        for d_item in raw_displays.iter() {
            if let Some(info) = parse_display_spaces(
                *d_item,
                dict_tid,
                active_space_id,
                own_pid,
                &all_wins,
                &vmap,
            ) {
                displays.push(info);
            }
        }

        let complete = !displays.is_empty() && displays.len() == raw_displays.len() as usize;
        ManagedSpacesSnapshot {
            available: complete,
            move_supported: move_windows_fn().is_some(),
            active_space_id,
            session_bound_space_id,
            displays: if complete { displays } else { Vec::new() },
        }
    }

    pub fn create_space(opts: CreateSpaceOptions) -> Result<CreatedSpaceInfo, SpaceError> {
        if !Self::is_available() {
            return Err(SpaceError::Unavailable);
        }
        let mut out = match opts.mode {
            CreateSpaceMode::VirtualDisplay => create_virtual_display_space(&opts)?,
            CreateSpaceMode::FullscreenWindow => create_fullscreen_window_space(&opts)?,
            CreateSpaceMode::MissionControlDesktop => create_mission_control_desktop_space(&opts)?,
        };
        if opts.bind_session {
            if let Some(ref sk) = opts.session_key {
                Self::bind_session_space(sk, out.space_id);
            }
        }
        if opts.mode != CreateSpaceMode::FullscreenWindow
            && (opts.window_id.is_some() || opts.pid.is_some() || opts.app_name.is_some())
        {
            let mv = Self::move_window_to_space(MoveWindowRequest {
                window_id: opts.window_id,
                pid: opts.pid,
                app_name: opts.app_name,
                target_space_id: out.space_id,
                session_key: opts.session_key,
                bind_session: opts.bind_session,
            })?;
            out.moved_window_id = Some(mv.window_id);
        }
        out.active_space_id = crate::input::skylight::get_active_space();
        Ok(out)
    }

    pub fn move_window_to_space(req: MoveWindowRequest) -> Result<MoveWindowOutcome, SpaceError> {
        let cid = crate::input::skylight::main_connection_id().ok_or(SpaceError::Unavailable)?;
        let win = resolve_target_window(req.window_id, req.pid, req.app_name.as_deref())?;
        if is_own_pid(win.pid) {
            return Err(SpaceError::InvalidTarget(
                "Refusing to relocate Cua Driver's own process window.".to_owned(),
            ));
        }
        let snap = Self::list_spaces(None);
        let target_space = snap
            .displays
            .iter()
            .flat_map(|d| d.spaces.iter())
            .find(|s| s.space_id == req.target_space_id)
            .ok_or_else(|| {
                SpaceError::InvalidTarget(format!(
                    "space_id {} not found; call list_spaces first.",
                    req.target_space_id
                ))
            })?;
        if target_space.raw_type == 4 && target_space.fullscreen_window_id != Some(win.window_id) {
            return Err(SpaceError::InvalidTarget(format!(
                "space_id {} is an exclusive FullScreen Space owned by window {:?}; move to a desktop or virtual_display Space instead.",
                req.target_space_id, target_space.fullscreen_window_id
            )));
        }

        let orig_active_space = crate::input::skylight::get_active_space();
        let orig_display_id = snap
            .displays
            .iter()
            .find(|d| orig_active_space.is_some() && d.current_space_id == orig_active_space)
            .map(|d| d.display_id.clone());
        let mut prev_spaces = win.space_ids.clone().unwrap_or_default();

        // Exit native Fullscreen before relocating to a desktop or virtual_display Space.
        let fullscreen_space_ids: Vec<u64> = snap
            .displays
            .iter()
            .flat_map(|d| d.spaces.iter())
            .filter(|s| s.raw_type == 4)
            .map(|s| s.space_id)
            .collect();
        let in_fullscreen_space = prev_spaces
            .iter()
            .any(|sid| fullscreen_space_ids.contains(sid));
        let is_ax_fullscreen = in_fullscreen_space
            || lifecycle::get_ax_window_fullscreen(win.pid, win.window_id) == Some(true);
        if is_ax_fullscreen {
            prev_spaces = lifecycle::exit_fullscreen_and_wait(
                cid,
                win.pid,
                win.window_id,
                orig_active_space,
                orig_display_id.as_deref(),
                &fullscreen_space_ids,
            )?;
        }

        let vbounds = registry()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .virtual_spaces
            .get(&req.target_space_id)
            .map(|e| e.bounds);

        post_sls_window_move(cid, win.window_id, req.target_space_id, &prev_spaces);
        let (mut verified, mut space_ids) =
            poll_window_in_space(win.window_id, req.target_space_id, 1500);

        if let Some([bx, by, bw, bh]) = vbounds {
            let cur_bounds =
                crate::windows::window_bounds_by_id(win.window_id).unwrap_or(win.bounds);
            let tx = bx + 80.0_f64.min((bw - 100.0).max(0.0));
            let ty = by + 60.0_f64.min((bh - 100.0).max(0.0));
            let size = if cur_bounds.width < 900.0
                || cur_bounds.height < 600.0
                || cur_bounds.width > bw
                || cur_bounds.height > bh
            {
                let tw = cur_bounds.width.max(1280.0).min((bw - 100.0).max(800.0));
                let th = cur_bounds.height.max(800.0).min((bh - 80.0).max(600.0));
                Some((tw, th))
            } else {
                None
            };
            let _ = set_ax_window_frame(win.pid, win.window_id, tx, ty, size);
            if !verified {
                let (v2, s2) = poll_window_in_space(win.window_id, req.target_space_id, 500);
                verified = v2;
                space_ids = s2;
            }
        } else if prev_spaces.iter().any(|sid| {
            snap.displays
                .iter()
                .any(|d| d.is_virtual_agent_display && d.spaces.iter().any(|s| s.space_id == *sid))
        }) {
            let _ = set_ax_window_position(win.pid, win.window_id, 120.0, 120.0);
        }
        if !verified {
            return Err(SpaceError::OperationFailed(format!(
                "Failed to move window {} (\"{}\", {}) from {:?} to target space_id {} (observed space_ids={:?}, verified=false).",
                win.window_id, win.title, win.app_name, prev_spaces, req.target_space_id, space_ids
            )));
        }
        if req.bind_session {
            if let Some(ref sk) = req.session_key {
                Self::bind_session_space(sk, req.target_space_id);
            }
        }
        Ok(MoveWindowOutcome {
            window_id: win.window_id,
            pid: win.pid,
            app_name: win.app_name,
            title: win.title,
            previous_space_ids: prev_spaces,
            space_ids,
            target_space_id: req.target_space_id,
            verified,
            active_space_id: crate::input::skylight::get_active_space(),
        })
    }

    pub fn switch_space(target_space_id: u64) -> Result<SwitchSpaceOutcome, SpaceError> {
        let cid = crate::input::skylight::main_connection_id().ok_or(SpaceError::Unavailable)?;
        let snap = Self::list_spaces(None);
        let (disp, target) = snap
            .displays
            .iter()
            .find_map(|d| {
                d.spaces
                    .iter()
                    .find(|s| s.space_id == target_space_id)
                    .map(|s| (d, s))
            })
            .ok_or_else(|| {
                SpaceError::InvalidTarget(format!("space_id {target_space_id} not found."))
            })?;
        let previous_space_id = disp.current_space_id.or(snap.active_space_id);
        if target.current_on_display {
            return Ok(SwitchSpaceOutcome {
                previous_space_id,
                active_space_id: Some(target_space_id),
                target_space_id,
                already_active: true,
                method: "already_current".to_owned(),
                verified: true,
            });
        }

        let mut method = "SLSManagedDisplaySetCurrentSpace".to_owned();
        if let Some(set_fn) = set_current_space_fn() {
            let d_cf = CFString::new(&disp.display_id);
            unsafe {
                if let Some(prev) = previous_space_id {
                    if let Some(hide_fn) = sym_fn::<ShowHideSpacesFn>(b"SLSHideSpaces\0", None) {
                        let arr = cf_u64_array(&[prev]);
                        let _ = hide_fn(cid, arr.as_concrete_TypeRef() as *const c_void);
                    }
                }
                if let Some(show_fn) = sym_fn::<ShowHideSpacesFn>(b"SLSShowSpaces\0", None) {
                    let arr = cf_u64_array(&[target_space_id]);
                    let _ = show_fn(cid, arr.as_concrete_TypeRef() as *const c_void);
                }
                let _ = set_fn(
                    cid,
                    d_cf.as_concrete_TypeRef() as *const c_void,
                    target_space_id,
                );
            }
            if poll_active_space(target_space_id, 180) {
                return Ok(SwitchSpaceOutcome {
                    previous_space_id,
                    active_space_id: crate::input::skylight::get_active_space(),
                    target_space_id,
                    already_active: false,
                    method,
                    verified: true,
                });
            }
        }

        if target.raw_type == 4 {
            if let (Some(fpid), Some(fwid)) = (
                target.fullscreen_owner().filter(|pid| !is_own_pid(*pid)),
                target.fullscreen_window_id,
            ) {
                method = "fullscreen_owner_activation".to_owned();
                let _ = crate::input::skylight::set_front_process_persistently(fpid, fwid);
                let verified = poll_active_space(target_space_id, 700);
                return Ok(SwitchSpaceOutcome {
                    previous_space_id,
                    active_space_id: crate::input::skylight::get_active_space(),
                    target_space_id,
                    already_active: false,
                    method,
                    verified,
                });
            }
        }

        if let Some(cur_idx) = disp
            .spaces
            .iter()
            .find(|s| Some(s.space_id) == disp.current_space_id)
            .map(|s| s.index)
        {
            method = "mission_control_shortcut".to_owned();
            let delta = target.index as isize - cur_idx as isize;
            let key_code: u16 = if delta > 0 { 124 } else { 123 };
            for _ in 0..delta.unsigned_abs().min(16) {
                send_ctrl_arrow_hid(key_code);
                std::thread::sleep(Duration::from_millis(320));
            }
        }
        let verified = poll_active_space(target_space_id, 450);
        Ok(SwitchSpaceOutcome {
            previous_space_id,
            active_space_id: crate::input::skylight::get_active_space(),
            target_space_id,
            already_active: false,
            method,
            verified,
        })
    }

    pub fn destroy_space(space_id: u64) -> Result<DestroySpaceOutcome, SpaceError> {
        let Some(cid) = crate::input::skylight::main_connection_id() else {
            if let Some(entry) = remove_virtual_space_entry(space_id) {
                drop(entry);
                return Ok(DestroySpaceOutcome {
                    space_id,
                    evacuated_window_ids: Vec::new(),
                    method: "virtual_display_release".to_owned(),
                    verified: true,
                    active_space_id: None,
                });
            }
            return Err(SpaceError::Unavailable);
        };
        let snap = Self::list_spaces(None);
        let fallback_space = snap
            .displays
            .iter()
            .filter(|d| !d.is_virtual_agent_display)
            .flat_map(|d| d.spaces.iter())
            .find(|s| s.raw_type == 0 && s.space_id != space_id)
            .map(|s| s.space_id);
        let target_info = snap
            .displays
            .iter()
            .flat_map(|d| d.spaces.iter())
            .find(|s| s.space_id == space_id);

        let fullscreen = target_info
            .map(SpaceInfo::fullscreen_to_exit)
            .transpose()?
            .flatten();

        let mut evacuated = Vec::new();
        if let (Some(info), Some(dest_sid)) = (target_info, fallback_space) {
            for w in &info.windows {
                if is_own_pid(w.pid)
                    || w.space_ids.len() > 1
                    || fullscreen.is_some_and(|(_, wid)| wid == w.window_id)
                {
                    continue;
                }
                post_sls_window_move(cid, w.window_id, dest_sid, &[space_id]);
                let _ = set_ax_window_position(w.pid, w.window_id, 120.0, 120.0);
                evacuated.push(w.window_id);
            }
        }

        if let Some((pid, wid)) = fullscreen {
            if !set_ax_window_fullscreen(pid, wid, false) || !poll_space_absent(space_id, 1500) {
                return Err(SpaceError::OperationFailed(format!(
                    "Failed to exit FullScreen on window {wid} (pid {pid}) for space_id {space_id}."
                )));
            }
            registry()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .session_spaces
                .retain(|_, sid| *sid != space_id);
            return Ok(DestroySpaceOutcome {
                space_id,
                evacuated_window_ids: evacuated,
                method: "exit_fullscreen_window".to_owned(),
                verified: true,
                active_space_id: crate::input::skylight::get_active_space(),
            });
        }

        if let Some(entry) = remove_virtual_space_entry(space_id) {
            drop(entry);
            let verified = poll_space_absent(space_id, 900);
            return Ok(DestroySpaceOutcome {
                space_id,
                evacuated_window_ids: evacuated,
                method: "virtual_display_release".to_owned(),
                verified,
                active_space_id: crate::input::skylight::get_active_space(),
            });
        }

        if !snap.available {
            return Err(SpaceError::Unavailable);
        }
        if target_info.is_none_or(|s| s.agent_created) {
            return Err(SpaceError::InvalidTarget(format!(
                "space_id {space_id} does not exist."
            )));
        }
        if let Some(destroy_fn) = unsafe { sym_fn::<SpaceDestroyFn>(b"SLSSpaceDestroy\0", None) } {
            let _ = unsafe { destroy_fn(cid, space_id) };
        }
        let verified = poll_space_absent(space_id, 400);
        if !verified {
            return Err(SpaceError::OperationFailed(format!(
                "macOS Dock retained system-managed desktop space_id {space_id} under SIP; agent-created virtual_display and fullscreen_window Spaces support full in-process teardown."
            )));
        }
        registry()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .session_spaces
            .retain(|_, sid| *sid != space_id);
        Ok(DestroySpaceOutcome {
            space_id,
            evacuated_window_ids: evacuated,
            method: "SLSSpaceDestroy".to_owned(),
            verified,
            active_space_id: crate::input::skylight::get_active_space(),
        })
    }

    pub fn pid_window_ids(pid: i32) -> std::collections::HashSet<u32> {
        crate::windows::pid_windows_with_space_snapshot(pid, false)
            .windows
            .into_iter()
            .map(|w| w.window_id)
            .collect()
    }

    /// Move newly created top-level windows of `pid` (not in `before`) into the
    /// Space bound to `session_key`, polling up to `wait`. No-op if unbound.
    pub fn adopt_new_windows(
        session_key: Option<&str>,
        pid: i32,
        before: &std::collections::HashSet<u32>,
        wait: Duration,
    ) -> Vec<u32> {
        let Some(sk) = session_key.map(str::trim).filter(|s| !s.is_empty()) else {
            return Vec::new();
        };
        let Some(target_space_id) = Self::session_space(sk) else {
            return Vec::new();
        };
        let deadline = std::time::Instant::now() + wait;
        loop {
            let candidates: Vec<u32> = crate::windows::pid_windows_with_space_snapshot(pid, false)
                .windows
                .into_iter()
                .filter(|w| {
                    w.layer == 0
                        && w.bounds.width >= 2.0
                        && w.bounds.height >= 2.0
                        && !before.contains(&w.window_id)
                        && w.space_ids
                            .as_deref()
                            .is_none_or(|ids| !ids.contains(&target_space_id))
                })
                .map(|w| w.window_id)
                .collect();
            if !candidates.is_empty() {
                let mut moved = Vec::with_capacity(candidates.len());
                for wid in candidates {
                    if Self::move_window_to_space(MoveWindowRequest {
                        window_id: Some(wid),
                        pid: Some(pid),
                        app_name: None,
                        target_space_id,
                        session_key: Some(sk.to_owned()),
                        bind_session: false,
                    })
                    .is_ok()
                    {
                        moved.push(wid);
                    }
                }
                if !moved.is_empty() {
                    return moved;
                }
            }
            if std::time::Instant::now() >= deadline {
                return Vec::new();
            }
            std::thread::sleep(Duration::from_millis(80));
        }
    }
}

pub fn is_window_on_virtual_display(window_id: u32) -> bool {
    let virtual_space_ids: Vec<u64> = {
        let reg = registry()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if reg.virtual_spaces.is_empty() {
            return false;
        }
        reg.virtual_spaces.keys().copied().collect()
    };
    let Some(q) = crate::input::skylight::SpaceQuery::new() else {
        return false;
    };
    let Some(space_ids) = q.window_space_ids(window_id) else {
        return false;
    };
    space_ids.iter().any(|sid| virtual_space_ids.contains(sid))
}
