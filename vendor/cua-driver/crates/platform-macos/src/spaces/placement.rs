use super::{geometry, lifecycle::set_ax_window_frame_until, SpaceError};
use std::time::{Duration, Instant};

fn window_frame(wid: u32) -> Option<[f64; 4]> {
    crate::windows::window_bounds_by_id(wid).map(|rect| [rect.x, rect.y, rect.width, rect.height])
}

pub(super) fn clamp_window_frame(
    pid: i32,
    wid: u32,
    rect: [f64; 4],
    display: [f64; 4],
    deadline: Option<Instant>,
) -> Result<(), SpaceError> {
    let [_, _, old_width, old_height] = rect;
    let [left, top, width, height] = geometry::clamped_frame(old_width, old_height, display)
        .ok_or_else(|| {
            SpaceError::OperationFailed(format!(
                "Invalid display or window bounds for window {wid}"
            ))
        })?;
    let size = (old_width != width || old_height != height).then_some((width, height));
    set_ax_window_frame_until(pid, wid, left, top, size, deadline);
    Ok(())
}

pub(super) fn nudge_window_into_display(
    pid: i32,
    wid: u32,
    display: [f64; 4],
    deadline: Option<Instant>,
) -> Result<bool, SpaceError> {
    let rect = window_frame(wid).ok_or_else(|| {
        SpaceError::OperationFailed(format!("No bounds available for window {wid}"))
    })?;
    if geometry::contains(display, rect) {
        return Ok(true);
    }
    clamp_window_frame(pid, wid, rect, display, deadline)?;
    Ok(false)
}

pub(super) fn place_window(
    pid: i32,
    wid: u32,
    display: [f64; 4],
    deadline: Option<Instant>,
) -> Result<(), SpaceError> {
    if nudge_window_into_display(pid, wid, display, deadline)? {
        return Ok(());
    }
    for _ in 0..10 {
        if window_frame(wid).is_some_and(|rect| geometry::contains(display, rect)) {
            return Ok(());
        }
        let wait = Duration::from_millis(20);
        if deadline.is_some_and(|end| Instant::now() + wait >= end) {
            break;
        }
        std::thread::sleep(wait);
    }
    Err(SpaceError::OperationFailed(format!(
        "Window {wid} does not fit within the destination display after placement"
    )))
}
