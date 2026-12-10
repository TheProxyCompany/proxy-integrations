use std::{cell::RefCell, sync::Arc};

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::{protocol::ToolResult, tool::ToolRegistry};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GroundingFrame {
    pub pid: i32,
    pub window_id: u32,
    pub bounds: [f64; 4],
    pub native: [u32; 2],
    pub canvas: [u32; 2],
    pub scale: f64,
}

#[derive(Debug)]
pub enum GroundingImage {
    Observation(Vec<u8>),
    Action { id: String, png: Arc<[u8]> },
}

impl AsRef<[u8]> for GroundingImage {
    fn as_ref(&self) -> &[u8] {
        match self {
            Self::Observation(png) => png,
            Self::Action { png, .. } => png,
        }
    }
}

#[derive(Debug, Default)]
pub struct GroundingCapture {
    pub publish_action: bool,
    pub capture: Option<(GroundingFrame, GroundingImage)>,
}

impl GroundingCapture {
    pub fn new(publish_action: bool) -> Self {
        Self {
            publish_action,
            capture: None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct GroundingAuthSeed {
    pub permission_name: String,
    pub public_args: Value,
}

tokio::task_local! {
    pub static LOCATOR: Arc<dyn WindowLocator>;
    pub static CAPTURE: RefCell<GroundingCapture>;
    pub static ACTION_FRAME: GroundingFrame;
    pub static PARKED: RefCell<Option<ParkedCursor>>;
    pub static CLEAR_PARKED: bool;
    pub static GROUNDING_AUTH: GroundingAuthSeed;
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ParkedCursor {
    pub frame: GroundingFrame,
    pub pixels: [f64; 2],
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CursorPoint {
    Normalized([f64; 2]),
    Parked(ParkedCursor),
}

impl CursorPoint {
    pub fn pixels(self, frame: GroundingFrame) -> Result<[f64; 2], ToolResult> {
        match self {
            Self::Normalized([x, y]) => Ok([
                x * f64::from(frame.canvas[0] - 1) / 1000.0,
                y * f64::from(frame.canvas[1] - 1) / 1000.0,
            ]),
            Self::Parked(cursor) if cursor.frame == frame => Ok(cursor.pixels),
            Self::Parked(_) => Err(ToolResult::error(
                "The window frame changed. Park the cursor again before clicking.",
            )
            .with_structured(json!({"code":"cursor_frame_changed"}))),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct WindowGrounding {
    pub targets: Vec<String>,
    pub region: Option<[f64; 4]>,
    pub point: Option<CursorPoint>,
    pub pid: Option<i32>,
    pub window_id: Option<u32>,
}

pub enum Grounded {
    Locations(ToolResult),
    Point {
        capture: String,
        frame: GroundingFrame,
        pixels: [f64; 2],
    },
}

impl WindowGrounding {
    pub(crate) async fn run(
        self,
        locator: &dyn WindowLocator,
        registry: &ToolRegistry,
        args: &Value,
        locate: bool,
    ) -> Result<Grounded, ToolResult> {
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            locator.resolve(registry, self, args, locate),
        )
        .await
        .map_err(|_| {
            ToolResult::error("Window grounding exceeded 30 seconds.")
                .with_structured(json!({"code":"vision_timeout"}))
        })?
    }
}

#[async_trait]
pub trait WindowLocator: Send + Sync {
    fn window_owner_pid(&self, _window_id: u32) -> Option<i32> {
        None
    }

    async fn resolve(
        &self,
        registry: &ToolRegistry,
        request: WindowGrounding,
        args: &Value,
        locate: bool,
    ) -> Result<Grounded, ToolResult>;
}

pub fn pointer_tool(name: &str) -> bool {
    matches!(
        name,
        "click" | "left_click" | "right_click" | "double_click" | "move_cursor"
    )
}

pub(crate) fn native_tool(name: &str) -> &str {
    match name {
        "left_click" => "click",
        "computer_point" => "locate",
        other => other,
    }
}

fn invalid_grounding() -> ToolResult {
    ToolResult::error("Use one target selector and a valid window. Coordinates are in 0..1000.")
        .with_structured(json!({"code":"invalid_arguments"}))
}

fn parse_field<T: serde::de::DeserializeOwned>(
    args: &Value,
    name: &str,
) -> Result<Option<T>, ToolResult> {
    args.get(name)
        .map(T::deserialize)
        .transpose()
        .map_err(|_| invalid_grounding())
}

fn parse_target_text(value: &Value) -> Result<String, ToolResult> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty() && text.chars().take(513).count() <= 512)
        .map(str::to_owned)
        .ok_or_else(invalid_grounding)
}

/// Pure, side-effect-free selector parser shared by direct dispatch and
/// `run_steps` batch preflight. Never touches WindowServer, cursor state, or
/// network services, and returns `Ok(None)` when a pointer call uses legacy or
/// semantic accessibility arguments.
pub fn parse_grounding_selector(
    name: &str,
    args: &Value,
) -> Result<Option<WindowGrounding>, ToolResult> {
    let fields = args.as_object().ok_or_else(invalid_grounding)?;
    let locate = matches!(name, "locate" | "computer_point");
    let has = |keys: &[&str]| keys.iter().any(|key| fields.contains_key(*key));
    let legacy = has(&[
        "scope",
        "x",
        "y",
        "x_norm",
        "y_norm",
        "from_zoom",
        "capture_id",
        "debug_image_out",
    ]) || args["target"].is_object();
    let semantic = has(&[
        "element_token",
        "match_label",
        "match_role",
        "element_index",
    ]);
    let language = args["target"].is_string() || has(&["targets", "region_norm", "object"]);
    if name == "left_click" && has(&["count", "button"]) {
        return Err(invalid_grounding());
    }
    if !locate && (legacy || semantic) {
        return if language || has(&["coordinate"]) || (name == "left_click" && legacy) {
            Err(invalid_grounding())
        } else {
            Ok(None)
        };
    }
    if fields.keys().any(|key| {
        !matches!(
            key.as_str(),
            "pid" | "window_id" | "session" | "target" | "region_norm"
        ) && !(key == "object" && name == "computer_point")
            && !(key == "targets" && locate)
            && !(key == "coordinate" && name == "move_cursor")
            && !(!locate
                && matches!(
                    key.as_str(),
                    "delivery_mode" | "modifier" | "capture_after" | "post_action_wait"
                ))
    }) {
        return Err(invalid_grounding());
    }
    let coordinate = parse_field::<[f64; 2]>(args, "coordinate")?;
    let targets = match (
        args.get("target").or(args.get("object")),
        args.get("targets"),
    ) {
        (Some(value), None) if !has(&["object"]) || !has(&["target"]) => {
            vec![parse_target_text(value)?]
        }
        (None, Some(Value::Array(values))) if locate && (1..=16).contains(&values.len()) => values
            .iter()
            .map(parse_target_text)
            .collect::<Result<Vec<_>, _>>()?,
        (None, None) if !locate => Vec::new(),
        _ => return Err(invalid_grounding()),
    };
    let region = parse_field::<[f64; 4]>(args, "region_norm")?;
    if coordinate
        .iter()
        .flatten()
        .chain(region.iter().flatten())
        .any(|number| !(0.0..=1000.0).contains(number))
        || region.is_some_and(|bounds| {
            targets.is_empty() || bounds[0] >= bounds[2] || bounds[1] >= bounds[3]
        })
        || (coordinate.is_some() && !targets.is_empty())
        || (name == "move_cursor" && coordinate.is_none() && targets.is_empty())
    {
        return Err(invalid_grounding());
    }
    let pid = parse_field::<i32>(args, "pid")?;
    let window_id = parse_field::<u32>(args, "window_id")?;
    if pid.is_some_and(|pid| pid <= 0) || window_id == Some(0) {
        return Err(invalid_grounding());
    }
    Ok(Some(WindowGrounding {
        targets,
        region,
        point: coordinate.map(CursorPoint::Normalized),
        pid,
        window_id,
    }))
}

pub fn strip_grounding_fields(args: &mut Value) {
    if let Some(object) = args.as_object_mut() {
        for key in ["target", "targets", "object", "coordinate", "region_norm"] {
            object.remove(key);
        }
    }
}

pub fn normalized_tuple(length: usize) -> Value {
    json!({"type":"array","items":{"type":"number","minimum":0,"maximum":1000},"minItems":length,"maxItems":length})
}

pub fn pointer_schema(name: &str, mut schema: Value) -> Value {
    let fields = schema["properties"].as_object_mut().unwrap();
    for key in [
        "x",
        "y",
        "x_norm",
        "y_norm",
        "from_zoom",
        "debug_image_out",
        "capture_id",
        "scope",
        "cursor_id",
        "button",
        "count",
    ] {
        fields.remove(key);
    }
    fields.insert(
        "target".into(),
        json!({"type":"string","minLength":1,"maxLength":512}),
    );
    fields.insert("region_norm".into(), normalized_tuple(4));
    if name == "move_cursor" {
        fields.insert("coordinate".into(), normalized_tuple(2));
        schema
            .as_object_mut()
            .unwrap()
            .insert("not".into(), json!({"required":["target","coordinate"]}));
    }
    schema.as_object_mut().unwrap().remove("required");
    schema
}

pub fn crop(image: &[u8], region: [f64; 4]) -> Result<(Vec<u8>, [f64; 4]), image::ImageError> {
    let source = image::load_from_memory(image)?;
    let (width, height) = (source.width(), source.height());
    let pixel = |value: f64, size: u32| value * f64::from(size) / 1000.0;
    let left = (pixel(region[0], width).floor() as u32).min(width - 1);
    let top = (pixel(region[1], height).floor() as u32).min(height - 1);
    let right = (pixel(region[2], width).ceil() as u32).clamp(left + 1, width);
    let bottom = (pixel(region[3], height).ceil() as u32).clamp(top + 1, height);
    let mut output = std::io::Cursor::new(Vec::new());
    source
        .crop_imm(left, top, right - left, bottom - top)
        .write_to(&mut output, image::ImageFormat::Png)?;
    Ok((
        output.into_inner(),
        [
            f64::from(left),
            f64::from(top),
            f64::from(right - left - 1),
            f64::from(bottom - top - 1),
        ],
    ))
}

pub fn candidates(
    points: &[[f64; 2]],
    [left, top, span_x, span_y]: [f64; 4],
    full: [f64; 2],
) -> Result<Vec<[f64; 2]>, ToolResult> {
    let mut seen_pixels: Vec<[i64; 2]> = Vec::new();
    let mut mapped: Vec<[f64; 2]> = Vec::new();
    for &[x, y] in points {
        if ![x, y].iter().all(|value| (0.0..=1.0).contains(value)) {
            return Err(ToolResult::error("Vision returned an invalid point.")
                .with_structured(json!({"code":"invalid_points"})));
        }
        let px = left + x * span_x;
        let py = top + y * span_y;
        let source_pixel = [px.round() as i64, py.round() as i64];
        if !seen_pixels.contains(&source_pixel) {
            seen_pixels.push(source_pixel);
            mapped.push([px * 1000.0 / full[0].max(1.0), py * 1000.0 / full[1].max(1.0)]);
        }
    }
    Ok(mapped)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{DynamicImage, GrayImage, Luma};

    #[test]
    fn remapped_points_land_on_the_pixels_seen_in_the_crop() {
        let source =
            GrayImage::from_fn(257, 129, |col, row| Luma([((col + 11 * row) % 251) as u8]));
        let mut encoded = std::io::Cursor::new(Vec::new());
        DynamicImage::ImageLuma8(source.clone())
            .write_to(&mut encoded, image::ImageFormat::Png)
            .unwrap();
        let (bytes, bounds) = crop(encoded.get_ref(), [73.4, 110.7, 881.2, 917.9]).unwrap();
        let clipped = image::load_from_memory(&bytes).unwrap().into_luma8();
        assert_eq!(clipped.dimensions(), (209, 105));
        for (col, row, pixel) in clipped.enumerate_pixels() {
            let point = [
                f64::from(col) / f64::from(clipped.width() - 1),
                f64::from(row) / f64::from(clipped.height() - 1),
            ];
            let mapped = candidates(&[point, point], bounds, [256.0, 128.0]).unwrap();
            let [only] = mapped.as_slice() else {
                panic!("duplicate points must coalesce")
            };
            assert!((only[0] - f64::from(col + 18) * 1000.0 / 256.0).abs() < 1.0);
            assert!((only[1] - f64::from(row + 14) * 1000.0 / 128.0).abs() < 1.0);
            assert_eq!(
                source.get_pixel(
                    (only[0] * 0.256).round() as u32,
                    (only[1] * 0.128).round() as u32
                ),
                pixel
            );
        }
        assert!(candidates(&[[f64::NAN, 0.0]], bounds, [256.0, 128.0]).is_err());
        assert_eq!(
            candidates(&[[0.0, 0.0], [1.0, 1.0]], bounds, [256.0, 128.0])
                .unwrap()
                .len(),
            2
        );
        // Distinct pixels (e.g. x=1000 vs x=1024 on a 3840x2160 canvas) stay separate.
        let wide = [0.0, 0.0, 3839.0, 2159.0];
        let nearby = candidates(
            &[
                [1000.0 / 3839.0, 500.0 / 2159.0],
                [1024.0 / 3839.0, 500.0 / 2159.0],
            ],
            wide,
            [3839.0, 2159.0],
        )
        .unwrap();
        assert_eq!(nearby.len(), 2);
    }
}
