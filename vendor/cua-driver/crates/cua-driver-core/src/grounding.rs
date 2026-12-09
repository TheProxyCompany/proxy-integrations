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

tokio::task_local! {
    pub static LOCATOR: Arc<dyn WindowLocator>;
    pub static CAPTURE: RefCell<GroundingCapture>;
    pub static ACTION_FRAME: GroundingFrame;
    pub static PARKED: RefCell<Option<ParkedCursor>>;
}

#[derive(Clone, Copy, Debug)]
pub struct ParkedCursor {
    pub frame: GroundingFrame,
    pub pixels: [f64; 2],
}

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

pub struct WindowGrounding {
    pub targets: Vec<String>,
    pub region: Option<[f64; 4]>,
    pub point: Option<CursorPoint>,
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
    async fn prepare(
        &self,
        registry: &ToolRegistry,
        name: &str,
        args: &mut Value,
    ) -> Result<Option<WindowGrounding>, ToolResult>;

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
    let mut mapped: Vec<[f64; 2]> = Vec::new();
    for &[x, y] in points {
        if ![x, y].iter().all(|value| (0.0..=1.0).contains(value)) {
            return Err(ToolResult::error("Vision returned an invalid point.")
                .with_structured(json!({"code":"invalid_points"})));
        }
        let coords = [
            (left + x * span_x) * 1000.0 / full[0].max(1.0),
            (top + y * span_y) * 1000.0 / full[1].max(1.0),
        ];
        if !mapped
            .iter()
            .any(|old| (old[0] - coords[0]).hypot(old[1] - coords[1]) <= 8.0)
        {
            mapped.push(coords);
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
    }
}
