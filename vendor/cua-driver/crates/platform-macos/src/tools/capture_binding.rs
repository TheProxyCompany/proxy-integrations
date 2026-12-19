//! Thin macOS adapter over the runtime-owned immutable capture service.
//!
//! The common runtime owns registry and session generations plus atomic action
//! admission. Keep its facade calls here so signature changes stay isolated.

use cua_driver_core::{
    capture_runtime::{
        CaptureActionRequest, CaptureBinding, CaptureId, CaptureIdParseError, CapturePublication,
        CaptureService, CaptureTarget, EncodedScreenshotDimensions, NativeActionDimensions,
        ScreenshotToActionTransform,
    },
    grounding::{GroundingFrame, GroundingImage},
    protocol::ToolResult,
};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

const DEFAULT_SESSION_KEY: &str = "default";
const MAX_ENCODED_DIMS_ENTRIES: usize = 64;
const MAX_WINDOW_DIMS_PER_SESSION: usize = 64;

struct EncodedDimEntry {
    session_id: String,
    dims: (u32, u32),
}

#[derive(Default)]
struct EncodedDimsStore {
    entries: HashMap<String, EncodedDimEntry>,
    order: VecDeque<String>,
}

impl EncodedDimsStore {
    fn insert(&mut self, capture_id: String, session_id: String, dims: (u32, u32)) {
        if !self.entries.contains_key(&capture_id) {
            self.order.push_back(capture_id.clone());
        }
        self.entries
            .insert(capture_id, EncodedDimEntry { session_id, dims });
        while self.entries.len() > MAX_ENCODED_DIMS_ENTRIES {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.entries.remove(&oldest);
        }
    }

    fn get(&self, capture_id: &str) -> Option<(u32, u32)> {
        self.entries.get(capture_id).map(|entry| entry.dims)
    }

    fn remove(&mut self, capture_id: &str) {
        if self.entries.remove(capture_id).is_some() {
            self.order.retain(|id| id != capture_id);
        }
    }

    fn remove_session(&mut self, session_id: &str) {
        self.entries
            .retain(|_, entry| entry.session_id != session_id);
        self.order.retain(|id| self.entries.contains_key(id));
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
    }
}

struct SessionScreenshotState {
    desktop_screenshot_scale: f64,
    desktop_screenshot_dims: Option<(u32, u32)>,
    window_screenshot_dims: HashMap<(i32, u32), (u32, u32)>,
}

impl Default for SessionScreenshotState {
    fn default() -> Self {
        Self {
            desktop_screenshot_scale: 1.0,
            desktop_screenshot_dims: None,
            window_screenshot_dims: HashMap::new(),
        }
    }
}

pub(crate) fn normalize_session_key(session_id: Option<&str>) -> &str {
    session_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_SESSION_KEY)
}

#[allow(dead_code)]
pub(crate) fn session_key_from_args(args: &serde_json::Value) -> &str {
    normalize_session_key(args.get("_session_id").and_then(serde_json::Value::as_str))
}

pub(crate) struct MacCaptureBindings {
    service: Arc<CaptureService>,
    encoded_dims: Mutex<EncodedDimsStore>,
    session_states: Mutex<HashMap<String, SessionScreenshotState>>,
}

impl MacCaptureBindings {
    pub(super) fn new(service: Arc<CaptureService>) -> Self {
        Self {
            service,
            encoded_dims: Mutex::new(EncodedDimsStore::default()),
            session_states: Mutex::new(HashMap::new()),
        }
    }

    pub(super) fn encoded_dimensions(&self, capture_id: &str) -> Option<(u32, u32)> {
        self.encoded_dims
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(capture_id)
    }

    pub(crate) fn set_desktop_screenshot_scale(&self, session_id: Option<&str>, scale: f64) {
        if !scale.is_finite() || scale <= 0.0 {
            return;
        }
        let key = normalize_session_key(session_id);
        let mut states = self
            .session_states
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        states
            .entry(key.to_owned())
            .or_default()
            .desktop_screenshot_scale = scale;
    }

    #[allow(dead_code)]
    pub(crate) fn desktop_screenshot_scale(&self, session_id: Option<&str>) -> f64 {
        let key = normalize_session_key(session_id);
        let states = self
            .session_states
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        states
            .get(key)
            .or_else(|| states.get(DEFAULT_SESSION_KEY))
            .map(|s| s.desktop_screenshot_scale)
            .filter(|s| s.is_finite() && *s > 0.0)
            .unwrap_or(1.0)
    }

    #[allow(dead_code)]
    pub(crate) fn desktop_screenshot_point(
        &self,
        session_id: Option<&str>,
        x: f64,
        y: f64,
    ) -> (f64, f64) {
        let ratio = self.desktop_screenshot_scale(session_id);
        (x / ratio, y / ratio)
    }

    pub(crate) fn set_desktop_screenshot_dims(&self, session_id: Option<&str>, dims: (u32, u32)) {
        let key = normalize_session_key(session_id);
        let mut states = self
            .session_states
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        states
            .entry(key.to_owned())
            .or_default()
            .desktop_screenshot_dims = Some(dims);
    }

    #[allow(dead_code)]
    pub(crate) fn desktop_screenshot_dims(&self, session_id: Option<&str>) -> Option<(u32, u32)> {
        let key = normalize_session_key(session_id);
        let states = self
            .session_states
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        states
            .get(key)
            .and_then(|s| s.desktop_screenshot_dims)
            .or_else(|| {
                states
                    .get(DEFAULT_SESSION_KEY)
                    .and_then(|s| s.desktop_screenshot_dims)
            })
    }

    pub(crate) fn set_window_screenshot_dims(
        &self,
        session_id: Option<&str>,
        pid: i32,
        window_id: u32,
        dims: (u32, u32),
    ) {
        let key = normalize_session_key(session_id);
        let mut states = self
            .session_states
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = states.entry(key.to_owned()).or_default();
        if entry.window_screenshot_dims.len() >= MAX_WINDOW_DIMS_PER_SESSION
            && !entry.window_screenshot_dims.contains_key(&(pid, window_id))
        {
            if let Some(&first_key) = entry.window_screenshot_dims.keys().next() {
                entry.window_screenshot_dims.remove(&first_key);
            }
        }
        entry.window_screenshot_dims.insert((pid, window_id), dims);
    }

    #[allow(dead_code)]
    pub(crate) fn window_screenshot_dims(
        &self,
        session_id: Option<&str>,
        pid: i32,
        window_id: u32,
    ) -> Option<(u32, u32)> {
        let key = normalize_session_key(session_id);
        let states = self
            .session_states
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        states
            .get(key)
            .and_then(|s| s.window_screenshot_dims.get(&(pid, window_id)).copied())
            .or_else(|| {
                states
                    .get(DEFAULT_SESSION_KEY)
                    .and_then(|s| s.window_screenshot_dims.get(&(pid, window_id)).copied())
            })
    }

    #[allow(dead_code)]
    pub(super) fn publish_window(
        &self,
        args: &serde_json::Value,
        pid: i32,
        window_id: u32,
        png_bytes: Vec<u8>,
        encoded_dimensions: (u32, u32),
        native_dimensions: (u32, u32),
    ) -> Result<String, ToolResult> {
        self.publish_window_canvas(
            args,
            pid,
            window_id,
            png_bytes,
            encoded_dimensions,
            native_dimensions,
            native_dimensions,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn publish_window_canvas(
        &self,
        args: &serde_json::Value,
        pid: i32,
        window_id: u32,
        png_bytes: Vec<u8>,
        encoded_dimensions: (u32, u32),
        canvas_native_dimensions: (u32, u32),
        native_action_dimensions: (u32, u32),
    ) -> Result<String, ToolResult> {
        let target = CaptureTarget::Window {
            pid: u32::try_from(pid)
                .map_err(|_| capture_error("invalid_target", "pid is negative"))?,
            window_id: u64::from(window_id),
        };
        self.publish(
            args,
            target,
            png_bytes,
            encoded_dimensions,
            canvas_native_dimensions,
            native_action_dimensions,
        )
        .map(|(id, _)| id.to_string())
    }

    pub(super) fn publish_desktop(
        &self,
        args: &serde_json::Value,
        png_bytes: Vec<u8>,
        encoded_dimensions: (u32, u32),
        native_dimensions: (u32, u32),
    ) -> Result<String, ToolResult> {
        self.publish(
            args,
            CaptureTarget::PrimaryDesktop,
            png_bytes,
            encoded_dimensions,
            native_dimensions,
            native_dimensions,
        )
        .map(|(id, _)| id.to_string())
    }

    pub(super) fn grounding_image(
        &self,
        args: &serde_json::Value,
        frame: GroundingFrame,
        png: Vec<u8>,
        publish_action: bool,
    ) -> Result<GroundingImage, ToolResult> {
        let [width, height] = frame.canvas;
        if !publish_action {
            self.service
                .binding_from_args(args)
                .map_err(|error| capture_error("capture_binding_failed", error))?;
            EncodedScreenshotDimensions::new(width, height)
                .and_then(|dimensions| self.service.validate_observation(&png, dimensions))
                .map_err(|error| capture_error("capture_observation_failed", error))?;
            return Ok(GroundingImage::Observation(png));
        }
        let target = CaptureTarget::Window {
            pid: frame
                .pid
                .try_into()
                .map_err(|_| capture_error("invalid_target", "pid is negative"))?,
            window_id: frame.window_id.into(),
        };
        let (id, binding) = self.publish(
            args,
            target,
            png,
            (width, height),
            (width, height),
            frame.native.into(),
        )?;
        let capture = self
            .service
            .read_for_perception(id, &binding)
            .map_err(|error| capture_error("capture_unavailable", error))?;
        Ok(GroundingImage::Action {
            id: id.to_string(),
            png: capture.png_bytes(),
        })
    }

    fn publish(
        &self,
        args: &serde_json::Value,
        target: CaptureTarget,
        png_bytes: Vec<u8>,
        encoded_dimensions: (u32, u32),
        transform_native_dimensions: (u32, u32),
        native_dimensions: (u32, u32),
    ) -> Result<(CaptureId, CaptureBinding), ToolResult> {
        let binding = self
            .service
            .binding_from_args(args)
            .map_err(|error| capture_error("capture_binding_failed", error))?;
        let encoded = EncodedScreenshotDimensions::new(encoded_dimensions.0, encoded_dimensions.1)
            .map_err(|error| capture_error("capture_publication_failed", error))?;
        let native = NativeActionDimensions::new(native_dimensions.0, native_dimensions.1)
            .map_err(|error| capture_error("capture_publication_failed", error))?;
        let transform = scale_transform(encoded_dimensions, transform_native_dimensions)?;
        let session_id_owned = binding.session_id().to_owned();
        let capture_id = self
            .service
            .publish(CapturePublication {
                png_bytes,
                target,
                encoded_dimensions: encoded,
                native_action_dimensions: native,
                screenshot_to_action: transform,
                session_id: Arc::<str>::from(binding.session_id()),
                session_generation: binding.session_generation(),
            })
            .map_err(|error| capture_error("capture_publication_failed", error))?;
        self.encoded_dims
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(capture_id.to_string(), session_id_owned, encoded_dimensions);
        Ok((capture_id, binding))
    }

    pub(super) fn admit_window_click(
        &self,
        capture_id: &str,
        args: &serde_json::Value,
        pid: i32,
        window_id: u32,
        x: f64,
        y: f64,
    ) -> Result<(f64, f64), ToolResult> {
        let target = CaptureTarget::Window {
            pid: u32::try_from(pid)
                .map_err(|_| capture_error("invalid_target", "pid is negative"))?,
            window_id: u64::from(window_id),
        };
        if let Ok(frame) = cua_driver_core::grounding::ACTION_FRAME.try_with(|frame| *frame) {
            super::px_frame::check_grounded_window(frame, pid, window_id)?;
            let [width, height] = frame.native;
            let dimensions = NativeActionDimensions::new(width, height)
                .map_err(|error| capture_error("capture_target_mismatch", error))?;
            return self.admit_with_live_dimensions(capture_id, args, target, dimensions, x, y);
        }
        self.admit(capture_id, args, target, x, y)
    }

    pub(super) fn admit_desktop_click(
        &self,
        capture_id: &str,
        args: &serde_json::Value,
        x: f64,
        y: f64,
    ) -> Result<(f64, f64), ToolResult> {
        self.admit(capture_id, args, CaptureTarget::PrimaryDesktop, x, y)
    }

    fn admit(
        &self,
        capture_id: &str,
        args: &serde_json::Value,
        target: CaptureTarget,
        x: f64,
        y: f64,
    ) -> Result<(f64, f64), ToolResult> {
        let current_native_action_dimensions = live_action_dimensions(&target)?;
        self.admit_with_live_dimensions(
            capture_id,
            args,
            target,
            current_native_action_dimensions,
            x,
            y,
        )
    }

    fn admit_with_live_dimensions(
        &self,
        capture_id: &str,
        args: &serde_json::Value,
        target: CaptureTarget,
        current_native_action_dimensions: NativeActionDimensions,
        x: f64,
        y: f64,
    ) -> Result<(f64, f64), ToolResult> {
        let binding = self
            .service
            .binding_from_args(args)
            .map_err(|error| capture_error("capture_binding_failed", error))?;
        let parsed = capture_id
            .parse()
            .map_err(|error: CaptureIdParseError| capture_error(error.wire_code(), error))?;
        let admission = self
            .service
            .admit_action(CaptureActionRequest {
                capture_id: parsed,
                binding,
                target,
                current_native_action_dimensions,
                screenshot_x: x,
                screenshot_y: y,
            })
            .map_err(|error| capture_error(error.wire_code(), error))?;
        self.encoded_dims
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(capture_id);
        Ok((admission.action_x, admission.action_y))
    }

    pub(super) fn retire_session(&self, session_id: &str) {
        self.service.retire_session_id(session_id);
        self.encoded_dims
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove_session(session_id);
        self.session_states
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(session_id);
        cua_driver_core::desktop_capture_scale::forget_session(session_id);
    }

    pub(super) fn retire_runtime(&self) {
        self.service.retire_runtime();
        self.encoded_dims
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        self.session_states
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
    }
}

fn live_action_dimensions(target: &CaptureTarget) -> Result<NativeActionDimensions, ToolResult> {
    let (width, height) = match target {
        CaptureTarget::Window { pid, window_id } => {
            let pid = i32::try_from(*pid)
                .map_err(|_| capture_error("capture_target_mismatch", "pid is out of range"))?;
            let window_id = u32::try_from(*window_id).map_err(|_| {
                capture_error("capture_target_mismatch", "window id is out of range")
            })?;
            if crate::windows::resolve_window_owner(pid, window_id)
                != crate::windows::WindowOwner::SamePid
            {
                return Err(capture_error(
                    "capture_target_mismatch",
                    "native window identity changed after capture",
                ));
            }
            let png = crate::capture::screenshot_window_bytes(window_id).map_err(|error| {
                capture_error(
                    "capture_target_mismatch",
                    format!("live window capture failed: {error}"),
                )
            })?;
            crate::capture::png_dimensions(&png).map_err(|error| {
                capture_error(
                    "capture_target_mismatch",
                    format!("live window dimensions failed: {error}"),
                )
            })?
        }
        CaptureTarget::PrimaryDesktop => {
            let (width, height, _) =
                super::get_screen_size::main_screen_size().ok_or_else(|| {
                    capture_error("capture_target_mismatch", "primary display is unavailable")
                })?;
            (
                u32::try_from(width).map_err(|_| {
                    capture_error("capture_target_mismatch", "display width is out of range")
                })?,
                u32::try_from(height).map_err(|_| {
                    capture_error("capture_target_mismatch", "display height is out of range")
                })?,
            )
        }
    };
    NativeActionDimensions::new(width, height)
        .map_err(|error| capture_error("capture_target_mismatch", error))
}

fn scale_transform(
    encoded: (u32, u32),
    native: (u32, u32),
) -> Result<ScreenshotToActionTransform, ToolResult> {
    if encoded.0 == 0 || encoded.1 == 0 || native.0 == 0 || native.1 == 0 {
        return Err(capture_error(
            "capture_publication_failed",
            "capture dimensions must be non-zero",
        ));
    }
    ScreenshotToActionTransform::new(
        f64::from(native.0) / f64::from(encoded.0),
        0.0,
        0.0,
        f64::from(native.1) / f64::from(encoded.1),
        0.0,
        0.0,
    )
    .map_err(|error| capture_error("capture_publication_failed", error))
}

fn capture_error(code: &str, error: impl std::fmt::Display) -> ToolResult {
    ToolResult::error(format!(
        "capture binding failed: {error}. Not dispatching click."
    ))
    .with_structured(serde_json::json!({
        "code": code,
        "effect": "refused"
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(session: &str) -> serde_json::Value {
        serde_json::json!({ "_session_id": session })
    }

    fn png(width: u32, height: u32) -> Vec<u8> {
        let image = image::RgbaImage::from_pixel(width, height, image::Rgba([1, 2, 3, 255]));
        let mut bytes = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image)
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        bytes.into_inner()
    }

    fn admit_desktop(
        bindings: &MacCaptureBindings,
        capture_id: &str,
        args: &serde_json::Value,
        x: f64,
        y: f64,
        native: (u32, u32),
    ) -> Result<(f64, f64), ToolResult> {
        bindings.admit_with_live_dimensions(
            capture_id,
            args,
            CaptureTarget::PrimaryDesktop,
            NativeActionDimensions::new(native.0, native.1).unwrap(),
            x,
            y,
        )
    }

    fn admit_window(
        bindings: &MacCaptureBindings,
        capture_id: &str,
        args: &serde_json::Value,
        (pid, window_id): (u32, u64),
        x: f64,
        y: f64,
        native: (u32, u32),
    ) -> Result<(f64, f64), ToolResult> {
        bindings.admit_with_live_dimensions(
            capture_id,
            args,
            CaptureTarget::Window { pid, window_id },
            NativeActionDimensions::new(native.0, native.1).unwrap(),
            x,
            y,
        )
    }

    #[test]
    fn resize_transform_preserves_fractional_coordinate_mapping() {
        let transform = scale_transform((800, 451), (1600, 902)).unwrap();
        assert_eq!(transform.apply(123.25, 17.75), (246.5, 35.5));
    }

    #[test]
    fn independent_axes_preserve_rounded_png_dimensions() {
        let transform = scale_transform((801, 450), (1600, 900)).unwrap();
        let (x, y) = transform.apply(800.0, 449.0);
        assert!((x - 1598.0024968789014).abs() < 1e-9);
        assert_eq!(y, 898.0);
    }

    #[test]
    fn zero_sized_capture_is_refused() {
        let error = scale_transform((0, 100), (100, 100)).unwrap_err();
        assert_eq!(
            error.structured_content.unwrap()["code"],
            "capture_publication_failed"
        );
    }

    #[tokio::test]
    async fn observing_an_extended_popup_preserves_the_action_and_its_pixel() {
        use cua_driver_core::grounding::{candidates, CursorPoint, ACTION_FRAME};
        let bindings = MacCaptureBindings::new(Arc::new(CaptureService::default()));
        let session = args("popup");
        let frame = GroundingFrame {
            pid: 17,
            window_id: 42,
            bounds: [30.0, 60.0, 500.0, 10.0],
            native: [1000, 20],
            canvas: [1200, 20],
            scale: 2.0,
        };
        let image = png(1200, 20);
        let GroundingImage::Action { id, .. } = bindings
            .grounding_image(&session, frame, image.clone(), true)
            .unwrap()
        else {
            panic!("missing action capture")
        };
        for _ in 0..64 {
            assert!(matches!(
                bindings
                    .grounding_image(&session, frame, image.clone(), false)
                    .unwrap(),
                GroundingImage::Observation(_)
            ));
        }
        assert_eq!(bindings.encoded_dims.lock().unwrap().entries.len(), 1);
        let full = [1199.0, 19.0];
        for fraction in [0.75, 0.95] {
            let found =
                candidates(&[[fraction, 0.5]], [0.0, 0.0, full[0], full[1]], full).unwrap()[0];
            let pixels = CursorPoint::Normalized(found).pixels(frame).unwrap();
            assert!((pixels[0] - fraction * 1199.0).abs() < 1e-9);
            ACTION_FRAME
                .scope(frame, async {
                    let mapped = super::super::px_frame::resolve_or_refuse(42).await.unwrap();
                    let parked = mapped.parked(17, 42, pixels).await.unwrap();
                    assert_eq!(CursorPoint::Parked(parked).pixels(frame).unwrap(), pixels);
                    assert!(CursorPoint::Parked(parked)
                        .pixels(GroundingFrame {
                            canvas: frame.native,
                            ..frame
                        })
                        .is_err());
                    assert_eq!(
                        mapped.to_screen(pixels[0], pixels[1]).0,
                        30.0 + pixels[0] / 2.0
                    );
                })
                .await;
        }
        let admit = || admit_window(&bindings, &id, &session, (17, 42), 1139.05, 9.5, (1000, 20));
        assert_eq!(admit().unwrap(), (1139.05, 9.5));
        assert_eq!(
            admit().unwrap_err().structured_content.unwrap()["code"],
            "capture_not_found"
        );
    }

    #[test]
    fn publication_retains_exact_png_and_content_digest() {
        let service = Arc::new(CaptureService::default());
        let bindings = MacCaptureBindings::new(service.clone());
        let args = args("digest-session");
        let png = png(2, 2);
        let capture_id = bindings
            .publish_desktop(&args, png.clone(), (2, 2), (2, 2))
            .unwrap();
        let binding = service.binding_from_args(&args).unwrap();
        let capture = service
            .read_for_perception(capture_id.parse().unwrap(), &binding)
            .unwrap();
        assert_eq!(&*capture.png_bytes(), png.as_slice());
        assert_eq!(capture.digest().hex().len(), 64);
    }

    #[test]
    fn mismatch_and_invalid_coordinate_refuse_without_consuming_or_dispatching() {
        let service = Arc::new(CaptureService::default());
        let bindings = MacCaptureBindings::new(service);
        let args = args("click-session");
        let capture_id = bindings
            .publish_desktop(&args, png(4, 4), (4, 4), (2, 2))
            .unwrap();
        let mut dispatched = false;
        let mismatch = admit_window(&bindings, &capture_id, &args, (1, 1), 1.0, 1.0, (2, 2));
        if mismatch.is_ok() {
            dispatched = true;
        }
        assert!(!dispatched);
        assert_eq!(
            mismatch.unwrap_err().structured_content.unwrap()["code"],
            "capture_target_mismatch"
        );

        let invalid = admit_desktop(&bindings, &capture_id, &args, 5.0, 1.0, (2, 2));
        assert_eq!(
            invalid.unwrap_err().structured_content.unwrap()["code"],
            "capture_coordinate_invalid"
        );

        assert_eq!(
            admit_desktop(&bindings, &capture_id, &args, 2.0, 2.0, (2, 2)).unwrap(),
            (1.0, 1.0)
        );
        assert_eq!(
            admit_desktop(&bindings, &capture_id, &args, 2.0, 2.0, (2, 2))
                .unwrap_err()
                .structured_content
                .unwrap()["code"],
            "capture_not_found"
        );
    }

    #[test]
    fn another_session_generation_cannot_admit_the_capture() {
        let service = Arc::new(CaptureService::default());
        let bindings = MacCaptureBindings::new(service);
        let owner = args("owner-session");
        let capture_id = bindings
            .publish_desktop(&owner, png(2, 2), (2, 2), (2, 2))
            .unwrap();
        let error = admit_desktop(
            &bindings,
            &capture_id,
            &args("other-session"),
            1.0,
            1.0,
            (2, 2),
        )
        .unwrap_err();
        assert_eq!(
            error.structured_content.unwrap()["code"],
            "capture_generation_mismatch"
        );
    }

    #[test]
    fn session_retirement_reports_capture_not_found() {
        let service = Arc::new(CaptureService::default());
        let bindings = MacCaptureBindings::new(service);
        let args = args("retired-session");
        let capture_id = bindings
            .publish_desktop(&args, png(2, 2), (2, 2), (2, 2))
            .unwrap();
        bindings.retire_session("retired-session");
        let error = admit_desktop(&bindings, &capture_id, &args, 1.0, 1.0, (2, 2)).unwrap_err();
        assert_eq!(
            error.structured_content.unwrap()["code"],
            "capture_not_found"
        );
    }

    #[test]
    fn live_resize_refuses_before_dispatch_and_preserves_capture() {
        let service = Arc::new(CaptureService::default());
        let bindings = MacCaptureBindings::new(service.clone());
        let args = args("resize-session");
        let capture_id = bindings
            .publish_window(&args, 8, 13, png(4, 3), (4, 3), (8, 6))
            .unwrap();
        let mut dispatches = 0;
        let refusal = admit_window(&bindings, &capture_id, &args, (8, 13), 1.25, 1.5, (9, 6));
        if refusal.is_ok() {
            dispatches += 1;
        }
        assert_eq!(dispatches, 0);
        assert_eq!(
            refusal.unwrap_err().structured_content.unwrap()["code"],
            "capture_frame_mismatch"
        );
        assert_eq!(
            admit_window(&bindings, &capture_id, &args, (8, 13), 1.25, 1.5, (8, 6)).unwrap(),
            (2.5, 3.0)
        );
        assert!(service
            .read_for_perception(
                service.parse_capture_id(&capture_id).unwrap(),
                &service.binding_from_args(&args).unwrap()
            )
            .is_err());
    }
}
