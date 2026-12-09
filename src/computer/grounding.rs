#![allow(clippy::result_large_err)]
use super::ComputerHost;
use async_trait::async_trait;
use cua_driver_core::{
    grounding::{
        crop, CursorPoint, Grounded, GroundingCapture, GroundingImage, WindowGrounding,
        WindowLocator, CAPTURE, PARKED,
    },
    protocol::ToolResult,
    tool::ToolRegistry,
};
use serde_json::{json, Value};
use std::{cell::RefCell, sync::Arc};

pub(super) struct Locator {
    host: Arc<dyn ComputerHost>,
    agent: Option<String>,
}

impl Locator {
    pub fn new(host: Arc<dyn ComputerHost>, agent: Option<String>) -> Self {
        Self { host, agent }
    }
}

fn failure(code: &str, reason: &str) -> ToolResult {
    ToolResult::error(reason).with_structured(json!({"code":code}))
}

fn invalid() -> ToolResult {
    failure(
        "invalid_arguments",
        "Use one target selector and a valid window. Coordinates are in 0..1000.",
    )
}

fn field<T: serde::de::DeserializeOwned>(
    args: &Value,
    name: &str,
) -> Result<Option<T>, ToolResult> {
    args.get(name)
        .map(T::deserialize)
        .transpose()
        .map_err(|_| invalid())
}

fn target_text(value: &Value) -> Result<String, ToolResult> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty() && text.chars().take(513).count() <= 512)
        .map(str::to_owned)
        .ok_or_else(invalid)
}

fn distinct_targets(targets: &[String]) -> (Vec<String>, Vec<usize>) {
    let mut unique = Vec::new();
    let order = targets
        .iter()
        .map(|text| {
            unique
                .iter()
                .position(|other| other == text)
                .unwrap_or_else(|| {
                    unique.push(text.clone());
                    unique.len() - 1
                })
        })
        .collect();
    (unique, order)
}

fn single_point(candidates: &[[f64; 2]]) -> Result<[f64; 2], ToolResult> {
    match candidates {
        [] => Err(failure(
            "target_not_found",
            "No match in this window. No action was sent.",
        )),
        [only] => Ok(*only),
        many => Err(ToolResult::error(
            "Narrow region_norm, or park the cursor on one candidate before clicking.",
        )
        .with_structured(json!({"code":"ambiguous_target","candidates":many}))),
    }
}

#[cfg(target_os = "macos")]
fn window(pid: Option<i32>, id: Option<u32>) -> Result<(i32, u32), ToolResult> {
    use platform_macos::windows::{resolve_main_window_id, window_info_by_id};
    match (pid, id) {
        (Some(pid), Some(id)) => Ok((pid, id)),
        (Some(pid), None) => resolve_main_window_id(pid)
            .map(|id| (pid, id))
            .map_err(|err| ToolResult::error(err.to_string())),
        (None, Some(id)) => window_info_by_id(id)
            .map(|info| (info.pid, id))
            .ok_or_else(|| {
                failure(
                    "window_id_not_found",
                    "The target window is no longer available.",
                )
            }),
        _ => Err(invalid()),
    }
}

#[cfg(not(target_os = "macos"))]
fn window(_: Option<i32>, _: Option<u32>) -> Result<(i32, u32), ToolResult> {
    Err(ToolResult::error("Window grounding requires macOS"))
}

#[async_trait]
impl WindowLocator for Locator {
    async fn prepare(
        &self,
        registry: &ToolRegistry,
        name: &str,
        args: &mut Value,
    ) -> Result<Option<WindowGrounding>, ToolResult> {
        let fields = args.as_object().ok_or_else(invalid)?;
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
            return Err(invalid());
        }
        if !locate && (legacy || semantic) {
            return if language || has(&["coordinate"]) || (name == "left_click" && legacy) {
                Err(invalid())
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
            return Err(invalid());
        }
        let coordinate = field::<[f64; 2]>(args, "coordinate")?;
        let targets = match (
            args.get("target").or(args.get("object")),
            args.get("targets"),
        ) {
            (Some(value), None) if !has(&["object"]) || !has(&["target"]) => {
                vec![target_text(value)?]
            }
            (None, Some(Value::Array(values))) if locate && (1..=16).contains(&values.len()) => {
                values
                    .iter()
                    .map(target_text)
                    .collect::<Result<Vec<_>, _>>()?
            }
            (None, None) if !locate => Vec::new(),
            _ => return Err(invalid()),
        };
        let region = field::<[f64; 4]>(args, "region_norm")?;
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
            return Err(invalid());
        }
        if !targets.is_empty() && self.agent.is_none() {
            return Err(ToolResult::error(
                "Window vision requires an authenticated agent",
            ));
        }
        let mut pid = field::<i32>(args, "pid")?;
        let mut id = field::<u32>(args, "window_id")?;
        if pid.is_some_and(|pid| pid <= 0) || id == Some(0) {
            return Err(invalid());
        }
        let mut point = coordinate.map(CursorPoint::Normalized);
        if (pid.is_none() && id.is_none()) || (point.is_none() && targets.is_empty()) {
            let parked = PARKED.scope(RefCell::new(None), async {
                let session = args.get("session").map_or_else(|| json!({}), |label| json!({"session":label}));
                let state = registry
                    .invoke_grounding_helper("get_agent_cursor_state", session)
                    .await;
                if state.is_error == Some(true) { return Err(state); }
                PARKED.with(|slot| slot.take()).ok_or_else(|| failure("cursor_not_parked", "Pass a window and target, an accessibility element, or call move_cursor first."))
            }).await?;
            if pid.is_some_and(|pid| pid != parked.frame.pid)
                || id.is_some_and(|id| id != parked.frame.window_id)
            {
                return Err(failure(
                    "cursor_window_mismatch",
                    "The cursor is parked in a different window.",
                ));
            }
            (pid, id) = (Some(parked.frame.pid), Some(parked.frame.window_id));
            if point.is_none() && targets.is_empty() {
                point = Some(CursorPoint::Parked(parked));
            }
        }
        let (pid, id) = window(pid, id)?;
        for key in ["target", "targets", "object", "coordinate", "region_norm"] {
            args.as_object_mut().unwrap().remove(key);
        }
        args["pid"] = json!(pid);
        args["window_id"] = json!(id);
        Ok(Some(WindowGrounding {
            targets,
            region,
            point,
        }))
    }

    async fn resolve(
        &self,
        registry: &ToolRegistry,
        request: WindowGrounding,
        args: &Value,
        locate: bool,
    ) -> Result<Grounded, ToolResult> {
        let WindowGrounding {
            targets,
            region,
            mut point,
        } = request;
        let (pid, id) = (&args["pid"], &args["window_id"]);
        let mut read = json!({"pid":pid,"window_id":id});
        if let Some(session) = args.get("session") {
            read["session"] = session.clone();
        }
        read["include_accessibility_tree"] = json!(false);
        read["format"] = json!("png");
        read["native_resolution"] = json!(true);
        let (frame, image) = CAPTURE
            .scope(RefCell::new(GroundingCapture::new(!locate)), async {
                let result = registry
                    .invoke_grounding_helper("get_window_state", read)
                    .await;
                if result.is_error == Some(true) {
                    return Err(result);
                }
                if let Some(error) = result
                    .structured_content
                    .as_ref()
                    .and_then(|value| value.get("screenshot_error"))
                {
                    return Err(
                        ToolResult::error("Window capture failed.").with_structured(error.clone())
                    );
                }
                CAPTURE
                    .with(|slot| slot.borrow_mut().capture.take())
                    .ok_or_else(|| {
                        failure(
                            "capture_unavailable",
                            "No validated window image was returned.",
                        )
                    })
            })
            .await?;
        if pid.as_i64() != Some(i64::from(frame.pid))
            || id.as_u64() != Some(u64::from(frame.window_id))
        {
            return Err(failure(
                "capture_target_mismatch",
                "The captured window differs from the target.",
            ));
        }
        let [width, height] = frame.canvas;
        let full = [f64::from(width - 1), f64::from(height - 1)];
        if !targets.is_empty() {
            let bytes = image.as_ref();
            let cropped;
            let (image, transform) = if let Some(bounds) = region {
                cropped = crop(bytes, bounds).map_err(|err| ToolResult::error(err.to_string()))?;
                (cropped.0.as_slice(), cropped.1)
            } else {
                (bytes, [0.0, 0.0, full[0], full[1]])
            };
            let (unique, order) = distinct_targets(&targets);
            let matches = self
                .host
                .point_window(self.agent.as_deref().unwrap(), image, &unique)
                .await
                .map_err(ToolResult::error)?;
            if matches.len() != unique.len() {
                return Err(failure(
                    "invalid_points",
                    "Vision returned an incomplete batch.",
                ));
            }
            let candidates = matches
                .iter()
                .map(|group| cua_driver_core::grounding::candidates(group, transform, full))
                .collect::<Result<Vec<_>, _>>()?;
            if locate {
                let results: Vec<_> = targets
                    .iter()
                    .zip(order)
                    .map(|(target, index)| json!({"target":target,"candidates":candidates[index]}))
                    .collect();
                return Ok(Grounded::Locations(
                    ToolResult::text(serde_json::to_string(&results).unwrap())
                        .with_structured(json!({"pid":pid,"window_id":id,"results":results})),
                ));
            }
            point = Some(CursorPoint::Normalized(single_point(&candidates[0])?));
        }
        let GroundingImage::Action { id, .. } = image else {
            return Err(failure(
                "capture_unavailable",
                "No action capture was returned.",
            ));
        };
        Ok(Grounded::Point {
            capture: id,
            frame,
            pixels: point.ok_or_else(invalid)?.pixels(frame)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_prompts_share_a_request_but_never_resolve_ambiguity() {
        let prompts =
            ["Save", " Cancel ", "Save ", "Cancel"].map(|text| target_text(&json!(text)).unwrap());
        let (unique, indices) = distinct_targets(&prompts);
        assert_eq!(unique, ["Save", "Cancel"]);
        assert_eq!(indices, [0, 1, 0, 1]);
        let points = [[0.0, 0.0], [500.0, 250.0]];
        assert_eq!(
            single_point(&[]).unwrap_err().structured_content.unwrap()["code"],
            "target_not_found"
        );
        assert_eq!(single_point(&points[..1]).unwrap(), points[0]);
        assert_eq!(
            single_point(&points)
                .unwrap_err()
                .structured_content
                .unwrap(),
            json!({"code":"ambiguous_target","candidates":points})
        );
    }
}
