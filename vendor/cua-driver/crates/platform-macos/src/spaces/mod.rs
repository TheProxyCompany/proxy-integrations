//! macOS Space lifecycle manager (`SpaceManager`) for multi-Space Computer Use.
//!
//! Provides `list_spaces`, `create_space`, `move_window_to_space`,
//! `switch_space`, and `destroy_space` on macOS 27 with SIP enabled.
//! Background input (`click`, `scroll`, `drag`, `type_text`) never switches
//! Spaces; only an explicit `switch_space` call changes the visible Space.

mod geometry;
mod lifecycle;
mod placement;
mod queue;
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
use std::time::{Duration, Instant};

use lifecycle::{
    copy_managed_spaces_fn, create_fullscreen_window_space, create_mission_control_desktop_space,
    is_pid_alive, move_windows_fn, poll_active_space, try_create_virtual_display_space, VirtualDisplayAttempt,
    poll_space_absent, poll_window_in_space, registry, send_ctrl_arrow_hid, session_keys_match,
    set_ax_window_fullscreen, set_current_space_fn, sym_fn, ShowHideSpacesFn, SpaceDestroyFn,
};
use placement::{
    clamp_window_frame, evacuate_window, nudge_window_into_display, place_window, EvacuationTarget,
    WindowEvacuation,
};
use types::{cf_u64_array, parse_display_spaces, post_sls_window_move, resolve_target_window};

pub struct SpaceManager;

enum Teardown {
    Requested,
    Resize,
    OwnerCleanup,
}

enum Removal {
    VirtualConfirmed,
    VirtualUnconfirmed,
    NonVirtual,
}

fn display_bounds(identifier: &str) -> Option<[f64; 4]> {
    let rect =
        core_graphics::display::CGDisplay::new(lifecycle::managed_display_id(identifier)?).bounds();
    Some([
        rect.origin.x,
        rect.origin.y,
        rect.size.width,
        rect.size.height,
    ])
}

impl SpaceManager {
    pub fn is_available() -> bool {
        crate::input::skylight::main_connection_id().is_some() && copy_managed_spaces_fn().is_some()
    }

    pub fn bind_session_space(session_key: &str, space_id: u64) {
        let Ok(owner) = lifecycle::owner_key(session_key) else {
            return;
        };
        if space_id != 0 {
            let mut reg = registry()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(entry) = reg.virtual_spaces.get_mut(&space_id) {
                if !entry
                    .owner_session
                    .as_deref()
                    .is_some_and(|key| session_keys_match(key, &owner))
                {
                    return;
                }
                entry.last_active_at = std::time::Instant::now();
            }
            reg.session_spaces.insert(owner.into_owned(), space_id);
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
        let owner = lifecycle::strip_runtime_session_prefix(trimmed);
        if (owner.starts_with("seat:") || owner.starts_with("cli:"))
            && cua_driver_core::session::recreates_on_next_call(trimmed, trimmed)
        {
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
                .filter(|(sid, entry)| match entry.owner_session.as_deref() {
                    Some(owner) => session_keys_match(owner, trimmed),
                    None => {
                        bound_sids.contains(sid)
                            && !reg.session_spaces.values().any(|other| other == *sid)
                    }
                })
                .map(|(&sid, _)| sid)
                .collect();
            sids.sort_unstable();
            sids.dedup();
            sids
        };
        for sid in owned_virtual_sids {
            let _ = Self::destroy_space(sid);
        }
    }

    pub fn reap_stale_virtual_displays() -> Vec<u64> {
        let _guard = lifecycle::virtual_display_lifecycle_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self::reap_stale_locked()
    }

    fn reap_stale_locked() -> Vec<u64> {
        let idle_ttl = Duration::from_secs(30 * 60);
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
                    if entry.owner_pid.is_some_and(|pid| !is_pid_alive(pid)) {
                        return Some(sid);
                    }
                    if entry
                        .owner_session
                        .as_deref()
                        .is_some_and(cua_driver_core::session::is_session_terminal)
                    {
                        return Some(sid);
                    }
                    let ttl_expired = entry.last_active_at.elapsed() >= idle_ttl
                        && !entry
                            .owner_session
                            .as_deref()
                            .is_some_and(cua_driver_core::session::has_session_activity);
                    ttl_expired.then_some(sid)
                })
                .collect()
        };
        stale_sids
            .into_iter()
            .filter(|&sid| {
                Self::destroy_locked(sid, Teardown::OwnerCleanup).is_ok_and(|out| out.space_removed)
            })
            .collect()
    }

    pub fn cleanup_process_spaces(pid: i32) {
        let owned: Vec<_> = registry()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .virtual_spaces
            .iter()
            .filter_map(|(&sid, entry)| (entry.owner_pid == Some(pid)).then_some(sid))
            .collect();
        for sid in owned {
            let _ = Self::destroy_space(sid);
        }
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
        all_sids
            .into_iter()
            .filter(|&sid| Self::destroy_space(sid).is_ok_and(|out| out.space_removed))
            .collect()
    }

    pub fn list_spaces(session_key: Option<&str>) -> ManagedSpacesSnapshot {
        Self::list_spaces_inner(session_key, true)
    }

    pub(super) fn list_spaces_without_windows() -> ManagedSpacesSnapshot {
        Self::list_spaces_inner(None, false)
    }

    fn list_spaces_inner(
        session_key: Option<&str>,
        include_windows: bool,
    ) -> ManagedSpacesSnapshot {
        let session_bound_space_id = session_key.and_then(Self::session_space);
        let (Some(cid), Some(copy_fn)) = (
            crate::input::skylight::main_connection_id(),
            copy_managed_spaces_fn(),
        ) else {
            return ManagedSpacesSnapshot {
                available: false,
                window_inventory_complete: false,
                move_supported: false,
                active_space_id: None,
                session_bound_space_id,
                displays: Vec::new(),
            };
        };

        let active_space_id = crate::input::skylight::get_active_space();
        let (all_wins, window_inventory_complete) = if include_windows {
            let inventory = crate::windows::all_windows_with_space_snapshot();
            (
                inventory.windows,
                inventory.list_available && inventory.space_membership_complete,
            )
        } else {
            (Vec::new(), false)
        };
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
                window_inventory_complete: false,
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

        ManagedSpacesSnapshot {
            available: true,
            window_inventory_complete,
            move_supported: move_windows_fn().is_some(),
            active_space_id,
            session_bound_space_id,
            displays,
        }
    }

    fn resolve_create_target(
        opts: &CreateSpaceOptions,
    ) -> Result<Option<(i32, u32)>, SpaceError> {
        if opts.mode != CreateSpaceMode::FullscreenWindow
            && (opts.window_id.is_some() || opts.pid.is_some() || opts.app_name.is_some())
        {
            let win = resolve_target_window(opts.window_id, opts.pid, opts.app_name.as_deref())?;
            if !opts.allow_foreground_exit {
                Self::check_fullscreen(&win, &Self::list_spaces(None), false)?;
            }
            Ok(Some((win.pid, win.window_id)))
        } else {
            Ok(None)
        }
    }

    fn finish_created_space(
        opts: CreateSpaceOptions,
        target: Option<(i32, u32)>,
        mut out: CreatedSpaceInfo,
        allocated_display: bool,
    ) -> Result<CreatedSpaceInfo, SpaceError> {
        if let Some((pid, window_id)) = target {
            let mv = Self::move_window_to_space(MoveWindowRequest {
                window_id: Some(window_id),
                pid: Some(pid),
                app_name: None,
                target_space_id: out.space_id,
                session_key: opts.session_key.clone(),
                bind_session: false,
                allow_foreground_exit: opts.allow_foreground_exit,
            })
            .inspect_err(|_| {
                if allocated_display {
                    let _ = Self::destroy_space(out.space_id);
                }
            })?;
            out.moved_window_id = Some(mv.window_id);
        }
        if let Some(key) = opts.session_key.filter(|_| opts.bind_session) {
            Self::bind_session_space(&key, out.space_id);
        }
        out.active_space_id = crate::input::skylight::get_active_space();
        Ok(out)
    }

    pub async fn create_space_async(
        opts: CreateSpaceOptions,
    ) -> Result<CreatedSpaceInfo, SpaceError> {
        if opts.mode != CreateSpaceMode::VirtualDisplay {
            return tokio::task::spawn_blocking(move || Self::create_space(opts))
                .await
                .map_err(|e| SpaceError::OperationFailed(format!("create_space task failed: {e}")))?;
        }
        let deadline = Instant::now() + queue::DEFAULT_VIRTUAL_DISPLAY_WAIT_TIMEOUT;
        let mut active_guard: Option<queue::WaiterGuard> = None;
        loop {
            let opts_try = opts.clone();
            let waiter_id = active_guard.as_ref().map(queue::WaiterGuard::id);
            let attempt = tokio::task::spawn_blocking(move || {
                if !Self::is_available() {
                    return Err(SpaceError::Unavailable);
                }
                let target = Self::resolve_create_target(&opts_try)?;
                match try_create_virtual_display_space(&opts_try, waiter_id, queue::enqueue_async)? {
                    VirtualDisplayAttempt::Ready(out, allocated) => {
                        let done = Self::finish_created_space(opts_try, target, out, allocated)?;
                        Ok(VirtualDisplayAttempt::Ready(done, allocated))
                    }
                    VirtualDisplayAttempt::Queued(queued) => Ok(VirtualDisplayAttempt::Queued(queued)),
                }
            })
            .await
            .map_err(|e| SpaceError::OperationFailed(format!("create_space task failed: {e}")))??;

            match attempt {
                VirtualDisplayAttempt::Ready(done, _) => {
                    if let Some(mut guard) = active_guard.take() {
                        guard.disarm();
                    }
                    return Ok(done);
                }
                VirtualDisplayAttempt::Queued((guard, rx)) => {
                    active_guard = Some(guard);
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(SpaceError::WaitTimeout {
                            max_displays: queue::MAX_VIRTUAL_DISPLAYS,
                            waited_secs: queue::DEFAULT_VIRTUAL_DISPLAY_WAIT_TIMEOUT.as_secs(),
                        });
                    }
                    match tokio::time::timeout(remaining, rx).await {
                        Ok(Ok(())) => continue,
                        Ok(Err(_)) => continue,
                        Err(_) => {
                            return Err(SpaceError::WaitTimeout {
                                max_displays: queue::MAX_VIRTUAL_DISPLAYS,
                                waited_secs: queue::DEFAULT_VIRTUAL_DISPLAY_WAIT_TIMEOUT.as_secs(),
                            });
                        }
                    }
                }
            }
        }
    }

    pub fn create_space(opts: CreateSpaceOptions) -> Result<CreatedSpaceInfo, SpaceError> {
        if !Self::is_available() {
            return Err(SpaceError::Unavailable);
        }
        let target = Self::resolve_create_target(&opts)?;
        let (out, allocated_display) = match opts.mode {
            CreateSpaceMode::VirtualDisplay => {
                let deadline = Instant::now() + queue::DEFAULT_VIRTUAL_DISPLAY_WAIT_TIMEOUT;
                let mut active_guard: Option<queue::WaiterGuard> = None;
                loop {
                    let waiter_id = active_guard.as_ref().map(queue::WaiterGuard::id);
                    match try_create_virtual_display_space(&opts, waiter_id, queue::enqueue_sync)? {
                        VirtualDisplayAttempt::Ready(out, allocated) => {
                            if let Some(mut guard) = active_guard.take() {
                                guard.disarm();
                            }
                            break (out, allocated);
                        }
                        VirtualDisplayAttempt::Queued((guard, pair)) => {
                            active_guard = Some(guard);
                            let remaining = deadline.saturating_duration_since(Instant::now());
                            if remaining.is_zero() {
                                return Err(SpaceError::WaitTimeout {
                                    max_displays: queue::MAX_VIRTUAL_DISPLAYS,
                                    waited_secs: queue::DEFAULT_VIRTUAL_DISPLAY_WAIT_TIMEOUT
                                        .as_secs(),
                                });
                            }
                            let (lock, cv) = &*pair;
                            let ready = lock
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            if !*ready {
                                let (ready, wait_res) = cv
                                    .wait_timeout(ready, remaining)
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                if !*ready && wait_res.timed_out() {
                                    return Err(SpaceError::WaitTimeout {
                                        max_displays: queue::MAX_VIRTUAL_DISPLAYS,
                                        waited_secs: queue::DEFAULT_VIRTUAL_DISPLAY_WAIT_TIMEOUT
                                            .as_secs(),
                                    });
                                }
                            }
                        }
                    }
                }
            }
            CreateSpaceMode::FullscreenWindow => (create_fullscreen_window_space(&opts)?, false),
            CreateSpaceMode::MissionControlDesktop => {
                (create_mission_control_desktop_space(&opts)?, false)
            }
        };
        Self::finish_created_space(opts, target, out, allocated_display)
    }

    fn check_fullscreen(
        win: &crate::windows::WindowInfo,
        snap: &ManagedSpacesSnapshot,
        allow_exit: bool,
    ) -> Result<Option<Vec<u64>>, SpaceError> {
        let memberships = win.space_ids.as_deref().unwrap_or_default();
        let fullscreen: Vec<_> = snap
            .displays
            .iter()
            .flat_map(|display| &display.spaces)
            .filter(|space| matches!(space.raw_type, 4 | 5))
            .map(|space| space.space_id)
            .collect();
        let known = memberships
            .iter()
            .copied()
            .find(|sid| fullscreen.contains(sid));
        let state = known
            .map(|_| true)
            .or_else(|| lifecycle::get_ax_window_fullscreen(win.pid, win.window_id));
        if state == Some(true) && !allow_exit {
            return Err(SpaceError::WindowInNativeFullscreen {
                pid: win.pid,
                window_id: win.window_id,
                space_id: known,
            });
        }
        if state.is_none()
            && !allow_exit
            && !snap
                .displays
                .iter()
                .flat_map(|display| &display.spaces)
                .any(|space| memberships.contains(&space.space_id) && space.raw_type == 0)
        {
            return Err(SpaceError::OperationFailed(
                "Cannot confirm the window is outside native fullscreen".into(),
            ));
        }
        Ok((state == Some(true)).then_some(fullscreen))
    }

    pub fn move_window_to_space(req: MoveWindowRequest) -> Result<MoveWindowOutcome, SpaceError> {
        let cid = crate::input::skylight::main_connection_id().ok_or(SpaceError::Unavailable)?;
        let win = resolve_target_window(req.window_id, req.pid, req.app_name.as_deref())?;
        if win.pid == std::process::id() as i32 {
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
        if matches!(target_space.raw_type, 4 | 5)
            && target_space.fullscreen_window_id != Some(win.window_id)
        {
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
        for &space_id in prev_spaces.iter().chain([&req.target_space_id]) {
            Self::check_display_owner(space_id, req.session_key.as_deref())?;
        }

        let fullscreen = Self::check_fullscreen(&win, &snap, req.allow_foreground_exit)?;
        if let Some(ref fullscreen_space_ids) = fullscreen {
            prev_spaces =
                lifecycle::exit_fullscreen_and_wait(win.pid, win.window_id, fullscreen_space_ids)?;
        }

        let vbounds = registry()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .virtual_spaces
            .get(&req.target_space_id)
            .map(|e| e.bounds);

        let leaving_virtual = prev_spaces.iter().any(|sid| {
            snap.displays
                .iter()
                .any(|d| d.is_virtual_agent_display && d.spaces.iter().any(|s| s.space_id == *sid))
        });
        let cross_display_bounds = if vbounds.is_some() || leaving_virtual {
            vbounds.or_else(|| display_bounds(&target_space.display_id))
        } else {
            None
        };
        if let Some(bounds) = cross_display_bounds {
            let _ = nudge_window_into_display(win.pid, win.window_id, bounds, None);
        }
        post_sls_window_move(cid, win.window_id, req.target_space_id, &prev_spaces, None)?;
        if let Some(bounds) = cross_display_bounds {
            place_window(win.pid, win.window_id, bounds, None)?;
        }
        let (verified, space_ids) = poll_window_in_space(
            win.window_id,
            req.target_space_id,
            Instant::now() + Duration::from_millis(500),
        );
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
        if fullscreen.is_some() {
            lifecycle::restore_active_space(cid, orig_active_space, orig_display_id.as_deref());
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
            if let (Some(fpid), Some(fwid)) = (target.fullscreen_pid, target.fullscreen_window_id) {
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

    fn check_display_owner(space_id: u64, session: Option<&str>) -> Result<(), SpaceError> {
        let session = session.map(str::trim).filter(|s| !s.is_empty());
        let reg = registry()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if reg.virtual_spaces.get(&space_id).is_some_and(|entry| {
            match (entry.owner_session.as_deref(), session) {
                (Some(owner), Some(caller)) => !session_keys_match(owner, caller),
                (None, None) => false,
                _ => true,
            }
        }) {
            return Err(SpaceError::InvalidTarget(format!(
                "Space {space_id} belongs to another session"
            )));
        }
        Ok(())
    }

    pub fn destroy_session_space(
        space_id: u64,
        session: Option<&str>,
    ) -> Result<DestroySpaceOutcome, SpaceError> {
        let _guard = lifecycle::virtual_display_lifecycle_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self::check_display_owner(space_id, session)?;
        Self::destroy_locked(space_id, Teardown::Requested)
    }

    fn destroy_space(space_id: u64) -> Result<DestroySpaceOutcome, SpaceError> {
        let _guard = lifecycle::virtual_display_lifecycle_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !registry()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .virtual_spaces
            .contains_key(&space_id)
        {
            return Err(SpaceError::InvalidTarget(format!(
                "Space {space_id} is no longer managed"
            )));
        }
        Self::destroy_locked(space_id, Teardown::OwnerCleanup)
    }

    fn destroy_locked(
        space_id: u64,
        teardown: Teardown,
    ) -> Result<DestroySpaceOutcome, SpaceError> {
        let cid = crate::input::skylight::main_connection_id().ok_or(SpaceError::Unavailable)?;
        let start = Instant::now();
        let snap = Self::list_spaces(None);
        if !snap.available || snap.displays.is_empty() {
            return Err(SpaceError::Unavailable);
        }
        let main_display = core_graphics::display::CGDisplay::main().id;
        let fallback_display = snap
            .displays
            .iter()
            .filter(|d| {
                !d.is_virtual_agent_display
                    && lifecycle::managed_display_id(&d.display_id) == Some(main_display)
            })
            .flat_map(|d| d.spaces.iter())
            .find(|s| s.raw_type == 0 && s.space_id != space_id)
            .map(|s| (s.space_id, s.display_id.as_str()));
        let fallback_space = fallback_display.map(|(sid, display)| (sid, display_bounds(display)));
        let target_info = snap
            .displays
            .iter()
            .flat_map(|d| d.spaces.iter())
            .find(|s| s.space_id == space_id)
            .cloned();

        let managed_display = registry()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .virtual_spaces
            .get(&space_id)
            .map(|entry| entry.cg_display_id);
        let window_inventory_complete = snap.window_inventory_complete
            && (target_info.is_some()
                || managed_display
                    .is_some_and(|id| lifecycle::is_display_active(id) == Some(false)));
        let retain_on_failure =
            !matches!(teardown, Teardown::OwnerCleanup) && managed_display.is_some();
        if retain_on_failure && !window_inventory_complete {
            return Err(SpaceError::OperationFailed(format!(
                "Space {space_id} retained: window inventory is incomplete"
            )));
        }
        let mut evacuated = Vec::new();
        let mut awaiting_placement = Vec::new();
        let mut failed = Vec::new();
        let mut skipped = Vec::new();
        let evacuation_start = Instant::now();
        let mut ax_budget = Duration::from_millis(500);
        let move_deadline = evacuation_start + Duration::from_secs(2);
        if let Some(ref info) = target_info {
            let mut remaining_candidates = info
                .windows
                .iter()
                .filter(|window| window.space_ids.len() <= 1)
                .count();
            for w in &info.windows {
                if w.space_ids.len() > 1 {
                    skipped.push(w.window_id);
                    continue;
                }
                let Some((dest_sid, dest_bounds)) = fallback_space else {
                    failed.push(w.window_id);
                    continue;
                };
                let target = EvacuationTarget {
                    cid,
                    space_id,
                    dest_sid,
                    dest_bounds,
                    move_deadline,
                    is_virtual_display: managed_display.is_some(),
                };
                match evacuate_window(&target, w, &mut ax_budget, remaining_candidates) {
                    WindowEvacuation::Placed(window) => evacuated.push(window),
                    WindowEvacuation::UnverifiedPlacement(window) => {
                        awaiting_placement.push(window)
                    }
                    WindowEvacuation::Failed(id) => failed.push(id),
                }
                remaining_candidates = remaining_candidates.saturating_sub(1);
            }
        }

        if retain_on_failure
            && (!failed.is_empty()
                || (matches!(teardown, Teardown::Resize) && !awaiting_placement.is_empty()))
        {
            return Ok(DestroySpaceOutcome {
                space_id,
                space_removed: false,
                window_inventory_complete,
                evacuated_window_ids: evacuated.into_iter().map(|window| window.id).collect(),
                unverified_placement_window_ids: awaiting_placement
                    .into_iter()
                    .map(|w| w.id)
                    .collect(),
                failed_evacuation_window_ids: failed,
                multi_space_skipped_window_ids: skipped,
                method: "space_retained".into(),
                verified: false,
                active_space_id: snap.active_space_id,
            });
        }
        let removed_virtual = {
            let mut reg = registry()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            reg.session_spaces.retain(|_, sid| *sid != space_id);
            reg.virtual_spaces.remove(&space_id)
        };
        let (method, timeout_ms) = if let Some(entry) = removed_virtual {
            drop(entry);
            ("virtual_display_release", 900)
        } else {
            let info = target_info.ok_or_else(|| {
                SpaceError::InvalidTarget(format!("space_id {space_id} does not exist."))
            })?;
            if let (4, Some(fpid), Some(fwid)) = (
                info.raw_type,
                info.fullscreen_pid,
                info.fullscreen_window_id,
            ) {
                let _ = set_ax_window_fullscreen(fpid, fwid, false, Some(move_deadline));
                ("exit_fullscreen_window", 1500)
            } else {
                if let Some(destroy_fn) =
                    unsafe { sym_fn::<SpaceDestroyFn>(b"SLSSpaceDestroy\0", None) }
                {
                    let _ = unsafe { destroy_fn(cid, space_id) };
                }
                ("SLSSpaceDestroy", 400)
            }
        };
        let removal_start = Instant::now();
        let removal_deadline = removal_start + Duration::from_millis(timeout_ms);
        let space_removed = poll_space_absent(
            space_id,
            managed_display,
            if managed_display.is_some() {
                removal_deadline
            } else {
                removal_deadline.min(move_deadline)
            },
        );
        let verification_start = Instant::now();
        let verification_deadline = verification_start + Duration::from_millis(1200);
        let mut unverified = Vec::new();
        if managed_display.is_some() && space_removed && !awaiting_placement.is_empty() {
            let query = crate::input::skylight::SpaceQuery::new();
            for window in awaiting_placement {
                match query
                    .as_ref()
                    .and_then(|query| query.window_space_ids(window.id))
                {
                    Some(ids) if ids.contains(&space_id) => failed.push(window.id),
                    Some(ids) if !ids.is_empty() => evacuated.push(window),
                    _ => unverified.push(window.id),
                }
            }
        } else {
            unverified.extend(awaiting_placement.into_iter().map(|window| window.id));
        }
        let evacuated_window_ids = lifecycle::verify_evacuated_windows(
            evacuated,
            fallback_display.map(|(_, display)| display),
            match (managed_display, space_removed) {
                (Some(_), true) => Removal::VirtualConfirmed,
                (Some(_), false) => Removal::VirtualUnconfirmed,
                (None, _) => Removal::NonVirtual,
            },
            verification_deadline,
            &mut unverified,
        );
        tracing::debug!(space_id, ?method, inventory = ?(evacuation_start - start),
            evacuate_and_release = ?(removal_start - evacuation_start),
            removal_poll = ?(verification_start - removal_start),
            placement_verification = ?verification_start.elapsed(), "Space teardown timing");
        if managed_display.is_some() && !matches!(teardown, Teardown::Resize) {
            queue::notify_slot_freed();
        }
        let verified = space_removed
            && window_inventory_complete
            && failed.is_empty()
            && unverified.is_empty();
        Ok(DestroySpaceOutcome {
            space_id,
            space_removed,
            window_inventory_complete,
            evacuated_window_ids,
            unverified_placement_window_ids: unverified,
            failed_evacuation_window_ids: failed,
            multi_space_skipped_window_ids: skipped,
            method: method.to_owned(),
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
                        allow_foreground_exit: false,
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
