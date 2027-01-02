//! Low-level SkyLight, `CGVirtualDisplay`, and Dock/AX primitives for `SpaceManager`.

use core_foundation::{
    array::CFArray,
    base::{CFRelease, TCFType},
    boolean::CFBoolean,
    dictionary::CFDictionary,
    string::CFString,
};
use core_graphics::{
    display::{
        CGDisplay, CGDisplayCopyAllDisplayModes, CGDisplayModeGetHeight,
        CGDisplayModeGetPixelWidth, CGDisplayModeGetWidth, CGDisplaySetDisplayMode,
    },
    event::{CGEvent, CGEventFlags, CGEventTapLocation},
    event_source::{CGEventSource, CGEventSourceStateID},
};
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::types::resolve_target_window;
use super::{CreateSpaceOptions, CreatedSpaceInfo, Removal, SpaceError, SpaceManager};
use crate::ax::window_lookup::{copy_ax_windows_including_until, set_ax_timeout, timeout_seconds};

pub(super) type CopyManagedDisplaySpacesFn = unsafe extern "C" fn(u32) -> *const c_void;
pub(super) type MoveWindowsToManagedSpaceFn = unsafe extern "C" fn(u32, *const c_void, u64);
pub(super) type AddWindowsToSpacesFn = unsafe extern "C" fn(u32, *const c_void, *const c_void);
pub(super) type RemoveWindowsFromSpacesFn = unsafe extern "C" fn(u32, *const c_void, *const c_void);
pub(super) type ManagedDisplaySetCurrentSpaceFn =
    unsafe extern "C" fn(u32, *const c_void, u64) -> i32;
pub(super) type ShowHideSpacesFn = unsafe extern "C" fn(u32, *const c_void) -> i32;
pub(super) type SpaceDestroyFn = unsafe extern "C" fn(u32, u64) -> i32;
type CoreDockSendNotificationFn = unsafe extern "C" fn(*const c_void, *mut c_void) -> i32;

pub(super) unsafe fn sym_fn<T: Copy>(primary: &[u8], alt: Option<&[u8]>) -> Option<T> {
    let ptr = crate::input::skylight::find_sym(primary)
        .or_else(|| alt.and_then(crate::input::skylight::find_sym))?;
    Some(std::mem::transmute_copy::<*mut c_void, T>(&ptr))
}

pub(super) fn copy_managed_spaces_fn() -> Option<CopyManagedDisplaySpacesFn> {
    static SYM: OnceLock<Option<CopyManagedDisplaySpacesFn>> = OnceLock::new();
    *SYM.get_or_init(|| unsafe {
        sym_fn(
            b"SLSCopyManagedDisplaySpaces\0",
            Some(b"CGSCopyManagedDisplaySpaces\0"),
        )
    })
}

pub(super) fn move_windows_fn() -> Option<MoveWindowsToManagedSpaceFn> {
    static SYM: OnceLock<Option<MoveWindowsToManagedSpaceFn>> = OnceLock::new();
    *SYM.get_or_init(|| unsafe {
        sym_fn(
            b"SLSMoveWindowsToManagedSpace\0",
            Some(b"CGSMoveWindowsToManagedSpace\0"),
        )
    })
}

pub(super) fn set_current_space_fn() -> Option<ManagedDisplaySetCurrentSpaceFn> {
    static SYM: OnceLock<Option<ManagedDisplaySetCurrentSpaceFn>> = OnceLock::new();
    *SYM.get_or_init(|| unsafe {
        sym_fn(
            b"SLSManagedDisplaySetCurrentSpace\0",
            Some(b"CGSManagedDisplaySetCurrentSpace\0"),
        )
    })
}

pub(super) struct VirtualDisplayEntry {
    pub obj_ptr: usize,
    pub cg_display_id: u32,
    pub bounds: [f64; 4],
    pub requested_width: u32,
    pub requested_height: u32,
    pub label: Option<String>,
    pub owner_session: Option<String>,
    pub owner_pid: Option<i32>,
    pub last_active_at: Instant,
}

impl Drop for VirtualDisplayEntry {
    fn drop(&mut self) {
        if self.obj_ptr != 0 {
            unsafe { CFRelease(self.obj_ptr as *const c_void) };
        }
    }
}

#[derive(Default)]
pub(super) struct SpaceRegistry {
    pub virtual_spaces: HashMap<u64, VirtualDisplayEntry>,
    pub session_spaces: HashMap<String, u64>,
}

pub(super) fn registry() -> &'static Mutex<SpaceRegistry> {
    static REG: OnceLock<Mutex<SpaceRegistry>> = OnceLock::new();
    REG.get_or_init(|| Mutex::new(SpaceRegistry::default()))
}

pub(super) fn virtual_display_lifecycle_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

pub(super) fn strip_runtime_session_prefix(session_key: &str) -> &str {
    let trimmed = session_key.trim();
    let Some(rest) = trimmed.strip_prefix("__cua_runtime_") else {
        return trimmed;
    };
    let Some((scope, public)) = rest.split_once(':') else {
        return trimmed;
    };
    if scope.len() == 32 && scope.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        public.trim()
    } else {
        trimmed
    }
}

pub(super) fn owner_key(session: &str) -> Result<std::borrow::Cow<'_, str>, SpaceError> {
    let session = session.trim();
    if session.is_empty() {
        return Err(SpaceError::InvalidTarget("Empty session owner".into()));
    }
    if session.starts_with("__cua_runtime_") {
        if strip_runtime_session_prefix(session) == session {
            return Err(SpaceError::InvalidTarget(
                "Invalid internal session key".into(),
            ));
        }
        return Ok(session.into());
    }
    cua_driver_core::session_authorization::configured_registry()
        .map(|registry| registry.runtime_session_key(session).into())
        .map_err(SpaceError::OperationFailed)
}

pub(super) fn session_keys_match(lhs: &str, rhs: &str) -> bool {
    matches!((owner_key(lhs), owner_key(rhs)), (Ok(left), Ok(right)) if left == right)
}

pub(super) fn extract_owner_pid(session_key: Option<&str>) -> Option<i32> {
    let raw = strip_runtime_session_prefix(session_key?);
    let pid = raw
        .strip_prefix("seat:")?
        .rsplit(':')
        .next()?
        .strip_prefix("proxy-harness-")?
        .parse::<i32>()
        .ok()?;
    (pid > 0 && pid != std::process::id() as i32).then_some(pid)
}

pub(super) fn is_pid_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    let rc = unsafe { libc::kill(pid, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

pub(super) fn is_display_active(display_id: u32) -> Option<bool> {
    if display_id == 0 {
        return Some(false);
    }
    CGDisplay::active_displays()
        .ok()
        .map(|ids| ids.contains(&display_id))
}

pub(super) fn managed_display_id(identifier: &str) -> Option<u32> {
    use core_foundation::uuid::{CFUUIDCreateFromString, CFUUIDRef, CFUUID};
    #[link(name = "ColorSync", kind = "framework")]
    extern "C" {
        fn CGDisplayGetDisplayIDFromUUID(uuid: CFUUIDRef) -> u32;
    }
    if identifier == "Main" {
        return Some(CGDisplay::main().id);
    }
    uuid::Uuid::parse_str(identifier).ok()?;
    let string = CFString::new(identifier);
    let raw = unsafe { CFUUIDCreateFromString(std::ptr::null(), string.as_concrete_TypeRef()) };
    if raw.is_null() {
        return None;
    }
    let uuid = unsafe { CFUUID::wrap_under_create_rule(raw) };
    let id = unsafe { CGDisplayGetDisplayIDFromUUID(uuid.as_concrete_TypeRef()) };
    (is_display_active(id) == Some(true)).then_some(id)
}

pub(super) enum VirtualDisplayAttempt<W> {
    Ready(CreatedSpaceInfo, bool),
    Queued(W),
}

struct SlotClaimRollback(bool);

impl SlotClaimRollback {
    fn disarm(&mut self) {
        self.0 = false;
    }
}

impl Drop for SlotClaimRollback {
    fn drop(&mut self) {
        if self.0 {
            super::queue::notify_slot_freed();
        }
    }
}

pub(super) fn try_create_virtual_display_space<W, F>(
    opts: &CreateSpaceOptions,
    waiter_id: Option<u64>,
    enqueue: F,
) -> Result<VirtualDisplayAttempt<W>, SpaceError>
where
    F: FnOnce() -> Result<W, SpaceError>,
{
    static NEXT_SERIAL: AtomicU32 = AtomicU32::new(5000);
    let _lifecycle_guard = virtual_display_lifecycle_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let width = opts.width.clamp(800, 3840);
    let height = opts.height.clamp(600, 2160);
    let requested_session = opts
        .session_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(owner_key)
        .transpose()?;

    SpaceManager::reap_stale_locked();
    let initial_snap = SpaceManager::list_spaces(None);
    if !initial_snap.available || initial_snap.displays.is_empty() {
        return Err(SpaceError::Unavailable);
    }
    let mut slot_rollback = SlotClaimRollback(false);
    let previous = {
        let mut reg = registry()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((&sid, entry)) = reg.virtual_spaces.iter_mut().find(|(_, entry)| {
            requested_session
                .as_deref()
                .zip(entry.owner_session.as_deref())
                .is_some_and(|(requested, owner)| session_keys_match(requested, owner))
        }) {
            let dims_match = entry.requested_width == width && entry.requested_height == height;
            let live_display = initial_snap
                .displays
                .iter()
                .find(|display| {
                    managed_display_id(&display.display_id) == Some(entry.cg_display_id)
                        && display.spaces.iter().any(|space| space.space_id == sid)
                })
                .map(|d| d.display_id.clone());
            if dims_match {
                if let Some(display_id) = live_display {
                    if opts.label.is_some() {
                        entry.label = opts.label.clone();
                    }
                    let live_rect = CGDisplay::new(entry.cg_display_id).bounds();
                    if live_rect.size.width > 0.0 && live_rect.size.height > 0.0 {
                        entry.bounds = [
                            live_rect.origin.x,
                            live_rect.origin.y,
                            live_rect.size.width,
                            live_rect.size.height,
                        ];
                    }
                    entry.last_active_at = Instant::now();
                    super::queue::release_unused_waiter(waiter_id);
                    return Ok(VirtualDisplayAttempt::Ready(
                        CreatedSpaceInfo {
                            space_id: sid,
                            display_id,
                            mode: "virtual_display".to_owned(),
                            virtual_display_id: Some(entry.cg_display_id),
                            bounds: Some(entry.bounds),
                            label: entry.label.clone(),
                            moved_window_id: None,
                            active_space_id: initial_snap.active_space_id,
                        },
                        false,
                    ));
                }
            }
            super::queue::release_unused_waiter(waiter_id);
            Some(sid)
        } else if super::queue::try_claim_slot(reg.virtual_spaces.len(), waiter_id) {
            slot_rollback = SlotClaimRollback(true);
            None
        } else {
            return Ok(VirtualDisplayAttempt::Queued(enqueue()?));
        }
    };
    if let Some(sid) = previous {
        if !SpaceManager::destroy_locked(sid, super::Teardown::Resize)?.verified {
            return Err(SpaceError::OperationFailed(format!(
                "Could not verify Space {sid} removal and window evacuation before resizing"
            )));
        }
    }
    let serial = NEXT_SERIAL.fetch_add(1, Ordering::Relaxed);
    let title = opts
        .label
        .as_deref()
        .map(|l| format!("Proxy Space: {l}"))
        .unwrap_or_else(|| format!("Proxy Space #{serial}"));

    let (obj_ptr, cg_display_id) = unsafe {
        let (Some(desc_cls), Some(mode_cls), Some(set_cls), Some(disp_cls), Some(arr_cls)) = (
            objc2::runtime::AnyClass::get("CGVirtualDisplayDescriptor"),
            objc2::runtime::AnyClass::get("CGVirtualDisplayMode"),
            objc2::runtime::AnyClass::get("CGVirtualDisplaySettings"),
            objc2::runtime::AnyClass::get("CGVirtualDisplay"),
            objc2::runtime::AnyClass::get("NSArray"),
        ) else {
            return Err(SpaceError::Unavailable);
        };
        let ns_name = objc2_foundation::NSString::from_str(&title);
        let desc: *mut objc2::runtime::AnyObject = objc2::msg_send![desc_cls, alloc];
        let desc: *mut objc2::runtime::AnyObject = objc2::msg_send![desc, init];
        let _: () = objc2::msg_send![desc, setName: &*ns_name];
        let _: () = objc2::msg_send![desc, setMaxPixelsWide: width.saturating_mul(2)];
        let _: () = objc2::msg_send![desc, setMaxPixelsHigh: height.saturating_mul(2)];
        let _: () = objc2::msg_send![
            desc,
            setSizeInMillimeters: objc2_foundation::NSSize::new(600.0, 340.0)
        ];
        let _: () = objc2::msg_send![desc, setVendorID: 0x5052u32];
        let _: () = objc2::msg_send![desc, setProductID: 0x5058u32];
        let _: () = objc2::msg_send![desc, setSerialNum: serial];

        let vdisp: *mut objc2::runtime::AnyObject = objc2::msg_send![disp_cls, alloc];
        let vdisp: *mut objc2::runtime::AnyObject =
            objc2::msg_send![vdisp, initWithDescriptor: desc];
        let mode_2x: *mut objc2::runtime::AnyObject = objc2::msg_send![mode_cls, alloc];
        let mode_2x: *mut objc2::runtime::AnyObject = objc2::msg_send![
            mode_2x,
            initWithWidth: width.saturating_mul(2)
            height: height.saturating_mul(2)
            refreshRate: 60.0f64
        ];
        let mode_1x: *mut objc2::runtime::AnyObject = objc2::msg_send![mode_cls, alloc];
        let mode_1x: *mut objc2::runtime::AnyObject = objc2::msg_send![
            mode_1x,
            initWithWidth: width
            height: height
            refreshRate: 60.0f64
        ];
        let raw_modes = [
            mode_1x as *const objc2::runtime::AnyObject,
            mode_2x as *const objc2::runtime::AnyObject,
        ];
        let modes: *mut objc2::runtime::AnyObject = objc2::msg_send![
            arr_cls,
            arrayWithObjects: raw_modes.as_ptr()
            count: 2usize
        ];
        let settings: *mut objc2::runtime::AnyObject = objc2::msg_send![set_cls, alloc];
        let settings: *mut objc2::runtime::AnyObject = objc2::msg_send![settings, init];
        let _: () = objc2::msg_send![settings, setHiDPI: 1u32];
        let _: () = objc2::msg_send![settings, setModes: modes];
        let applied: bool = if !vdisp.is_null() {
            objc2::msg_send![vdisp, applySettings: settings]
        } else {
            false
        };
        let did: u32 = if !vdisp.is_null() {
            objc2::msg_send![vdisp, displayID]
        } else {
            0
        };
        CFRelease(settings as *const c_void);
        CFRelease(mode_2x as *const c_void);
        CFRelease(mode_1x as *const c_void);
        CFRelease(desc as *const c_void);
        if vdisp.is_null() || !applied || did == 0 {
            if !vdisp.is_null() {
                CFRelease(vdisp as *const c_void);
            }
            return Err(SpaceError::OperationFailed(
                "CGVirtualDisplay failed to attach a managed Space.".to_owned(),
            ));
        }
        (vdisp as usize, did)
    };

    let deadline = Instant::now() + Duration::from_millis(800);
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
        let snap = SpaceManager::list_spaces_without_windows();
        if let Some(d) = snap
            .displays
            .iter()
            .find(|d| managed_display_id(&d.display_id) == Some(cg_display_id))
        {
            if let Some(sid) = d
                .current_space_id
                .or_else(|| d.spaces.first().map(|s| s.space_id))
            {
                let dup_key = CFString::new("kCGDisplayShowDuplicateLowResolutionModes");
                let mode_opts = CFDictionary::from_CFType_pairs(&[(
                    dup_key.as_CFType(),
                    CFBoolean::true_value().as_CFType(),
                )]);
                // Read the modes through raw CoreFoundation. The crate's
                // `all_display_modes` wraps each array element without
                // retaining it and releases it on drop, which over-releases
                // every mode and crashes WindowServer bookkeeping when the
                // display is later removed.
                unsafe {
                    let modes_ref = CGDisplayCopyAllDisplayModes(
                        cg_display_id,
                        mode_opts.as_concrete_TypeRef(),
                    );
                    if !modes_ref.is_null() {
                        let modes = CFArray::<*const c_void>::wrap_under_create_rule(modes_ref);
                        let hidpi_mode = modes
                            .iter()
                            .map(|mode| *mode as *mut core_graphics::sys::CGDisplayMode)
                            .find(|&mode| {
                                CGDisplayModeGetWidth(mode) as u64 == u64::from(width)
                                    && CGDisplayModeGetHeight(mode) as u64 == u64::from(height)
                                    && CGDisplayModeGetPixelWidth(mode) as u64
                                        == u64::from(width.saturating_mul(2))
                            });
                        if let Some(mode) = hidpi_mode {
                            let _ = CGDisplaySetDisplayMode(cg_display_id, mode, std::ptr::null());
                        }
                    }
                }
                let rect = CGDisplay::new(cg_display_id).bounds();
                let bounds = [
                    rect.origin.x,
                    rect.origin.y,
                    rect.size.width,
                    rect.size.height,
                ];
                let owner_pid = extract_owner_pid(opts.session_key.as_deref());
                let entry = VirtualDisplayEntry {
                    obj_ptr,
                    cg_display_id,
                    bounds,
                    requested_width: width,
                    requested_height: height,
                    label: opts.label.clone(),
                    owner_session: requested_session.as_deref().map(str::to_owned),
                    owner_pid,
                    last_active_at: Instant::now(),
                };
                let mut reg = registry()
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let matches = snap
                    .displays
                    .iter()
                    .filter(|display| display.spaces.iter().any(|space| space.space_id == sid));
                if reg.virtual_spaces.contains_key(&sid) || matches.count() != 1 {
                    return Err(SpaceError::OperationFailed(
                        "The new display has no unique managed Space".into(),
                    ));
                }
                reg.virtual_spaces.insert(sid, entry);
                slot_rollback.disarm();
                return Ok(VirtualDisplayAttempt::Ready(
                    CreatedSpaceInfo {
                        space_id: sid,
                        display_id: d.display_id.clone(),
                        mode: "virtual_display".to_owned(),
                        virtual_display_id: Some(cg_display_id),
                        bounds: Some(bounds),
                        label: opts.label.clone(),
                        moved_window_id: None,
                        active_space_id: snap.active_space_id,
                    },
                    true,
                ));
            }
        }
    }
    unsafe { CFRelease(obj_ptr as *const c_void) };
    Err(SpaceError::OperationFailed(
        "Timed out waiting for WindowServer to register the new virtual display Space.".to_owned(),
    ))
}

pub(super) fn create_fullscreen_window_space(
    opts: &CreateSpaceOptions,
) -> Result<CreatedSpaceInfo, SpaceError> {
    let win = resolve_target_window(opts.window_id, opts.pid, opts.app_name.as_deref())?;
    let before_ids: std::collections::HashSet<u64> = SpaceManager::list_spaces(None)
        .displays
        .into_iter()
        .flat_map(|d| d.spaces.into_iter().map(|s| s.space_id))
        .collect();
    if !set_ax_window_fullscreen(win.pid, win.window_id, true, None) {
        return Err(SpaceError::OperationFailed(format!(
            "Window {} ({}) rejected AXFullScreen=true.",
            win.window_id, win.app_name
        )));
    }
    let deadline = Instant::now() + Duration::from_millis(1600);
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
        let snap = SpaceManager::list_spaces(None);
        for d in &snap.displays {
            if let Some(s) = d.spaces.iter().find(|s| {
                !before_ids.contains(&s.space_id) || s.fullscreen_window_id == Some(win.window_id)
            }) {
                return Ok(CreatedSpaceInfo {
                    space_id: s.space_id,
                    display_id: d.display_id.clone(),
                    mode: "fullscreen_window".to_owned(),
                    virtual_display_id: None,
                    bounds: None,
                    label: opts.label.clone(),
                    moved_window_id: Some(win.window_id),
                    active_space_id: snap.active_space_id,
                });
            }
        }
    }
    Err(SpaceError::OperationFailed(
        "Window did not enter a dedicated FullScreen Space within 1.6s.".to_owned(),
    ))
}

pub(super) fn create_mission_control_desktop_space(
    opts: &CreateSpaceOptions,
) -> Result<CreatedSpaceInfo, SpaceError> {
    let before: std::collections::HashSet<u64> = SpaceManager::list_spaces(None)
        .displays
        .into_iter()
        .flat_map(|d| d.spaces.into_iter().map(|s| s.space_id))
        .collect();
    let path = b"/System/Library/Frameworks/ApplicationServices.framework/Frameworks/HIServices.framework/HIServices\0";
    unsafe {
        libc::dlopen(
            path.as_ptr() as *const i8,
            libc::RTLD_LAZY | libc::RTLD_GLOBAL,
        );
    }
    let Some(dock_notify) =
        (unsafe { sym_fn::<CoreDockSendNotificationFn>(b"CoreDockSendNotification\0", None) })
    else {
        return Err(SpaceError::Unavailable);
    };
    let expose = CFString::new("com.apple.expose.awake");
    unsafe {
        let _ = dock_notify(
            expose.as_concrete_TypeRef() as *const c_void,
            std::ptr::null_mut(),
        );
    }
    std::thread::sleep(Duration::from_millis(450));
    let pressed = press_dock_add_desktop_button();
    std::thread::sleep(Duration::from_millis(250));
    unsafe {
        let _ = dock_notify(
            expose.as_concrete_TypeRef() as *const c_void,
            std::ptr::null_mut(),
        );
    }
    std::thread::sleep(Duration::from_millis(350));
    if pressed {
        let snap = SpaceManager::list_spaces(None);
        for d in &snap.displays {
            if let Some(s) = d.spaces.iter().find(|s| !before.contains(&s.space_id)) {
                return Ok(CreatedSpaceInfo {
                    space_id: s.space_id,
                    display_id: d.display_id.clone(),
                    mode: "mission_control_desktop".to_owned(),
                    virtual_display_id: None,
                    bounds: None,
                    label: opts.label.clone(),
                    moved_window_id: None,
                    active_space_id: snap.active_space_id,
                });
            }
        }
    }
    Err(SpaceError::OperationFailed(
        "Dock Mission Control add-desktop control was not reachable; use mode=\"virtual_display\" (default) for instant silent SIP-safe Space creation.".to_owned(),
    ))
}

pub(super) fn with_ax_window_until<T>(
    pid: i32,
    wid: u32,
    deadline: Option<Instant>,
    f: impl FnOnce(crate::ax::bindings::AXUIElementRef) -> T,
) -> Option<T> {
    use crate::ax::bindings::{ax_get_window_id, AXUIElementCreateApplication};
    unsafe {
        timeout_seconds(deadline, 2.0)?;
        let app = AXUIElementCreateApplication(pid);
        if app.is_null() {
            return None;
        }
        let mut callback = Some(f);
        let mut out = None;
        if set_ax_timeout(app, deadline, 2.0) {
            for window in copy_ax_windows_including_until(app, pid, wid, deadline) {
                if callback.is_some()
                    && set_ax_timeout(window, deadline, 2.0)
                    && ax_get_window_id(window) == Some(wid)
                {
                    out = callback.take().map(|call| call(window));
                }
                CFRelease(window as _);
            }
        }
        CFRelease(app as _);
        out
    }
}

pub(super) fn set_ax_window_frame_until(
    pid: i32,
    wid: u32,
    x: f64,
    y: f64,
    size: Option<(f64, f64)>,
    deadline: Option<Instant>,
) -> Option<bool> {
    use crate::ax::bindings::{copy_string_attr, set_point_attr, set_size_attr};
    with_ax_window_until(pid, wid, deadline, |window| unsafe {
        let ready = || set_ax_timeout(window, deadline, 2.0);
        let position = || ready() && set_point_attr(window, "AXPosition", x, y) == 0;
        let positioned = position();
        let Some((width, height)) = size else {
            return positioned;
        };
        if !ready() {
            return false;
        }
        // Only a standard document window is resized. Dialogs, panels
        // and utility windows keep the size their app gave them.
        if copy_string_attr(window, "AXSubrole").as_deref() == Some("AXStandardWindow") {
            return ready() && set_size_attr(window, "AXSize", width, height) == 0 && position();
        }
        positioned
    })
}

pub(super) fn get_ax_window_fullscreen(pid: i32, wid: u32) -> Option<bool> {
    with_ax_window_until(pid, wid, None, |win| unsafe {
        crate::ax::bindings::copy_bool_attr(win, "AXFullScreen")
    })
    .flatten()
}

pub(super) fn set_ax_window_fullscreen(
    pid: i32,
    wid: u32,
    fullscreen: bool,
    deadline: Option<Instant>,
) -> bool {
    use crate::ax::bindings::AXUIElementSetAttributeValue;
    with_ax_window_until(pid, wid, deadline, |w| unsafe {
        if !set_ax_timeout(w, deadline, 2.0) {
            return false;
        }
        let attr = CFString::new("AXFullScreen");
        let flag = CFBoolean::from(fullscreen);
        AXUIElementSetAttributeValue(w, attr.as_concrete_TypeRef(), flag.as_CFTypeRef()) == 0
    })
    .unwrap_or(false)
}

pub(super) fn exit_fullscreen_and_wait(
    pid: i32,
    wid: u32,
    fullscreen_space_ids: &[u64],
) -> Result<Vec<u64>, SpaceError> {
    crate::input::focus_preventer::SystemFocusStealPreventer::global()
        .arm_disallowed_thief(pid, true, true);
    let _ = set_ax_window_fullscreen(pid, wid, false, None);
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(3500);
    let mut exited_spaces = None;
    while std::time::Instant::now() < deadline {
        if let Some(q) = crate::input::skylight::SpaceQuery::new() {
            if let Some(cur) = q.window_space_ids(wid) {
                let still_fs = cur.iter().any(|sid| fullscreen_space_ids.contains(sid));
                if !still_fs && !cur.is_empty() {
                    exited_spaces = Some(cur);
                    break;
                }
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(60));
    }
    exited_spaces.ok_or_else(|| {
        SpaceError::OperationFailed(format!(
            "Timed out waiting for window {wid} (pid {pid}) to exit native fullscreen"
        ))
    })
}

pub(super) fn restore_active_space(
    cid: u32,
    orig_active_space: Option<u64>,
    orig_display_id: Option<&str>,
) {
    if let (Some(orig_sid), Some(disp_id)) = (orig_active_space, orig_display_id) {
        if crate::input::skylight::get_active_space() != Some(orig_sid) {
            if let Some(set_fn) = set_current_space_fn() {
                let d_cf = CFString::new(disp_id);
                unsafe { set_fn(cid, d_cf.as_concrete_TypeRef() as *const c_void, orig_sid) };
            }
        }
    }
}

fn press_dock_add_desktop_button() -> bool {
    use crate::ax::bindings::{
        copy_children, copy_string_attr, kAXErrorSuccess, perform_action,
        AXUIElementCreateApplication, AXUIElementRef,
    };
    let Some(dock) = crate::apps::list_running_apps()
        .into_iter()
        .find(|a| a.bundle_id.as_deref() == Some("com.apple.dock"))
    else {
        return false;
    };
    unsafe fn walk(el: AXUIElementRef, depth: usize) -> bool {
        if depth > 7 {
            return false;
        }
        let role = copy_string_attr(el, "AXRole").unwrap_or_default();
        let id = copy_string_attr(el, "AXIdentifier").unwrap_or_default();
        let desc = copy_string_attr(el, "AXDescription")
            .unwrap_or_default()
            .to_ascii_lowercase();
        if role == "AXButton" && (id.contains("add") || desc.contains("add desktop")) {
            return perform_action(el, "AXPress") == kAXErrorSuccess;
        }
        let mut hit = false;
        for ch in copy_children(el) {
            if !hit && walk(ch, depth + 1) {
                hit = true;
            }
            CFRelease(ch as _);
        }
        hit
    }
    unsafe {
        let app = AXUIElementCreateApplication(dock.pid);
        if app.is_null() {
            return false;
        }
        let ok = walk(app, 0);
        CFRelease(app as _);
        ok
    }
}

pub(super) fn send_ctrl_arrow_hid(key_code: u16) {
    if let Ok(src) = CGEventSource::new(CGEventSourceStateID::HIDSystemState) {
        for down in [true, false] {
            if let Ok(ev) = CGEvent::new_keyboard_event(src.clone(), key_code, down) {
                ev.set_flags(CGEventFlags::CGEventFlagControl);
                ev.post(CGEventTapLocation::HID);
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

pub(super) fn poll_window_in_space(wid: u32, target: u64, deadline: Instant) -> (bool, Vec<u64>) {
    let mut latest = Vec::new();
    while Instant::now() < deadline {
        if let Some(q) = crate::input::skylight::SpaceQuery::new() {
            if let Some(ids) = q.window_space_ids(wid) {
                latest = ids;
                if latest.contains(&target) {
                    return (true, latest);
                }
            }
        }
        std::thread::sleep(
            Duration::from_millis(20).min(deadline.saturating_duration_since(Instant::now())),
        );
    }
    (latest.contains(&target), latest)
}

pub(super) fn poll_active_space(target: u64, timeout_ms: u64) -> bool {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    while Instant::now() < deadline {
        if crate::input::skylight::get_active_space() == Some(target) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    crate::input::skylight::get_active_space() == Some(target)
}

pub(super) fn poll_space_absent(space_id: u64, display_id: Option<u32>, deadline: Instant) -> bool {
    while Instant::now() < deadline {
        let snap = SpaceManager::list_spaces_without_windows();
        let exists = snap
            .displays
            .iter()
            .flat_map(|d| d.spaces.iter())
            .any(|s| s.space_id == space_id);
        if snap.available
            && !snap.displays.is_empty()
            && !exists
            && display_id.is_none_or(|id| is_display_active(id) == Some(false))
        {
            return true;
        }
        std::thread::sleep(
            Duration::from_millis(25).min(deadline.saturating_duration_since(Instant::now())),
        );
    }
    false
}

pub(super) struct EvacuatedWindow {
    pid: i32,
    pub(super) id: u32,
    last_frame: Option<[f64; 4]>,
    last_clamped_frame: Option<[f64; 4]>,
    stable_polls: u32,
    clamp_budget: Duration,
    clamp_rejected: bool,
    pub(super) ax_verified: bool,
    ax_probe_failed: bool,
}

impl EvacuatedWindow {
    pub(super) fn with_ax_state(pid: i32, id: u32, ax_verified: bool) -> Self {
        Self {
            pid,
            id,
            last_frame: None,
            last_clamped_frame: None,
            stable_polls: 0,
            clamp_budget: Duration::from_millis(100),
            clamp_rejected: false,
            ax_verified,
            ax_probe_failed: false,
        }
    }

    fn observe(&mut self, frame: Option<[f64; 4]>, display: [f64; 4]) {
        let contained = frame.filter(|rect| super::geometry::contains(display, *rect));
        if contained.is_some() {
            self.last_clamped_frame = None;
        }
        self.stable_polls = match contained {
            Some(_) if self.last_frame == contained => self.stable_polls + 1,
            Some(_) => 1,
            None => 0,
        };
        self.last_frame = contained;
    }

    fn frame_in(&self, snapshot: &[crate::windows::WindowInfo]) -> Option<[f64; 4]> {
        let rect = &snapshot
            .iter()
            .find(|item| (item.pid, item.window_id) == (self.pid, self.id))?
            .bounds;
        Some([rect.x, rect.y, rect.width, rect.height])
    }
}

fn settle_evacuated_windows(
    windows: &mut [EvacuatedWindow],
    display: [f64; 4],
    deadline: Instant,
) -> bool {
    let start = Instant::now();
    let earliest_settle = start + Duration::from_millis(300);
    let clamp_deadline = deadline.min(start + Duration::from_millis(500));
    let interval = Duration::from_millis(15);
    let mut observed_after_settle = false;
    while Instant::now() < deadline {
        let snapshot = crate::windows::all_windows_any_layer();
        for window in windows.iter_mut() {
            window.observe(window.frame_in(&snapshot), display);
            let now = Instant::now();
            if window.last_frame.is_some()
                && !window.ax_verified
                && !window.ax_probe_failed
                && now < deadline
            {
                let end = deadline.min(now + Duration::from_millis(50));
                window.ax_verified =
                    with_ax_window_until(window.pid, window.id, Some(end), |_| ()).is_some();
                window.ax_probe_failed = !window.ax_verified;
            }
        }
        let now = Instant::now();
        if now >= earliest_settle {
            observed_after_settle = true;
            if windows.iter().all(|window| {
                if window.ax_verified {
                    window.stable_polls >= 4
                } else {
                    window.ax_probe_failed || window.clamp_rejected
                }
            }) {
                break;
            }
        }
        for window in windows.iter_mut().filter(|window| {
            window.last_frame.is_none()
                && !window.clamp_rejected
                && window.clamp_budget > Duration::from_millis(1)
        }) {
            let now = Instant::now();
            if now >= clamp_deadline {
                break;
            }
            let Some(rect) = window.frame_in(&snapshot) else {
                continue;
            };
            if window.last_clamped_frame == Some(rect) {
                continue;
            }
            let end = clamp_deadline.min(now + window.clamp_budget);
            window.last_clamped_frame = Some(rect);
            let write = super::clamp_window_frame(window.pid, window.id, rect, display, Some(end))
                .ok()
                .flatten();
            window.ax_verified |= write.is_some();
            window.clamp_rejected = write != Some(true);
            window.clamp_budget = window.clamp_budget.saturating_sub(now.elapsed());
        }
        std::thread::sleep(interval.min(deadline.saturating_duration_since(Instant::now())));
    }
    observed_after_settle
}

pub(super) fn verify_evacuated_windows(
    mut windows: Vec<EvacuatedWindow>,
    fallback_display: Option<&str>,
    removal: Removal,
    deadline: Instant,
    unverified: &mut Vec<u32>,
) -> Vec<u32> {
    let Some(bounds) = fallback_display
        .filter(|_| !windows.is_empty() && !matches!(removal, Removal::VirtualUnconfirmed))
        .and_then(super::display_bounds)
    else {
        unverified.extend(windows.into_iter().map(|window| window.id));
        return Vec::new();
    };
    let settle = matches!(removal, Removal::VirtualConfirmed);
    let observed = if settle {
        settle_evacuated_windows(&mut windows, bounds, deadline)
    } else {
        let snapshot = crate::windows::all_windows_any_layer();
        for window in &mut windows {
            window.observe(window.frame_in(&snapshot), bounds);
        }
        true
    };
    let mut verified = Vec::new();
    for window in windows {
        let placed = observed
            && window.last_frame.is_some()
            && (!settle || (window.ax_verified && window.stable_polls >= 4));
        if placed {
            verified.push(window.id);
        } else {
            unverified.push(window.id);
        }
    }
    verified
}
