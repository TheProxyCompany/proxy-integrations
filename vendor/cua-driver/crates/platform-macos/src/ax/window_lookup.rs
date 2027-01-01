//! Pure off-Space and virtual-display `AXWindow` lookup helpers.
//!
//! macOS omits windows on other Spaces from `AXWindows`. These helpers recover
//! the exact `AXWindow` for a requested `CGWindowID` using pure read-only AX
//! attributes (`AXFocusedWindow`, `AXMainWindow`, `AXFocusedUIElement ->
//! AXWindow`) followed by the bounded `_AXUIElementCreateWithRemoteToken` probe.
//! They never inject focus events, sleep, or mutate enablement attributes.

use core_foundation::base::{CFRelease, CFTypeRef, TCFType};
use std::time::{Duration, Instant};

use super::bindings::{
    _AXUIElementCreateWithRemoteToken, ax_get_window_id, copy_ax_windows, copy_element_attr,
    copy_string_attr, AXUIElementRef, AXUIElementSetMessagingTimeout,
};

/// CGWindowIDs of `pid`'s `AXWindows`, or `None` when that list cannot be
/// read: the process is not trusted for Accessibility, the app does not
/// answer within a short timeout, or AX reports an error.
pub fn ax_window_ids_of_pid(pid: i32) -> Option<std::collections::HashSet<u32>> {
    use super::bindings::{
        kAXErrorSuccess, AXIsProcessTrusted, AXUIElementCopyAttributeValue,
        AXUIElementCreateApplication, AXUIElementGetTypeID,
    };
    use core_foundation::array::CFArray;
    use core_foundation::base::TCFType;
    use core_foundation::string::CFString as CFStr;
    unsafe {
        if !AXIsProcessTrusted() {
            return None;
        }
        let app = AXUIElementCreateApplication(pid);
        if app.is_null() {
            return None;
        }
        AXUIElementSetMessagingTimeout(app, AX_WINDOW_IDS_TIMEOUT_SECONDS);
        let attr = CFStr::new("AXWindows");
        let mut value: CFTypeRef = std::ptr::null();
        let err = AXUIElementCopyAttributeValue(app, attr.as_concrete_TypeRef(), &mut value);
        CFRelease(app as CFTypeRef);
        if err != kAXErrorSuccess || value.is_null() {
            return None;
        }
        if core_foundation::base::CFGetTypeID(value) != CFArray::<CFTypeRef>::type_id() {
            CFRelease(value);
            return None;
        }
        let arr = CFArray::<CFTypeRef>::wrap_under_create_rule(value as _);
        let ax_type_id = AXUIElementGetTypeID();
        Some(
            (0..arr.len())
                .filter_map(|i| {
                    let item = *arr.get(i)?;
                    (!item.is_null() && core_foundation::base::CFGetTypeID(item) == ax_type_id)
                        .then(|| ax_get_window_id(item as AXUIElementRef))
                        .flatten()
                })
                .collect(),
        )
    }
}

/// AX messaging timeout for [`ax_window_ids_of_pid`], in seconds. Window
/// enumeration calls it once per app, so a hung app must not stall it.
const AX_WINDOW_IDS_TIMEOUT_SECONDS: f32 = 0.25;

/// Highest AX element id probed when looking for an off-Space window.
/// Long-lived browsers allocate window AX element ids well past 2,000.
const MAX_REMOTE_TOKEN_ELEMENT_ID: u64 = 100_000;

/// Shared budget for starting and timing IPCs during one probe.
const REMOTE_TOKEN_PROBE_DEADLINE: Duration = Duration::from_millis(500);

const MAX_CACHED_WINDOW_ELEMENTS: usize = 512;

fn known_window_elements() -> &'static std::sync::Mutex<std::collections::HashMap<(i32, u32), u64>>
{
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<(i32, u32), u64>>,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

pub(crate) fn timeout_seconds(deadline: Option<Instant>, cap: f32) -> Option<f32> {
    let remaining = deadline.map_or(cap, |end| {
        end.saturating_duration_since(Instant::now()).as_secs_f32()
    });
    (remaining > 0.001).then_some(remaining.min(cap))
}

pub(crate) unsafe fn set_ax_timeout(
    element: AXUIElementRef,
    deadline: Option<Instant>,
    cap: f32,
) -> bool {
    timeout_seconds(deadline, cap).is_some_and(|seconds| {
        AXUIElementSetMessagingTimeout(element, seconds) == super::bindings::kAXErrorSuccess
    })
}

unsafe fn probe_remote_token_candidate(
    pid: i32,
    window_id: u32,
    element_id: u64,
    deadline: Instant,
) -> Option<AXUIElementRef> {
    if timeout_seconds(Some(deadline), REMOTE_TOKEN_CANDIDATE_TIMEOUT_SECONDS).is_none() {
        return None;
    }
    let token = core_foundation::data::CFData::from_buffer(&remote_token_bytes(pid, element_id));
    let element = _AXUIElementCreateWithRemoteToken(token.as_concrete_TypeRef());
    if element.is_null() {
        return None;
    }
    let set_remaining_timeout = || {
        set_ax_timeout(
            element,
            Some(deadline),
            REMOTE_TOKEN_CANDIDATE_TIMEOUT_SECONDS,
        )
    };
    if set_remaining_timeout()
        && ax_get_window_id(element) == Some(window_id)
        && set_remaining_timeout()
        && copy_string_attr(element, "AXRole").as_deref() == Some("AXWindow")
        && Instant::now() < deadline
    {
        // Restore default messaging timeout so full subtree walks do not time out.
        AXUIElementSetMessagingTimeout(element, 0.0);
        return Some(element);
    }
    CFRelease(element as CFTypeRef);
    None
}

/// Per-candidate AX messaging timeout during the probe, in seconds.
const REMOTE_TOKEN_CANDIDATE_TIMEOUT_SECONDS: f32 = 0.025;

/// The 20-byte remote token AX uses to identify one element of `pid`.
pub(crate) fn remote_token_bytes(pid: i32, element_id: u64) -> [u8; 20] {
    const COCOA_TOKEN_MAGIC: i32 = 0x636f_636f; // 'coco'
    let mut token = [0u8; 20];
    token[0..4].copy_from_slice(&pid.to_ne_bytes());
    token[8..12].copy_from_slice(&COCOA_TOKEN_MAGIC.to_ne_bytes());
    token[12..20].copy_from_slice(&element_id.to_ne_bytes());
    token
}

/// Find the `AXWindow` element for `window_id` when `AXWindows` omits it:
/// macOS drops windows on other Spaces from that list. Probes the app's AX
/// element ids through `_AXUIElementCreateWithRemoteToken` and returns only an
/// element whose role is `AXWindow` AND whose `_AXUIElementGetWindow` equals
/// `window_id`, so the result is exactly as strong as an `AXWindows` match.
/// Returns a retained element the caller must release.
///
/// # Safety
///
/// The caller must release any returned element exactly once with `CFRelease`.
pub unsafe fn copy_ax_window_by_remote_token(pid: i32, window_id: u32) -> Option<AXUIElementRef> {
    copy_ax_window_by_remote_token_until(pid, window_id, None)
}

unsafe fn copy_ax_window_by_remote_token_until(
    pid: i32,
    window_id: u32,
    caller_deadline: Option<Instant>,
) -> Option<AXUIElementRef> {
    let probe_end = Instant::now() + REMOTE_TOKEN_PROBE_DEADLINE;
    let deadline = caller_deadline.map_or(probe_end, |end| end.min(probe_end));
    let cached_id = known_window_elements()
        .try_lock()
        .ok()
        .and_then(|cache| cache.get(&(pid, window_id)).copied());
    if let Some(element_id) = cached_id {
        if let Some(element) = probe_remote_token_candidate(pid, window_id, element_id, deadline) {
            return Some(element);
        }
        timeout_seconds(Some(deadline), REMOTE_TOKEN_CANDIDATE_TIMEOUT_SECONDS)?;
        if let Ok(mut cache) = known_window_elements().try_lock() {
            if cache.get(&(pid, window_id)) == Some(&element_id) {
                cache.remove(&(pid, window_id));
            }
        }
    }

    for element_id in 0..MAX_REMOTE_TOKEN_ELEMENT_ID {
        timeout_seconds(Some(deadline), REMOTE_TOKEN_CANDIDATE_TIMEOUT_SECONDS)?;
        if let Some(element) = probe_remote_token_candidate(pid, window_id, element_id, deadline) {
            if let Ok(mut cache) = known_window_elements().try_lock() {
                if cache.len() >= MAX_CACHED_WINDOW_ELEMENTS {
                    cache.clear();
                }
                cache.insert((pid, window_id), element_id);
            }
            return Some(element);
        }
    }
    None
}

/// Pure read-only fallback when `AXWindows` omits `window_id`: checks
/// `AXFocusedWindow`, `AXMainWindow`, and `AXFocusedUIElement -> AXWindow`.
unsafe fn copy_ax_window_by_app_attrs(
    app: AXUIElementRef,
    window_id: u32,
    ready: impl Fn(AXUIElementRef) -> bool,
) -> Option<AXUIElementRef> {
    let attr = |element, name| {
        ready(element)
            .then(|| copy_element_attr(element, name))
            .flatten()
    };
    let matching = |win| {
        if ready(win) && ax_get_window_id(win) == Some(window_id) {
            Some(win)
        } else {
            CFRelease(win as CFTypeRef);
            None
        }
    };
    ["AXFocusedWindow", "AXMainWindow"]
        .into_iter()
        .find_map(|name| attr(app, name).and_then(matching))
        .or_else(|| {
            let focused = attr(app, "AXFocusedUIElement")?;
            let window = attr(focused, "AXWindow");
            CFRelease(focused as CFTypeRef);
            window.and_then(matching)
        })
}

/// Whether to run the remote-token probe for a window `AXWindows` omitted.
pub(crate) fn should_probe_off_space_window(
    listed_in_ax_windows: bool,
    space_view: impl FnOnce() -> Option<crate::windows::WindowSpaceView>,
) -> bool {
    if listed_in_ax_windows {
        return false;
    }
    match space_view() {
        Some(view) => match view.on_current_space {
            Some(false) => true,
            Some(true) => !view.is_on_screen,
            None => false,
        },
        None => false,
    }
}

/// `AXWindows` of `pid`'s application element, plus the requested window when
/// `AXWindows` does not list it because it is on another Space or virtual
/// display. Pure read-only lookup; returns retained elements the caller must
/// release.
///
/// # Safety
///
/// `app` must be the valid application element of `pid`, and the caller must
/// release every returned element.
pub unsafe fn copy_ax_windows_including(
    app: AXUIElementRef,
    pid: i32,
    window_id: u32,
) -> Vec<AXUIElementRef> {
    copy_ax_windows_including_until(app, pid, window_id, None)
}

pub(crate) unsafe fn copy_ax_windows_including_until(
    app: AXUIElementRef,
    pid: i32,
    window_id: u32,
    deadline: Option<Instant>,
) -> Vec<AXUIElementRef> {
    let ready = |element| deadline.is_none() || set_ax_timeout(element, deadline, 2.0);
    if !ready(app) {
        return Vec::new();
    }
    let mut windows = copy_ax_windows(app);
    let listed = windows
        .iter()
        .any(|&window| ready(window) && ax_get_window_id(window) == Some(window_id));
    if listed {
        return windows;
    }
    if let Some(win) = copy_ax_window_by_app_attrs(app, window_id, ready) {
        windows.push(win);
        return windows;
    }
    if timeout_seconds(deadline, 2.0).is_some()
        && (crate::spaces::is_window_on_virtual_display(window_id)
            || should_probe_off_space_window(false, || {
                crate::windows::window_space_view_by_id(window_id)
            }))
    {
        windows.extend(copy_ax_window_by_remote_token_until(
            pid, window_id, deadline,
        ));
    }
    windows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::windows::WindowSpaceView;

    #[test]
    fn remote_token_layout_is_pid_zero_coco_element_id() {
        let token = remote_token_bytes(0x0102_0304, 42);
        assert_eq!(&token[0..4], &0x0102_0304i32.to_ne_bytes());
        assert_eq!(&token[4..8], &[0, 0, 0, 0]);
        assert_eq!(&token[8..12], &0x636f_636fi32.to_ne_bytes());
        assert_eq!(&token[12..20], &42u64.to_ne_bytes());
    }

    fn space_view(on_current_space: Option<bool>, is_on_screen: bool) -> WindowSpaceView {
        WindowSpaceView {
            on_current_space,
            is_on_screen,
        }
    }

    #[test]
    fn off_space_probe_runs_only_for_unlisted_off_space_windows() {
        assert!(should_probe_off_space_window(false, || Some(space_view(
            Some(false),
            false
        ))));
        assert!(!should_probe_off_space_window(false, || Some(space_view(
            Some(true),
            true
        ))));
        assert!(!should_probe_off_space_window(false, || None));
        assert!(!should_probe_off_space_window(false, || Some(space_view(
            None, false
        ))));
        assert!(!should_probe_off_space_window(true, || {
            panic!("listed windows must not query Space membership")
        }));
    }

    #[test]
    fn off_space_probe_runs_for_a_current_space_window_reported_off_screen() {
        assert!(should_probe_off_space_window(false, || Some(space_view(
            Some(true),
            false
        ))));
    }
}
