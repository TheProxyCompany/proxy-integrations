use super::{
    geometry,
    lifecycle::{set_ax_window_frame_until, with_ax_window_until, EvacuatedWindow},
    types::post_sls_window_move,
    SpaceError, SpaceWindowSummary,
};
use std::time::{Duration, Instant};

pub(super) struct EvacuationTarget {
    pub(super) cid: u32,
    pub(super) space_id: u64,
    pub(super) dest_sid: u64,
    pub(super) dest_bounds: Option<[f64; 4]>,
    pub(super) move_deadline: Instant,
    pub(super) is_virtual_display: bool,
}

pub(super) enum Nudge {
    AlreadyContained,
    Write(Option<bool>),
}

pub(super) enum WindowEvacuation {
    Placed(EvacuatedWindow),
    UnverifiedPlacement(EvacuatedWindow),
    Failed(u32),
}

pub(super) fn evacuate_window(
    target: &EvacuationTarget,
    window: &SpaceWindowSummary,
    ax_budget: &mut Duration,
    remaining_candidates: usize,
) -> WindowEvacuation {
    let slice = *ax_budget / u32::try_from(remaining_candidates.max(1)).unwrap_or(u32::MAX);
    let mut window_ax_budget = slice.min(Duration::from_millis(250));
    let nudge_budget = window_ax_budget / 2;
    let mut moved = EvacuatedWindow::with_ax_state(window.pid, window.window_id, false);
    let mut nudge = None;
    if let Some(bounds) = target.dest_bounds {
        let ax_start = Instant::now();
        let deadline = Some(ax_start + nudge_budget);
        nudge = nudge_window_into_display(window.pid, window.window_id, bounds, deadline).ok();
        moved.ax_verified = match nudge {
            Some(Nudge::Write(result)) => result.is_some(),
            Some(Nudge::AlreadyContained) if target.is_virtual_display => {
                with_ax_window_until(window.pid, window.window_id, deadline, |_| ()).is_some()
            }
            _ => false,
        };
        let spent = ax_start.elapsed();
        window_ax_budget = window_ax_budget.saturating_sub(spent);
        *ax_budget = ax_budget.saturating_sub(spent);
    }
    if target.is_virtual_display
        && !matches!(
            nudge,
            Some(Nudge::AlreadyContained | Nudge::Write(Some(true)))
        )
    {
        return WindowEvacuation::UnverifiedPlacement(moved);
    }
    if let Err(err) = post_sls_window_move(
        target.cid,
        window.window_id,
        target.dest_sid,
        &[target.space_id],
        Some(target.move_deadline),
    ) {
        tracing::warn!(
            space_id = target.space_id,
            window_id = window.window_id,
            error = %err,
            "Could not evacuate window before virtual display release"
        );
        return WindowEvacuation::Failed(window.window_id);
    }
    let placed = target.dest_bounds.is_some_and(|bounds| {
        let ax_start = Instant::now();
        let deadline = Some(ax_start + window_ax_budget);
        let ok = nudge_window_into_display(window.pid, window.window_id, bounds, deadline)
            .is_ok_and(|result| {
                moved.ax_verified |= matches!(result, Nudge::Write(Some(_)));
                confirm_placement(result, window.window_id, bounds, deadline).is_ok()
            });
        *ax_budget = ax_budget.saturating_sub(ax_start.elapsed());
        ok
    });
    if placed {
        WindowEvacuation::Placed(moved)
    } else {
        WindowEvacuation::UnverifiedPlacement(moved)
    }
}

fn window_frame(wid: u32) -> Option<[f64; 4]> {
    crate::windows::window_bounds_by_id(wid).map(|rect| [rect.x, rect.y, rect.width, rect.height])
}

pub(super) fn clamp_window_frame(
    pid: i32,
    wid: u32,
    rect: [f64; 4],
    display: [f64; 4],
    deadline: Option<Instant>,
) -> Result<Option<bool>, SpaceError> {
    let [_, _, old_width, old_height] = rect;
    let [left, top, width, height] = geometry::clamped_frame(old_width, old_height, display)
        .ok_or_else(|| {
            SpaceError::OperationFailed(format!(
                "Invalid display or window bounds for window {wid}"
            ))
        })?;
    let size = (old_width != width || old_height != height).then_some((width, height));
    Ok(set_ax_window_frame_until(
        pid, wid, left, top, size, deadline,
    ))
}

pub(super) fn nudge_window_into_display(
    pid: i32,
    wid: u32,
    display: [f64; 4],
    deadline: Option<Instant>,
) -> Result<Nudge, SpaceError> {
    let rect = window_frame(wid).ok_or_else(|| {
        SpaceError::OperationFailed(format!("No bounds available for window {wid}"))
    })?;
    if geometry::contains(display, rect) {
        return Ok(Nudge::AlreadyContained);
    }
    clamp_window_frame(pid, wid, rect, display, deadline).map(Nudge::Write)
}

pub(super) fn place_window(
    pid: i32,
    wid: u32,
    display: [f64; 4],
    deadline: Option<Instant>,
) -> Result<(), SpaceError> {
    confirm_placement(
        nudge_window_into_display(pid, wid, display, deadline)?,
        wid,
        display,
        deadline,
    )
}

fn confirm_placement(
    nudge: Nudge,
    wid: u32,
    display: [f64; 4],
    deadline: Option<Instant>,
) -> Result<(), SpaceError> {
    if matches!(nudge, Nudge::AlreadyContained) {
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
