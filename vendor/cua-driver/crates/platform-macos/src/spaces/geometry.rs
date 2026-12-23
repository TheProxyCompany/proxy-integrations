fn usable_bounds([left, top, width, height]: [f64; 4]) -> [f64; 4] {
    let inset = if height > 200.0 { 40.0 } else { 0.0 };
    [left, top + inset, width, height - inset]
}

pub(super) fn contains(display: [f64; 4], [x, y, w, h]: [f64; 4]) -> bool {
    let [left, top, width, height] = usable_bounds(display);
    w > 0.0 && h > 0.0 && x >= left && y >= top && x + w <= left + width && y + h <= top + height
}

pub(super) fn clamped_frame(width: f64, height: f64, display: [f64; 4]) -> Option<[f64; 4]> {
    let [left, top, available_width, available_height] = usable_bounds(display);
    if !display
        .into_iter()
        .chain([width, height])
        .all(f64::is_finite)
        || [width, height, available_width, available_height]
            .into_iter()
            .any(|dimension| dimension <= 0.0)
    {
        return None;
    }
    let width = width.min(available_width);
    let height = height.min(available_height);
    Some([
        left + (available_width - width).min(80.0),
        top + (available_height - height).min(20.0),
        width,
        height,
    ])
}
