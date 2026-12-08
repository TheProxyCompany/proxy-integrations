//! OpenAI Sky-grade synthetic focus state machine (`SyntheticAppFocusEnforcer`).
//!
//! Maintains `believes_active` and `believes_focused` per target PID separately
//! from real `NSWorkspace.shared.frontmostApplication` state, posting exact
//! synthetic `NSEvent` focus packets (`appActivated`: type 13, subtype 1,
//! window = wid, flags = 0xC0000; `windowKeyFocusReturned`: type 21, subtype =
//! 0x8000; teardown `windowKeyFocusRemoved` 21/0x4000 + `appDeactivated` 13/2)
//! while [`SystemFocusStealPreventer`] holds the `1 << 32` escalation tap.

pub use super::focus_preventer::{DisallowedThiefProcess, SystemFocusStealPreventer};

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

const NSEVENT_APPKIT_DEFINED: usize = 13;
const NSEVENT_FOCUS_NOTICE: usize = 21;
const SUBTYPE_APP_ACTIVATED: i16 = 1;
const SUBTYPE_APP_DEACTIVATED: i16 = 2;
const SUBTYPE_KEY_FOCUS_REMOVED: i16 = 0x4000;
const SUBTYPE_KEY_FOCUS_RETURNED: i16 = -0x8000; // 0x8000u16 as i16
const APP_ACTIVATED_WINDOW_FLAGS: usize = 0xC0000;
const INITIAL_ENFORCE_SETTLE: Duration = Duration::from_millis(35);

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn CGEventPostToPid(pid: libc::pid_t, event: *mut c_void);
}

#[link(name = "objc", kind = "dylib")]
extern "C" {
    fn sel_registerName(name: *const std::os::raw::c_char) -> *mut c_void;
    fn objc_msgSend();
}

unsafe fn ns_event_cg_event(ev: *mut objc2::runtime::AnyObject) -> *mut c_void {
    type MsgSendCgEventFn = unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void;
    let sel = sel_registerName(c"CGEvent".as_ptr());
    let send: MsgSendCgEventFn =
        std::mem::transmute::<unsafe extern "C" fn(), MsgSendCgEventFn>(objc_msgSend);
    send(ev as *mut c_void, sel)
}

#[derive(Debug)]
struct EnforcerState {
    believes_active: bool,
    believes_focused: bool,
    last_window_id: Option<u32>,
}

pub struct SyntheticAppFocusEnforcer {
    pid: i32,
    state: Mutex<EnforcerState>,
}

impl SyntheticAppFocusEnforcer {
    pub fn new(pid: i32) -> Self {
        let is_front = crate::apps::frontmost_pid() == Some(pid);
        let is_focused = SystemFocusStealPreventer::global().is_app_currently_focused(pid);
        Self {
            pid,
            state: Mutex::new(EnforcerState {
                believes_active: is_front,
                believes_focused: is_focused,
                last_window_id: None,
            }),
        }
    }

    pub fn pid(&self) -> i32 {
        self.pid
    }

    pub fn believes_active(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .believes_active
    }

    pub fn believes_focused(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .believes_focused
    }

    /// Enforce synthetic AppKit active + key-focus state on `(self.pid, wid)`
    /// without raising any window or switching Spaces.
    pub fn enforce_active_state(&self, wid: u32) -> bool {
        let actually_active = crate::apps::frontmost_pid() == Some(self.pid);
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if actually_active {
            st.believes_active = true;
            st.believes_focused = true;
            st.last_window_id = Some(wid);
            drop(st);
            SystemFocusStealPreventer::global().reconcile_taps();
            return true;
        }

        let preventer = SystemFocusStealPreventer::global();
        preventer.arm_disallowed_thief(self.pid, true, st.believes_focused);

        if st.believes_focused && st.last_window_id == Some(wid) {
            preventer.note_synthesized_action(self.pid);
            return true;
        }
        if st.believes_active && st.last_window_id == Some(wid) {
            let _ = crate::input::skylight::post_target_window_key_without_raise(
                self.pid as libc::pid_t,
                wid,
            );
            let ok = post_focus_packet(
                self.pid,
                NSEVENT_FOCUS_NOTICE,
                SUBTYPE_KEY_FOCUS_RETURNED,
                0,
                0,
            );
            st.believes_focused = true;
            preventer.arm_disallowed_thief(self.pid, true, true);
            return ok;
        }

        let flags = if wid != 0 {
            APP_ACTIVATED_WINDOW_FLAGS
        } else {
            0
        };
        let _ = crate::input::skylight::post_target_window_key_without_raise(
            self.pid as libc::pid_t,
            wid,
        );
        let act_ok = post_focus_packet(
            self.pid,
            NSEVENT_APPKIT_DEFINED,
            SUBTYPE_APP_ACTIVATED,
            wid,
            flags,
        );
        st.believes_active = true;
        st.last_window_id = Some(wid);
        let key_ok = post_focus_packet(
            self.pid,
            NSEVENT_FOCUS_NOTICE,
            SUBTYPE_KEY_FOCUS_RETURNED,
            wid,
            0,
        );
        let _ = crate::input::skylight::post_target_window_key_without_raise(
            self.pid as libc::pid_t,
            wid,
        );
        st.believes_focused = true;
        drop(st);

        preventer.arm_disallowed_thief(self.pid, true, true);
        std::thread::sleep(INITIAL_ENFORCE_SETTLE);
        act_ok && key_ok
    }

    pub fn start_suppressing_menu_dismissal_events(&self, menu_pid: Option<i32>) {
        SystemFocusStealPreventer::global().start_suppressing_menu_dismissal(self.pid, menu_pid);
    }

    pub fn stop_suppressing_menu_dismissal_events(&self) {
        SystemFocusStealPreventer::global().stop_suppressing_menu_dismissal(self.pid);
    }

    pub fn deactivate(&self) {
        let actually_active = crate::apps::frontmost_pid() == Some(self.pid);
        let (was_active, was_focused) = {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let prev = (st.believes_active, st.believes_focused);
            st.believes_active = actually_active;
            st.believes_focused = actually_active;
            st.last_window_id = None;
            prev
        };
        if !actually_active {
            if was_focused {
                let _ = post_focus_packet(
                    self.pid,
                    NSEVENT_FOCUS_NOTICE,
                    SUBTYPE_KEY_FOCUS_REMOVED,
                    0,
                    0,
                );
            }
            if was_active {
                let _ = post_focus_packet(
                    self.pid,
                    NSEVENT_APPKIT_DEFINED,
                    SUBTYPE_APP_DEACTIVATED,
                    0,
                    0,
                );
            }
        }
        SystemFocusStealPreventer::global().remove_disallowed_thief(self.pid);
    }
}

fn post_focus_packet(pid: i32, ty: usize, subtype: i16, wid: u32, flags: usize) -> bool {
    use objc2::rc::autoreleasepool;
    use objc2_foundation::NSPoint;
    autoreleasepool(|_| unsafe {
        let Some(cls) = objc2::runtime::AnyClass::get("NSEvent") else {
            return false;
        };
        let uptime: f64 = objc2::runtime::AnyClass::get("NSProcessInfo")
            .map(|c| {
                let info: *mut objc2::runtime::AnyObject = objc2::msg_send![c, processInfo];
                if info.is_null() {
                    0.0
                } else {
                    objc2::msg_send![info, systemUptime]
                }
            })
            .unwrap_or(0.0);
        let ctx: *mut objc2::runtime::AnyObject = std::ptr::null_mut();
        let ev: *mut objc2::runtime::AnyObject = objc2::msg_send![
            cls,
            otherEventWithType: ty
            location: NSPoint::new(0.0, 0.0)
            modifierFlags: flags
            timestamp: uptime
            windowNumber: (wid as isize)
            context: ctx
            subtype: subtype
            data1: 0isize
            data2: 0isize
        ];
        if ev.is_null() {
            return false;
        }
        let cg = ns_event_cg_event(ev);
        if cg.is_null() {
            return false;
        }
        if !crate::input::skylight::post_to_pid(pid as libc::pid_t, cg, false) {
            CGEventPostToPid(pid as libc::pid_t, cg);
        }
        true
    })
}

fn enforcers() -> &'static Mutex<HashMap<i32, Arc<SyntheticAppFocusEnforcer>>> {
    static REG: OnceLock<Mutex<HashMap<i32, Arc<SyntheticAppFocusEnforcer>>>> = OnceLock::new();
    REG.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn enforcer_for_pid(pid: i32) -> Arc<SyntheticAppFocusEnforcer> {
    enforcers()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entry(pid)
        .or_insert_with(|| Arc::new(SyntheticAppFocusEnforcer::new(pid)))
        .clone()
}

pub fn enforce_background_focus(pid: i32, wid: u32) -> bool {
    pid > 0 && wid != 0 && enforcer_for_pid(pid).enforce_active_state(wid)
}

pub fn note_synthesized_action(pid: i32) {
    if pid > 0 {
        SystemFocusStealPreventer::global().note_synthesized_action(pid);
    }
}

pub fn deactivate_for_pid(pid: i32) {
    if let Some(e) = enforcers()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&pid)
    {
        e.deactivate();
    }
}

pub fn deactivate_all_background_enforcers() {
    let all: Vec<_> = enforcers()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .drain()
        .map(|(_, v)| v)
        .collect();
    for e in all {
        e.deactivate();
    }
}
