//! Window / display screenshot capture for macOS.
//!
//! ## Window capture (primary: ScreenCaptureKit)
//!
//! Single-frame window capture prefers native ScreenCaptureKit via
//! `SCScreenshotManager::capture_image` with a desktop-independent window
//! filter, then encodes PNG in memory. No subprocess, temp file, or base64
//! on the native success path.
//!
//! A process-local bounded warm cache (TTL 2s, capacity 32) reuses
//! `SCContentFilter` + `SCStreamConfiguration` plans across rapid captures of
//! the same window id so warm hits skip `SCShareableContent::get` and plan
//! construction. This is not a persistent `SCStream` or frame cache.
//!
//! Sources:
//! - https://developer.apple.com/documentation/screencapturekit/scscreenshotmanager
//! - https://developer.apple.com/documentation/screencapturekit/sccontentfilter/init(desktopindependentwindow:)
//! - https://docs.rs/screencapturekit/6.0.1/screencapturekit/
//!
//! Compatibility fallback: `screencapture -l <windowID> -x -o <file>` when
//! the native path errors or returns empty bytes.
//!
//! ## Windows on another Space (CUA-1351)
//!
//! ScreenCaptureKit and `screencapture -l` return no content for a window
//! that sits on a Space the user is not looking at (another desktop or a
//! full-screen Space). For those windows the private SkyLight call
//! `SLSHWCaptureWindowList` reads the window's backing store directly, without
//! switching Spaces, ordering windows or activating anything. It is used first
//! only when WindowServer says the window is off the current Space, and last
//! when every public path failed. A missing symbol or a fully transparent
//! image counts as a failure.
//!
//! ## Display capture
//!
//! `screencapture -x <file>` captures the full main display. The agent-facing
//! desktop capture instead uses a ScreenCaptureKit display filter that leaves
//! the Driver's cursor overlay window out
//! ([`screenshot_display_bytes_excluding_overlay`]); `screencapture` remains
//! its fallback and reports that it could not exclude the overlay.

mod display;
mod native;

pub use display::{
    capture_probe_frame, screenshot_display, screenshot_display_bytes,
    screenshot_display_bytes_excluding_overlay, OVERLAY_EXCLUSION_METHOD,
};

use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use native::{checked_image_dim, screenshot_window_bytes_sck};
use std::process::Command;

struct SecureCapturePath {
    directory: std::path::PathBuf,
    file: std::path::PathBuf,
}

impl SecureCapturePath {
    fn new(file_name: &str) -> anyhow::Result<Self> {
        use std::os::unix::fs::DirBuilderExt;

        let directory = std::env::temp_dir().join(format!(
            "cua-driver-rs-capture-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::DirBuilder::new().mode(0o700).create(&directory)?;
        let file = directory.join(file_name);
        Ok(Self { directory, file })
    }
}

impl Drop for SecureCapturePath {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.file);
        let _ = std::fs::remove_dir(&self.directory);
    }
}

/// Prefer `native`; on native error or empty bytes, call `fallback`.
///
/// On non-empty native success, returns those bytes without invoking
/// fallback. When both paths fail, the error message preserves both
/// contexts. Closures are not required to be `Send`/`Sync`.
fn capture_window_with_backends<N, F>(
    window_id: u32,
    native: N,
    fallback: F,
) -> anyhow::Result<Vec<u8>>
where
    N: FnOnce(u32) -> anyhow::Result<Vec<u8>>,
    F: FnOnce(u32) -> anyhow::Result<Vec<u8>>,
{
    match native(window_id) {
        Ok(bytes) if !bytes.is_empty() => Ok(bytes),
        Ok(_) => match fallback(window_id) {
            Ok(bytes) => Ok(bytes),
            Err(fallback_err) => Err(anyhow::anyhow!(
                "window {window_id} capture failed: native produced empty bytes; \
                 shell fallback: {fallback_err:#}"
            )),
        },
        Err(native_err) => match fallback(window_id) {
            Ok(bytes) => Ok(bytes),
            Err(fallback_err) => Err(anyhow::anyhow!(
                "window {window_id} capture failed: native: {native_err:#}; \
                 shell fallback: {fallback_err:#}"
            )),
        },
    }
}

/// Shell compatibility path: `screencapture -l <id> -x -o <tmp.png>`.
fn screenshot_window_bytes_shell(window_id: u32) -> anyhow::Result<Vec<u8>> {
    let capture = SecureCapturePath::new("window.png")?;
    let tmp_path = capture.file.to_string_lossy().into_owned();

    let output = Command::new("screencapture")
        .args([
            "-l",
            &window_id.to_string(),
            "-x", // no sound
            "-o", // no shadow
            &tmp_path,
        ])
        .output()?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        if stderr.is_empty() {
            anyhow::bail!(
                "screencapture failed for window {window_id} with status {}",
                output.status
            );
        }
        anyhow::bail!(
            "screencapture failed for window {window_id} with status {}: {stderr}",
            output.status
        );
    }

    let bytes = std::fs::read(&capture.file)?;

    if bytes.is_empty() {
        anyhow::bail!("screencapture produced empty output for window {window_id}");
    }
    Ok(bytes)
}

/// Capture a window by its `window_id` (CGWindowID).
/// Returns raw PNG bytes or an error.
///
/// Tries ScreenCaptureKit first; falls back to the `screencapture` CLI on
/// native error or empty output.
pub fn screenshot_window_bytes(window_id: u32) -> anyhow::Result<Vec<u8>> {
    refuse_without_direct_capture_consent()?;
    let off_space = crate::spaces::is_window_on_virtual_display(window_id)
        || crate::windows::window_on_current_space_by_id(window_id) == Some(false);
    capture_window_with_space_route(
        window_id,
        off_space,
        |id| {
            let bytes = capture_window_with_backends(
                id,
                screenshot_window_bytes_sck,
                screenshot_window_bytes_shell,
            )?;
            validate_window_png(id, bytes)
        },
        |id| validate_window_png(id, screenshot_window_bytes_skylight(id)?),
    )
}

fn validate_window_png(window_id: u32, bytes: Vec<u8>) -> anyhow::Result<Vec<u8>> {
    let bounds = crate::windows::window_bounds_by_id(window_id)
        .ok_or_else(|| anyhow::anyhow!("Cannot verify capture bounds for window {window_id}"))?;
    let (width, height) = png_dimensions(&bytes)?;
    crate::tools::px_frame::validate_capture_frame(window_id, &bounds, width, height)
        .map_err(|err| anyhow::anyhow!("Window capture frame mismatch: {err:?}"))?;
    Ok(bytes)
}

/// Route a window capture by Space.
///
/// Off the current Space, the public backends return nothing useful, so the
/// SkyLight capture goes first and the public chain is the fallback. On the
/// current Space the public chain goes first and SkyLight is the last resort.
/// When everything fails the error keeps every backend's context.
fn capture_window_with_space_route<P, S>(
    window_id: u32,
    off_space: bool,
    public: P,
    skylight: S,
) -> anyhow::Result<Vec<u8>>
where
    P: FnOnce(u32) -> anyhow::Result<Vec<u8>>,
    S: FnOnce(u32) -> anyhow::Result<Vec<u8>>,
{
    if off_space {
        let skylight_err = match skylight(window_id) {
            Ok(bytes) if !bytes.is_empty() => return Ok(bytes),
            Ok(_) => anyhow::anyhow!("SkyLight capture produced empty bytes"),
            Err(error) => error,
        };
        return public(window_id).map_err(|public_err| {
            anyhow::anyhow!(
                "window {window_id} is on another Space; SkyLight capture: {skylight_err:#}; \
                 {public_err:#}"
            )
        });
    }
    match public(window_id) {
        Ok(bytes) => Ok(bytes),
        Err(public_err) => match skylight(window_id) {
            Ok(bytes) if !bytes.is_empty() => Ok(bytes),
            Ok(_) => Err(anyhow::anyhow!(
                "{public_err:#}; SkyLight capture produced empty bytes"
            )),
            Err(skylight_err) => Err(anyhow::anyhow!(
                "{public_err:#}; SkyLight capture: {skylight_err:#}"
            )),
        },
    }
}

/// Off-Space capture through `SLSHWCaptureWindowList` (see module docs).
fn screenshot_window_bytes_skylight(window_id: u32) -> anyhow::Result<Vec<u8>> {
    let image = crate::input::skylight::hw_capture_window(window_id).ok_or_else(|| {
        anyhow::anyhow!("SLSHWCaptureWindowList returned no image for window {window_id}")
    })?;
    core_cgimage_to_png(&image, &format!("window {window_id}"))
}

/// Encode a CoreGraphics image of any pixel layout as an RGBA PNG by drawing
/// it into an RGBA8 bitmap. Fails on a fully transparent image, which is what
/// WindowServer hands back for a window with no backing store.
fn core_cgimage_to_png(
    image: &core_graphics::image::CGImage,
    label: &str,
) -> anyhow::Result<Vec<u8>> {
    use core_graphics::base::{kCGBitmapByteOrder32Big, kCGImageAlphaPremultipliedLast};
    use core_graphics::color_space::CGColorSpace;
    use core_graphics::context::CGContext;
    use core_graphics::geometry::{CGPoint, CGRect, CGSize};

    let w = checked_image_dim(image.width(), "CGImage width")?;
    let h = checked_image_dim(image.height(), "CGImage height")?;
    let (wu, hu) = (w as usize, h as usize);
    let mut context = CGContext::create_bitmap_context(
        None,
        wu,
        hu,
        8,
        wu * 4,
        &CGColorSpace::create_device_rgb(),
        kCGImageAlphaPremultipliedLast | kCGBitmapByteOrder32Big,
    );
    context.draw_image(
        CGRect::new(
            &CGPoint::new(0.0, 0.0),
            &CGSize::new(f64::from(w), f64::from(h)),
        ),
        image,
    );
    let mut rgba = context.data().to_vec();
    if rgba.len() != wu * hu * 4 {
        anyhow::bail!("bitmap length {} != {w}*{h}*4 for {label}", rgba.len());
    }
    if !unpremultiply_rgba(&mut rgba) {
        anyhow::bail!("capture of {label} is fully transparent (no window content)");
    }
    cua_driver_core::image_utils::encode_rgba_to_png(&rgba, w, h)
}

/// Convert premultiplied RGBA8 to straight alpha in place. Returns whether
/// any pixel is visible (alpha > 0).
fn unpremultiply_rgba(rgba: &mut [u8]) -> bool {
    let mut visible = false;
    for pixel in rgba.as_chunks_mut::<4>().0 {
        let alpha = u16::from(pixel[3]);
        if alpha == 0 {
            continue;
        }
        visible = true;
        if alpha < 255 {
            for channel in &mut pixel[..3] {
                *channel = ((u16::from(*channel) * 255 + alpha / 2) / alpha).min(255) as u8;
            }
        }
    }
    visible
}

/// Capture a window by its `window_id` (CGWindowID).
/// Returns (base64-encoded PNG, width, height) or an error.
pub fn screenshot_window(window_id: u32) -> anyhow::Result<(String, u32, u32)> {
    let bytes = screenshot_window_bytes(window_id)?;
    let (w, h) = png_dimensions(&bytes)?;
    let b64 = BASE64.encode(&bytes);
    Ok((b64, w, h))
}

/// Skip an implicit capture that would make macOS show its one-time
/// direct-capture consent over the user's window (CUA-1792).
fn refuse_without_direct_capture_consent() -> anyhow::Result<()> {
    match crate::capture_consent::capture_blocked_reason() {
        Some(reason) => Err(anyhow::anyhow!(reason)),
        None => Ok(()),
    }
}

// PNG/JPEG/resize/crosshair helpers - re-exports of the shared
// `cua_driver_core::image_utils` module. The previous file-local copies were
// near-identical to the Windows and Linux versions; the dedup-audit
// (2026-05) moved them all to one place. See
// `CUA_DRIVER_RS_DEDUP_AUDIT.md` for the audit trail.

/// Convert raw PNG bytes to JPEG at the given quality (1-95).
pub fn png_bytes_to_jpeg(png_bytes: &[u8], quality: u8) -> anyhow::Result<Vec<u8>> {
    cua_driver_core::image_utils::png_bytes_to_jpeg(png_bytes, quality)
}

/// Downscale `png_bytes` so neither dimension exceeds `max_dim`.
/// If `max_dim == 0` or the image already fits, returns the original
/// bytes unchanged.
pub fn resize_png_if_needed(png_bytes: &[u8], max_dim: u32) -> anyhow::Result<Vec<u8>> {
    cua_driver_core::image_utils::resize_png_if_needed(png_bytes, max_dim)
}

/// Draw a red crosshair at pixel (cx, cy) on a PNG image and write to
/// `path`. Used by `click`'s `debug_image_out` param to verify
/// coordinate spaces. The crosshair uses top-left-origin coords
/// matching the click tool's convention.
pub fn write_crosshair_png(png_bytes: &[u8], cx: f64, cy: f64, path: &str) -> anyhow::Result<()> {
    cua_driver_core::image_utils::write_crosshair_png(png_bytes, cx, cy, path)
}

/// Draw a red crosshair at pixel (cx, cy) on a PNG image and return the
/// modified PNG bytes. Used by recording's click-marker callback to
/// produce click.png.
pub fn crosshair_png_bytes(png_bytes: &[u8], cx: f64, cy: f64) -> anyhow::Result<Vec<u8>> {
    cua_driver_core::image_utils::crosshair_png_bytes(png_bytes, cx, cy)
}

/// Parse width and height from a PNG file's IHDR chunk.
pub fn png_dimensions(data: &[u8]) -> anyhow::Result<(u32, u32)> {
    cua_driver_core::image_utils::png_dimensions(data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;

    #[test]
    fn off_space_window_uses_skylight_before_public_backends() {
        let public_calls = Cell::new(0u32);
        let got = capture_window_with_space_route(
            7,
            true,
            |_| {
                public_calls.set(public_calls.get() + 1);
                anyhow::bail!("public backends must not run when SkyLight succeeds off-Space")
            },
            |window_id| Ok(format!("sky-{window_id}").into_bytes()),
        )
        .expect("off-Space SkyLight capture should succeed");
        assert_eq!(got, b"sky-7");
        assert_eq!(public_calls.get(), 0);
    }

    #[test]
    fn off_space_skylight_failure_falls_back_to_public_backends() {
        let got = capture_window_with_space_route(
            7,
            true,
            |_| Ok(b"public".to_vec()),
            |_| anyhow::bail!("SPI missing"),
        )
        .expect("public fallback should run");
        assert_eq!(got, b"public");

        let got = capture_window_with_space_route(
            7,
            true,
            |_| Ok(b"public".to_vec()),
            |_| Ok(Vec::new()),
        )
        .expect("empty SkyLight bytes fall back");
        assert_eq!(got, b"public");
    }

    #[test]
    fn on_space_window_uses_public_backends_and_skylight_last() {
        let sky_calls = Cell::new(0u32);
        let got = capture_window_with_space_route(
            7,
            false,
            |_| Ok(b"public".to_vec()),
            |_| {
                sky_calls.set(sky_calls.get() + 1);
                Ok(b"sky".to_vec())
            },
        )
        .expect("public capture should succeed");
        assert_eq!(got, b"public");
        assert_eq!(
            sky_calls.get(),
            0,
            "SkyLight must not run when public capture works"
        );

        let got = capture_window_with_space_route(
            7,
            false,
            |_| anyhow::bail!("sck and shell failed"),
            |_| Ok(b"sky".to_vec()),
        )
        .expect("SkyLight is the last resort");
        assert_eq!(got, b"sky");
    }

    #[test]
    fn space_route_errors_keep_every_backend_context() {
        let off = capture_window_with_space_route(
            7,
            true,
            |_| anyhow::bail!("public denied"),
            |_| anyhow::bail!("sky denied"),
        )
        .expect_err("all backends fail")
        .to_string();
        assert!(
            off.contains("another Space")
                && off.contains("sky denied")
                && off.contains("public denied"),
            "{off}"
        );

        let on = capture_window_with_space_route(
            7,
            false,
            |_| anyhow::bail!("public denied"),
            |_| anyhow::bail!("sky denied"),
        )
        .expect_err("all backends fail")
        .to_string();
        assert!(
            on.contains("public denied") && on.contains("sky denied"),
            "{on}"
        );
    }

    #[test]
    fn unpremultiply_restores_straight_alpha_and_detects_blank() {
        let mut blank = vec![0u8; 16];
        assert!(
            !unpremultiply_rgba(&mut blank),
            "all-transparent image is blank"
        );

        // Opaque pixel unchanged; half-alpha premultiplied grey -> straight.
        let mut px = vec![10, 20, 30, 255, 64, 32, 0, 128];
        assert!(unpremultiply_rgba(&mut px));
        assert_eq!(&px[..4], &[10, 20, 30, 255]);
        assert_eq!(&px[4..], &[128, 64, 0, 128]);
    }

    #[test]
    fn core_cgimage_to_png_round_trips_pixels() {
        use core_graphics::base::{kCGBitmapByteOrder32Big, kCGImageAlphaPremultipliedLast};
        use core_graphics::color_space::CGColorSpace;
        use core_graphics::context::CGContext;

        let mut ctx = CGContext::create_bitmap_context(
            None,
            3,
            2,
            8,
            12,
            &CGColorSpace::create_device_rgb(),
            kCGImageAlphaPremultipliedLast | kCGBitmapByteOrder32Big,
        );
        ctx.data().copy_from_slice(&[255u8, 0, 0, 255].repeat(6));
        let image = ctx.create_image().expect("image from bitmap");
        let png = core_cgimage_to_png(&image, "test").expect("encode");
        assert_eq!(png_dimensions(&png).expect("dims"), (3, 2));

        let mut clear = CGContext::create_bitmap_context(
            None,
            2,
            2,
            8,
            8,
            &CGColorSpace::create_device_rgb(),
            kCGImageAlphaPremultipliedLast | kCGBitmapByteOrder32Big,
        );
        clear.data().fill(0);
        let image = clear.create_image().expect("image from bitmap");
        let err = core_cgimage_to_png(&image, "test").expect_err("blank image fails");
        assert!(err.to_string().contains("fully transparent"), "{err}");
    }

    #[test]
    fn native_window_capture_short_circuits_shell_fallback() {
        let png = cua_driver_core::image_utils::encode_rgba_to_png(&[0, 0, 0, 255], 1, 1)
            .expect("encode 1x1 PNG");
        assert!(!png.is_empty(), "PNG bytes must be non-empty");

        let native_calls = Rc::new(Cell::new(0u32));
        let fallback_calls = Rc::new(Cell::new(0u32));
        let native_window_id = Rc::new(Cell::new(None::<u32>));

        let native_calls_n = Rc::clone(&native_calls);
        let native_window_id_n = Rc::clone(&native_window_id);
        let png_n = png.clone();
        let fallback_calls_f = Rc::clone(&fallback_calls);

        let got = capture_window_with_backends(
            42,
            move |window_id| {
                native_calls_n.set(native_calls_n.get() + 1);
                native_window_id_n.set(Some(window_id));
                Ok(png_n)
            },
            move |_window_id| {
                fallback_calls_f.set(fallback_calls_f.get() + 1);
                anyhow::bail!("shell fallback must not run when native succeeds");
            },
        )
        .expect("native capture should succeed");

        assert_eq!(native_calls.get(), 1, "native backend called once");
        assert_eq!(
            native_window_id.get(),
            Some(42),
            "native backend receives window id 42"
        );
        assert_eq!(fallback_calls.get(), 0, "shell fallback must not run");
        assert_eq!(got, png, "helper returns native PNG bytes verbatim");
    }

    #[test]
    fn empty_native_capture_uses_shell_fallback() {
        let got = capture_window_with_backends(
            42,
            |_| Ok(Vec::new()),
            |window_id| Ok(format!("fallback-{window_id}").into_bytes()),
        )
        .expect("empty native capture should fall back");

        assert_eq!(got, b"fallback-42");
    }

    #[test]
    fn capture_error_preserves_native_and_fallback_contexts() {
        let error = capture_window_with_backends(
            42,
            |_| anyhow::bail!("native denied"),
            |_| anyhow::bail!("fallback denied"),
        )
        .expect_err("both capture backends should fail")
        .to_string();

        assert!(error.contains("native denied"), "{error}");
        assert!(error.contains("fallback denied"), "{error}");
    }
}
