//! Process-global focus-steal preventer and `1 << 32` annotated-session tap.
//!
//! Guards the user's real frontmost app and active Space while background
//! targets hold synthetic AppKit active/key state (`SyntheticAppFocusEnforcer`).

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const PRIVATE_FOCUS_EVENT_TYPE: u32 = 32;
const PRIVATE_FOCUS_MASK: u64 = 1u64 << 32;
const PROCESS_NOTICE_EVENT_TYPE: u32 = 21;
const PROCESS_NOTICE_MASK: u64 = 1u64 << 21;

const NOTIFY_NEW_FRONT: i64 = 2;
const NOTIFY_LOST_KEY_FOCUS: i64 = 0x1000;
const NOTIFY_KEY_FOCUS_TAKEN: i64 = 0x4000;
const NOTIFY_KEY_FOCUS_RETURNED: i64 = 0x8000;
const NOTIFY_KEY_FOCUS_CHANGED: i64 = 0xF102;
const NOTIFY_LOST_TYPING_FOCUS: i64 = 0xF105;
const NOTIFY_TYPING_FOCUS_CHANGED: i64 = 0xF107;

const FIELD_TARGET_PID: u32 = 39;
const FIELD_SOURCE_PID: u32 = 40;
const FIELD_SUBTYPE: u32 = 64;
const FIELD_THIEF_PID: u32 = 73;

const SESSION_EVENT_TAP: u32 = 1;
const ANNOTATED_SESSION_EVENT_TAP: u32 = 2;
const TAP_DISABLED_TIMEOUT: u32 = 0xFFFF_FFFE;
const TAP_DISABLED_USER_INPUT: u32 = 0xFFFF_FFFF;

const SYNTHESIZED_ACTION_GRACE: Duration = Duration::from_millis(850);
const USER_SWITCH_WINDOW_SECS: f64 = 0.75;

type TapCallback = extern "C" fn(*mut c_void, u32, *mut c_void, *mut c_void) -> *mut c_void;

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn CGEventTapCreate(
        tap: u32,
        place: u32,
        options: u32,
        events: u64,
        cb: TapCallback,
        info: *mut c_void,
    ) -> *mut c_void;
    fn CGEventTapEnable(tap: *mut c_void, enable: bool);
    fn CGEventGetIntegerValueField(event: *mut c_void, field: u32) -> i64;
    fn CGEventSourceSecondsSinceLastEventType(state: i32, event_type: u32) -> f64;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFMachPortCreateRunLoopSource(
        alloc: *const c_void,
        port: *mut c_void,
        order: isize,
    ) -> *mut c_void;
    fn CFMachPortInvalidate(port: *mut c_void);
    fn CFRunLoopGetCurrent() -> *mut c_void;
    fn CFRunLoopAddSource(rl: *mut c_void, src: *mut c_void, mode: *const c_void);
    fn CFRunLoopRun();
    fn CFRunLoopStop(rl: *mut c_void);
    fn CFRelease(cf: *const c_void);
    static kCFRunLoopCommonModes: *const c_void;
}

#[derive(Debug, Clone)]
pub struct DisallowedThiefProcess {
    pub target_pid: i32,
    pub believes_active: bool,
    pub believes_focused: bool,
    pub suppress_menu_dismissal: bool,
    pub menu_pids: HashSet<i32>,
    pub last_action_at: Option<Instant>,
}

struct TapThreadHandle {
    port: usize,
    run_loop: usize,
}

impl TapThreadHandle {
    fn spawn(loc: u32, mask: u64, name: &'static str, cb: TapCallback) -> Option<Self> {
        let (tx, rx) = std::sync::mpsc::sync_channel::<Option<(usize, usize)>>(1);
        std::thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || unsafe {
                let port = CGEventTapCreate(loc, 0, 0, mask, cb, std::ptr::null_mut());
                if port.is_null() {
                    let _ = tx.send(None);
                    return;
                }
                let src = CFMachPortCreateRunLoopSource(std::ptr::null(), port, 0);
                if src.is_null() {
                    CFMachPortInvalidate(port);
                    CFRelease(port);
                    let _ = tx.send(None);
                    return;
                }
                let rl = CFRunLoopGetCurrent();
                CFRunLoopAddSource(rl, src, kCFRunLoopCommonModes);
                CGEventTapEnable(port, true);
                let _ = tx.send(Some((port as usize, rl as usize)));
                CFRunLoopRun();
                CFRelease(src);
                CFRelease(port);
            })
            .ok()?;
        rx.recv_timeout(Duration::from_millis(500))
            .ok()
            .flatten()
            .map(|(port, run_loop)| Self { port, run_loop })
    }

    fn stop(self) {
        unsafe {
            CFMachPortInvalidate(self.port as *mut c_void);
            CFRunLoopStop(self.run_loop as *mut c_void);
        }
    }
}

#[derive(Default)]
struct PreventerInner {
    thieves: HashMap<i32, DisallowedThiefProcess>,
    type32_tap: Option<TapThreadHandle>,
    notice_tap: Option<TapThreadHandle>,
    last_synthesized: Option<(i32, Instant)>,
}

pub struct SystemFocusStealPreventer {
    inner: Mutex<PreventerInner>,
}

impl SystemFocusStealPreventer {
    pub fn global() -> &'static Self {
        static GLOBAL: OnceLock<SystemFocusStealPreventer> = OnceLock::new();
        GLOBAL.get_or_init(|| Self {
            inner: Mutex::new(PreventerInner::default()),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, PreventerInner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn is_type32_tap_armed(&self) -> bool {
        self.lock().type32_tap.is_some()
    }

    pub fn is_app_currently_focused(&self, pid: i32) -> bool {
        self.lock()
            .thieves
            .get(&pid)
            .is_some_and(|e| e.believes_focused)
            || crate::apps::frontmost_pid() == Some(pid)
    }

    /// Public AppKit frontmost process ID (`NSWorkspace.shared.frontmostApplication`).
    /// Never calls unsafe private 1-pointer focus getters on macOS 27.
    pub fn focused_or_frontmost_pid(&self) -> Option<i32> {
        crate::apps::frontmost_pid()
    }

    pub fn note_synthesized_action(&self, pid: i32) {
        let now = Instant::now();
        let mut g = self.lock();
        g.last_synthesized = Some((pid, now));
        if let Some(entry) = g.thieves.get_mut(&pid) {
            entry.last_action_at = Some(now);
        }
    }

    pub fn arm_disallowed_thief(
        &self,
        pid: i32,
        believes_active: bool,
        believes_focused: bool,
    ) -> bool {
        let frontmost = crate::apps::frontmost_pid();
        let mut g = self.lock();
        let now = Instant::now();
        let entry = g
            .thieves
            .entry(pid)
            .or_insert_with(|| DisallowedThiefProcess {
                target_pid: pid,
                believes_active,
                believes_focused,
                suppress_menu_dismissal: false,
                menu_pids: HashSet::new(),
                last_action_at: Some(now),
            });
        entry.believes_active = believes_active;
        entry.believes_focused = believes_focused;
        entry.last_action_at = Some(now);
        g.last_synthesized = Some((pid, now));
        reconcile_taps_locked(&mut g, frontmost)
    }

    pub fn remove_disallowed_thief(&self, pid: i32) {
        let frontmost = crate::apps::frontmost_pid();
        let mut g = self.lock();
        g.thieves.remove(&pid);
        let _ = reconcile_taps_locked(&mut g, frontmost);
    }

    pub fn start_suppressing_menu_dismissal(&self, pid: i32, menu_pid: Option<i32>) {
        if let Some(entry) = self.lock().thieves.get_mut(&pid) {
            entry.suppress_menu_dismissal = true;
            if let Some(mpid) = menu_pid {
                entry.menu_pids.insert(mpid);
            }
        }
    }

    pub fn stop_suppressing_menu_dismissal(&self, pid: i32) {
        if let Some(entry) = self.lock().thieves.get_mut(&pid) {
            entry.suppress_menu_dismissal = false;
            entry.menu_pids.clear();
        }
    }

    pub fn reconcile_taps(&self) {
        let frontmost = crate::apps::frontmost_pid();
        let mut g = self.lock();
        let _ = reconcile_taps_locked(&mut g, frontmost);
    }
}

fn reconcile_taps_locked(inner: &mut PreventerInner, frontmost: Option<i32>) -> bool {
    let needs_type32 = inner
        .thieves
        .values()
        .any(|t| t.believes_active && frontmost != Some(t.target_pid));
    if needs_type32 && inner.type32_tap.is_none() {
        inner.type32_tap = TapThreadHandle::spawn(
            ANNOTATED_SESSION_EVENT_TAP,
            PRIVATE_FOCUS_MASK,
            "cua-sky-tap32",
            type32_tap_callback,
        );
    } else if !needs_type32 {
        if let Some(tap) = inner.type32_tap.take() {
            tap.stop();
        }
    }

    let needs_notice = !inner.thieves.is_empty();
    if needs_notice && inner.notice_tap.is_none() {
        inner.notice_tap = TapThreadHandle::spawn(
            SESSION_EVENT_TAP,
            PROCESS_NOTICE_MASK,
            "cua-sky-notice21",
            process_notice_tap_callback,
        );
    } else if !needs_notice {
        if let Some(tap) = inner.notice_tap.take() {
            tap.stop();
        }
    }
    !needs_type32 || inner.type32_tap.is_some()
}

fn user_intervened_recently() -> bool {
    [1u32, 3u32, 12u32].into_iter().any(|kind| {
        let secs = unsafe { CGEventSourceSecondsSinceLastEventType(1, kind) };
        secs.is_finite() && secs < USER_SWITCH_WINDOW_SECS
    })
}

fn release_latest_theft() {
    if let Some(probe_id) = crate::input::skylight::steal_key_focus() {
        let _ = crate::input::skylight::release_key_focus(probe_id);
        for candidate in (1..=3).map(|d| probe_id - d).filter(|&id| id > 0) {
            if crate::input::skylight::release_key_focus(candidate) == 0 {
                break;
            }
        }
    }
}

extern "C" fn type32_tap_callback(
    _proxy: *mut c_void,
    event_type: u32,
    event: *mut c_void,
    _info: *mut c_void,
) -> *mut c_void {
    if event_type == TAP_DISABLED_TIMEOUT || event_type == TAP_DISABLED_USER_INPUT {
        if let Some(port) = SystemFocusStealPreventer::global()
            .lock()
            .type32_tap
            .as_ref()
            .map(|t| t.port)
        {
            unsafe { CGEventTapEnable(port as *mut c_void, true) };
        }
        return event;
    }
    if event.is_null()
        || event_type != PRIVATE_FOCUS_EVENT_TYPE
        || crate::input::skylight::foreground_turn_active()
        || user_intervened_recently()
    {
        return event;
    }
    let own_pid = std::process::id() as i32;
    let src_pid = unsafe { CGEventGetIntegerValueField(event, FIELD_SOURCE_PID) } as i32;
    let dst_pid = unsafe { CGEventGetIntegerValueField(event, FIELD_TARGET_PID) } as i32;
    let thief_pid = unsafe { CGEventGetIntegerValueField(event, FIELD_THIEF_PID) } as i32;
    if src_pid == own_pid && dst_pid == own_pid && thief_pid <= 0 {
        return event;
    }
    let front = crate::apps::frontmost_pid();
    let suppress = SystemFocusStealPreventer::global()
        .lock()
        .thieves
        .values()
        .any(|e| {
            let hit = e.target_pid == src_pid
                || e.target_pid == dst_pid
                || e.target_pid == thief_pid
                || e.menu_pids.contains(&src_pid)
                || e.menu_pids.contains(&thief_pid);
            let armed = e
                .last_action_at
                .is_some_and(|t| t.elapsed() <= SYNTHESIZED_ACTION_GRACE)
                || e.believes_active;
            hit && armed && front != Some(e.target_pid)
        });
    if suppress {
        std::ptr::null_mut()
    } else {
        event
    }
}

extern "C" fn process_notice_tap_callback(
    _proxy: *mut c_void,
    event_type: u32,
    event: *mut c_void,
    _info: *mut c_void,
) -> *mut c_void {
    if event_type == TAP_DISABLED_TIMEOUT || event_type == TAP_DISABLED_USER_INPUT {
        if let Some(port) = SystemFocusStealPreventer::global()
            .lock()
            .notice_tap
            .as_ref()
            .map(|t| t.port)
        {
            unsafe { CGEventTapEnable(port as *mut c_void, true) };
        }
        return event;
    }
    if event.is_null()
        || event_type != PROCESS_NOTICE_EVENT_TYPE
        || crate::input::skylight::foreground_turn_active()
    {
        return event;
    }
    let subtype = unsafe { CGEventGetIntegerValueField(event, FIELD_SUBTYPE) };
    if !matches!(
        subtype,
        NOTIFY_NEW_FRONT
            | NOTIFY_LOST_KEY_FOCUS
            | NOTIFY_KEY_FOCUS_TAKEN
            | NOTIFY_KEY_FOCUS_RETURNED
            | NOTIFY_KEY_FOCUS_CHANGED
            | NOTIFY_LOST_TYPING_FOCUS
            | NOTIFY_TYPING_FOCUS_CHANGED
    ) {
        return event;
    }
    let thief_pid = unsafe { CGEventGetIntegerValueField(event, FIELD_THIEF_PID) } as i32;
    let dst_pid = unsafe { CGEventGetIntegerValueField(event, FIELD_TARGET_PID) } as i32;
    let front = crate::apps::frontmost_pid();
    let (loss, menu_close) = {
        let g = SystemFocusStealPreventer::global().lock();
        let loss = matches!(
            subtype,
            NOTIFY_LOST_KEY_FOCUS
                | NOTIFY_KEY_FOCUS_TAKEN
                | NOTIFY_LOST_TYPING_FOCUS
                | NOTIFY_NEW_FRONT
        ) && g.thieves.values().any(|e| {
            (e.target_pid == thief_pid || e.menu_pids.contains(&thief_pid))
                && front != Some(e.target_pid)
        }) && !user_intervened_recently();
        let menu_close = subtype == NOTIFY_KEY_FOCUS_TAKEN
            && g.thieves.values().any(|e| {
                e.suppress_menu_dismissal
                    && (e.target_pid == dst_pid || e.menu_pids.contains(&dst_pid))
            });
        (loss, menu_close)
    };
    if menu_close {
        return std::ptr::null_mut();
    }
    if loss {
        if subtype == NOTIFY_KEY_FOCUS_TAKEN || subtype == NOTIFY_LOST_KEY_FOCUS {
            std::thread::spawn(release_latest_theft);
        }
        return std::ptr::null_mut();
    }
    event
}
