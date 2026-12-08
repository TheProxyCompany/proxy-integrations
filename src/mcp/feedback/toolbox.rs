#[allow(unused_imports)]
use crate::ToolCallResultExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use serde::Deserialize;
use serde_json::{json, Value};

use proxy_node_server::mcp_protocol::{ToolCallResult, ToolDefinition};

const MAX_USER_REPORT_CHARS: usize = 16_000;
const MAX_SUMMARY_CHARS: usize = 240;
const MAX_DETAILS_CHARS: usize = 8_000;
const MAX_REPRODUCTION_CHARS: usize = 4_000;
const MAX_LOG_EXCERPT_CHARS: usize = 12_000;
const MAX_SCREENSHOT_PATH_CHARS: usize = 4_096;
const MAX_SCREENSHOT_BYTES: usize = 8 * 1024 * 1024;
const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

#[derive(Debug, Clone, Deserialize)]
pub struct FeedbackReport {
    pub(crate) user_report: String,
    pub(crate) summary: String,
    pub(crate) details: String,
    #[serde(default)]
    pub(crate) category: Option<String>,
    #[serde(default)]
    pub(crate) reproduction: Option<String>,
    #[serde(default)]
    pub(crate) log_excerpt: Option<String>,
    #[serde(default)]
    pub(crate) screenshot_path: Option<String>,
    #[serde(default = "default_capture_screenshot")]
    pub(crate) capture_screenshot: bool,
}

#[derive(Debug, Clone)]
pub struct FeedbackSubmission {
    pub feedback_id: String,
    pub screenshot_attached: bool,
}

#[derive(Clone)]
pub struct FeedbackToolContext {
    pub(crate) proxy_pool: Option<Arc<dyn FeedbackHost>>,
    pub(crate) data_dir: PathBuf,
}

#[async_trait::async_trait]
pub trait FeedbackHost: Send + Sync {
    fn participant_for_runtime_agent(
        &self,
        agent: &proxy_node_server::mcp_server::RuntimeAgentInfo,
    ) -> Result<Option<String>, String>;
    async fn route(
        self: Arc<Self>,
        data_dir: &Path,
    ) -> Result<(FeedbackRoute, Box<dyn FeedbackSender>), String>;
    fn version(&self) -> &'static str;
}

#[async_trait::async_trait]
pub trait FeedbackSender: Send + Sync {
    async fn send(&self, route: &FeedbackRoute, body: Value) -> Result<FeedbackSubmission, String>;
}
pub struct FeedbackRoute {
    pub username: String,
    pub registry_device_id: String,
    pub device_label: Option<String>,
    pub hardware_model: Option<String>,
    pub device_kind: Option<String>,
    pub chip: Option<String>,
    pub memory_bytes: Option<u64>,
    pub gpu_core_count: Option<u32>,
    pub tflops_fp16: Option<f64>,
}

pub fn tools() -> Vec<ToolDefinition> {
    vec![ToolDefinition {
        name: "proxy_submit_feedback".to_string(),
        title: Some("Submit Feedback".to_string()),
        description: include_str!("docs/proxy_submit_feedback.md").to_string(),
        annotations: json!({
            "destructiveHint": false,
            "idempotentHint": false,
            "openWorldHint": true,
            "readOnlyHint": false
        }),
        input_schema: json!({
            "type": "object",
            "properties": {
                "user_report": {
                    "type": "string",
                    "description": "The user's report exactly as written. Preserve it verbatim; do not paraphrase or replace it with your diagnosis."
                },
                "summary": {
                    "type": "string",
                    "description": "A short title naming the concrete issue or improvement."
                },
                "details": {
                    "type": "string",
                    "description": "What happened, what was expected, and why it matters."
                },
                "category": {
                    "type": "string",
                    "enum": ["bug", "usability", "feature", "performance", "other"]
                },
                "reproduction": {
                    "type": "string",
                    "description": "Optional concise steps that reproduce the issue."
                },
                "log_excerpt": {
                    "type": "string",
                    "description": "Optional short, relevant, redacted excerpt from glue.log. Never include secrets or unrelated user data."
                },
                "screenshot_path": {
                    "type": "string",
                    "description": "Optional PNG path returned by `proxy screenshot`. The tool reads and attaches this file."
                },
                "capture_screenshot": {
                    "type": "boolean",
                    "default": true,
                    "description": "Capture the current Proxy window when screenshot_path is absent. Set false only when the user declines or capture is impossible."
                }
            },
            "required": ["user_report", "summary", "details"],
            "additionalProperties": false
        }),
        output_schema: Some(json!({
            "type": "object",
            "properties": {
                "success": { "type": "boolean" },
                "feedback_id": { "type": "string" },
                "screenshot_attached": { "type": "boolean" }
            },
            "required": ["success", "feedback_id", "screenshot_attached"],
            "additionalProperties": false
        })),
    }]
}

pub(crate) async fn handle_submit_feedback(
    context: &FeedbackToolContext,
    args: Value,
    agent_id: Option<String>,
    participant_id: Option<String>,
) -> ToolCallResult {
    let report = match parse_report(args) {
        Ok(report) => report,
        Err(error) => {
            log_failed_submission("proxy-feedback-mcp", participant_id.as_deref(), &error);
            return ToolCallResult::error(error);
        }
    };
    let Some(pool) = context.proxy_pool.as_ref().map(Arc::clone) else {
        let error =
            "Feedback is unavailable until this Proxy device is connected to a proxy.ing account.";
        log_failed_submission("proxy-feedback-mcp", participant_id.as_deref(), error);
        return ToolCallResult::error(error);
    };
    match submit_feedback_report(
        &context.data_dir,
        pool,
        report,
        "proxy-feedback-mcp",
        agent_id,
        participant_id,
    )
    .await
    {
        Ok(submission) => ToolCallResult::structured(json!({
            "success": true,
            "feedback_id": submission.feedback_id,
            "screenshot_attached": submission.screenshot_attached
        })),
        Err(error) => ToolCallResult::error(error),
    }
}

pub fn parse_report(args: Value) -> Result<FeedbackReport, String> {
    let mut parsed: FeedbackReport =
        serde_json::from_value(args).map_err(|error| format!("Invalid feedback: {error}"))?;
    parsed.user_report =
        preserve_required("user_report", parsed.user_report, MAX_USER_REPORT_CHARS)?;
    parsed.summary = normalize_required("summary", parsed.summary, MAX_SUMMARY_CHARS)?;
    parsed.details = normalize_required("details", parsed.details, MAX_DETAILS_CHARS)?;
    parsed.category = normalize_optional("category", parsed.category, 40)?;
    if let Some(category) = parsed.category.as_deref() {
        if !matches!(
            category,
            "bug" | "usability" | "feature" | "performance" | "other"
        ) {
            return Err(
                "category must be bug, usability, feature, performance, or other".to_string(),
            );
        }
    }
    parsed.reproduction =
        normalize_optional("reproduction", parsed.reproduction, MAX_REPRODUCTION_CHARS)?;
    parsed.log_excerpt =
        normalize_optional("log_excerpt", parsed.log_excerpt, MAX_LOG_EXCERPT_CHARS)?;
    parsed.screenshot_path = normalize_optional(
        "screenshot_path",
        parsed.screenshot_path,
        MAX_SCREENSHOT_PATH_CHARS,
    )?;
    Ok(parsed)
}

/// Submit one report as this Proxy device. A failure is logged with its text,
/// so a refused submission leaves a line in glue.log, not only an error
/// returned to the agent.
pub async fn submit_feedback_report(
    data_dir: &Path,
    pool: Arc<dyn FeedbackHost>,
    report: FeedbackReport,
    source: &str,
    agent_id: Option<String>,
    participant_id: Option<String>,
) -> Result<FeedbackSubmission, String> {
    let result = send_feedback_report(
        data_dir,
        pool,
        report,
        source,
        agent_id,
        participant_id.clone(),
    )
    .await;
    if let Err(error) = &result {
        log_failed_submission(source, participant_id.as_deref(), error);
    }
    result
}

fn log_failed_submission(source: &str, participant_id: Option<&str>, error: &str) {
    tracing::warn!(
        source,
        participant = participant_id.unwrap_or(""),
        error,
        "proxy feedback: submission failed"
    );
}

async fn send_feedback_report(
    data_dir: &Path,
    pool: Arc<dyn FeedbackHost>,
    report: FeedbackReport,
    source: &str,
    agent_id: Option<String>,
    participant_id: Option<String>,
) -> Result<FeedbackSubmission, String> {
    let (route, sender) = pool.clone().route(data_dir).await?;
    let proxy_version = current_proxy_version().await;
    let screenshot = prepare_screenshot(&report).await?;
    let body = json!({
        "schema_version": 2,
        "user_report": report.user_report,
        "summary": report.summary,
        "details": report.details,
        "category": report.category.unwrap_or_else(|| "other".to_string()),
        "reproduction": report.reproduction,
        "log_excerpt": report.log_excerpt,
        "screenshot": screenshot,
        "source": source,
        "app_version": proxy_version,
        "context": {
            "grand_central_version": pool.version(),
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "agent_id": agent_id,
            "participant_id": participant_id,
            "device": {
                "id": route.registry_device_id.clone(),
                "label": route.device_label.clone(),
                "hardware_model": route.hardware_model.clone(),
                "kind": route.device_kind.clone(),
                "chip": route.chip.clone(),
                "memory_bytes": route.memory_bytes,
                "gpu_core_count": route.gpu_core_count,
                "tflops_fp16": route.tflops_fp16
            }
        }
    });
    sender.send(&route, body).await
}

fn default_capture_screenshot() -> bool {
    true
}

async fn prepare_screenshot(report: &FeedbackReport) -> Result<Option<Value>, String> {
    let (path, remove_after_read) = match report.screenshot_path.as_deref() {
        Some(path) => (path.to_string(), false),
        None if report.capture_screenshot => {
            let result = crate::bridge::call_swift_async("screenshot.capture", &json!({}))
                .await
                .map_err(|error| format!("Could not capture the Proxy screenshot: {error}"))?;
            let path = result
                .get("path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|path| !path.is_empty())
                .ok_or_else(|| "Proxy screenshot capture returned no path.".to_string())?;
            (path.to_string(), true)
        }
        None => return Ok(None),
    };

    let bytes = tokio::fs::read(&path)
        .await
        .map_err(|error| format!("Could not read the Proxy screenshot at '{path}': {error}"))?;
    if remove_after_read {
        let _ = tokio::fs::remove_file(&path).await;
    }
    if bytes.len() > MAX_SCREENSHOT_BYTES {
        return Err(format!(
            "Proxy screenshot must be at most {} MiB.",
            MAX_SCREENSHOT_BYTES / (1024 * 1024)
        ));
    }
    if !bytes.starts_with(PNG_SIGNATURE) {
        return Err("Proxy feedback screenshots must be PNG files.".to_string());
    }

    Ok(Some(json!({
        "media_type": "image/png",
        "data_base64": STANDARD.encode(bytes),
    })))
}

async fn current_proxy_version() -> Option<String> {
    crate::bridge::call_swift_async("update.status", &json!({}))
        .await
        .ok()
        .and_then(|status| {
            status
                .get("current_version")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|version| !version.is_empty() && *version != "unknown")
                .map(str::to_string)
        })
        .or_else(|| {
            std::env::var("PROXY_APP_VERSION")
                .ok()
                .map(|version| version.trim().to_string())
                .filter(|version| !version.is_empty())
        })
}

fn normalize_required(field: &str, value: String, max_chars: usize) -> Result<String, String> {
    let value = value.trim().to_string();
    if value.is_empty() {
        return Err(format!("{field} is required"));
    }
    if value.chars().count() > max_chars {
        return Err(format!("{field} must be at most {max_chars} characters"));
    }
    Ok(value)
}

fn preserve_required(field: &str, value: String, max_chars: usize) -> Result<String, String> {
    if value.trim().is_empty() {
        return Err(format!("{field} is required"));
    }
    if value.chars().count() > max_chars {
        return Err(format!("{field} must be at most {max_chars} characters"));
    }
    Ok(value)
}

fn normalize_optional(
    field: &str,
    value: Option<String>,
    max_chars: usize,
) -> Result<Option<String>, String> {
    let Some(value) = value else { return Ok(None) };
    let value = value.trim().to_string();
    if value.is_empty() {
        return Ok(None);
    }
    if value.chars().count() > max_chars {
        return Err(format!("{field} must be at most {max_chars} characters"));
    }
    Ok(Some(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn explicit_screenshot_is_encoded_without_deleting_the_source() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("feedback.png");
        let bytes = [PNG_SIGNATURE.as_slice(), b"feedback"].concat();
        tokio::fs::write(&path, &bytes)
            .await
            .expect("write screenshot");
        let report = parse_report(json!({
            "user_report": "The gear did nothing.",
            "summary": "Gear did not open",
            "details": "Observed no response.",
            "screenshot_path": path.to_string_lossy()
        }))
        .expect("valid feedback");

        let screenshot = prepare_screenshot(&report)
            .await
            .expect("prepare screenshot")
            .expect("screenshot payload");

        assert_eq!(screenshot["media_type"], json!("image/png"));
        assert_eq!(screenshot["data_base64"], json!(STANDARD.encode(bytes)));
        assert!(
            path.exists(),
            "caller-owned screenshot should remain on disk"
        );
    }
}
