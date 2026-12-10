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
    #[cfg(target_os = "macos")]
    fn window_owner_pid(&self, window_id: u32) -> Option<i32> {
        platform_macos::windows::window_info_by_id(window_id).map(|info| info.pid)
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
            mut pid,
            window_id: mut id,
        } = request;
        if !targets.is_empty() && self.agent.is_none() {
            return Err(ToolResult::error(
                "Window vision requires an authenticated agent",
            ));
        }
        if (pid.is_none() && id.is_none()) || (point.is_none() && targets.is_empty()) {
            let parked = PARKED
                .scope(RefCell::new(None), async {
                    let session = args
                        .get("session")
                        .map_or_else(|| json!({}), |label| json!({"session":label}));
                    let state = registry
                        .invoke_grounding_helper("get_agent_cursor_state", session)
                        .await;
                    if state.is_error == Some(true) {
                        return Err(state);
                    }
                    PARKED.with(|slot| slot.take()).ok_or_else(|| {
                        failure(
                            "cursor_not_parked",
                            "Pass a window and target, an accessibility element, or call move_cursor first.",
                        )
                    })
                })
                .await;
            let parked = match parked {
                Ok(parked) => parked,
                Err(not_parked) => {
                    if let (None, Some(wid)) = (pid, id) {
                        if let Ok((owner_pid, wid)) = window(None, Some(wid)) {
                            registry.authorize_grounding_target(owner_pid, wid).await?;
                        }
                    }
                    return Err(not_parked);
                }
            };
            registry
                .authorize_grounding_target(parked.frame.pid, parked.frame.window_id)
                .await?;
            if let (None, Some(wid)) = (pid, id) {
                if wid != parked.frame.window_id {
                    if let Ok((owner_pid, wid)) = window(None, Some(wid)) {
                        registry.authorize_grounding_target(owner_pid, wid).await?;
                    }
                }
            }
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
        registry.authorize_grounding_target(pid, id).await?;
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
        if (pid, id) != (frame.pid, frame.window_id) {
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
        let parsed = cua_driver_core::grounding::parse_grounding_selector(
            "locate",
            &json!({"targets":["Save", " Cancel ", "Save ", "Cancel"]}),
        )
        .unwrap()
        .unwrap();
        let (unique, indices) = distinct_targets(&parsed.targets);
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
