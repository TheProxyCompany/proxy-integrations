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
    /// An earlier feedback id this submission is a follow-up mention of.
    /// A follow-up writes nothing to the feedback service; it updates the
    /// existing tether record in the shared party thread.
    #[serde(default)]
    pub(crate) follow_up_to: Option<String>,
}

#[derive(Debug, Clone)]
pub struct FeedbackSubmission {
    pub feedback_id: String,
    pub screenshot_attached: bool,
    /// The shared party thread record for this feedback, when one was written.
    pub tether: Option<FeedbackTether>,
}

/// The shared party thread record a feedback submission is tethered to.
/// One feedback id owns one record; a repeat mention updates that record.
#[derive(Debug, Clone, serde::Serialize)]
pub struct FeedbackTether {
    pub conversation_id: String,
    pub party_title: String,
    pub message_id: String,
    /// True when the record already existed for this feedback id and was
    /// updated in place instead of a second record being added.
    pub updated: bool,
    /// One plain line for the person who gave the feedback.
    pub receipt: String,
}

/// What the host needs to write or update a feedback's tether record.
/// `feedback_id` is the dedupe key: one id, one record in the party thread.
#[derive(Debug, Clone)]
pub struct FeedbackTetherEntry {
    pub feedback_id: String,
    pub summary: String,
    /// New words for this mention: the user's report on the first submission,
    /// or the follow-up note on a repeat mention.
    pub note: Option<String>,
    pub category: Option<String>,
    pub source: String,
    pub agent_id: Option<String>,
    pub participant_id: Option<String>,
    pub app_version: Option<String>,
    pub grand_central_version: String,
    pub device_id: Option<String>,
    pub device_label: Option<String>,
    pub device_kind: Option<String>,
    pub device_chip: Option<String>,
    pub os: &'static str,
    pub arch: &'static str,
    /// False on the first tether of a feedback id, true for a follow-up.
    pub follow_up: bool,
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

    /// Write or update the shared party thread record for a feedback id.
    ///
    /// The host resolves the party thread from `participant_id` (the seat that
    /// submitted the feedback) and dedupes on `feedback_id`: the same id
    /// always lands on one record, so a repeat mention updates it in place.
    /// `Ok(None)` means there is no shared party thread to tether to; the
    /// default is a no-op for hosts without party storage.
    async fn tether_feedback(
        &self,
        entry: &FeedbackTetherEntry,
    ) -> Result<Option<FeedbackTether>, String> {
        let _ = entry;
        Ok(None)
    }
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
                },
                "follow_up_to": {
                    "type": "string",
                    "description": "Optional feedback_id of an earlier report. When set, this is a follow-up mention of that feedback: nothing new is sent to the feedback service, and the existing tether record in the shared party thread is updated in place instead of a second record being added."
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
                "screenshot_attached": { "type": "boolean" },
                "tethered": { "type": "boolean" },
                "tether": {
                    "type": ["object", "null"],
                    "properties": {
                        "conversation_id": { "type": "string" },
                        "party_title": { "type": "string" },
                        "message_id": { "type": "string" },
                        "updated": { "type": "boolean" },
                        "receipt": { "type": "string" }
                    }
                },
                "receipt": { "type": "string" }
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
        Ok(submission) => {
            let receipt = submission
                .tether
                .as_ref()
                .map(|tether| tether.receipt.clone())
                .unwrap_or_else(|| format!("Feedback {} sent.", submission.feedback_id));
            ToolCallResult::structured(json!({
                "success": true,
                "feedback_id": submission.feedback_id,
                "screenshot_attached": submission.screenshot_attached,
                "tethered": submission.tether.is_some(),
                "tether": submission.tether,
                "receipt": receipt
            }))
        }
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
    parsed.follow_up_to = normalize_optional("follow_up_to", parsed.follow_up_to, 128)?;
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
    if let Some(target) = report.follow_up_to.clone() {
        return follow_up_feedback_tether(pool, &report, target, source, agent_id, participant_id)
            .await;
    }
    let (route, sender) = pool.clone().route(data_dir).await?;
    let proxy_version = current_proxy_version().await;
    let screenshot = prepare_screenshot(&report).await?;
    let body = json!({
        "schema_version": 2,
        "user_report": report.user_report.clone(),
        "summary": report.summary.clone(),
        "details": report.details.clone(),
        "category": report.category.clone().unwrap_or_else(|| "other".to_string()),
        "reproduction": report.reproduction.clone(),
        "log_excerpt": report.log_excerpt.clone(),
        "screenshot": screenshot,
        "source": source,
        "app_version": proxy_version.clone(),
        "context": {
            "grand_central_version": pool.version(),
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "agent_id": agent_id.clone(),
            "participant_id": participant_id.clone(),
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
    let mut submission = sender.send(&route, body).await?;
    let entry = FeedbackTetherEntry {
        feedback_id: submission.feedback_id.clone(),
        summary: report.summary.clone(),
        note: Some(report.user_report.clone()),
        category: report.category.clone(),
        source: source.to_string(),
        agent_id,
        participant_id,
        app_version: proxy_version,
        grand_central_version: pool.version().to_string(),
        device_id: Some(route.registry_device_id.clone()),
        device_label: route.device_label.clone(),
        device_kind: route.device_kind.clone(),
        device_chip: route.chip.clone(),
        os: std::env::consts::OS,
        arch: std::env::consts::ARCH,
        follow_up: false,
    };
    match pool.tether_feedback(&entry).await {
        Ok(tether) => submission.tether = tether,
        Err(error) => tracing::warn!(
            source,
            feedback_id = %submission.feedback_id,
            error,
            "proxy feedback: tether failed"
        ),
    }
    Ok(submission)
}

/// Record a repeat mention of an existing feedback id on the same tether
/// record. Nothing is sent to the feedback service: this only updates the
/// shared party thread record that feedback id already owns.
async fn follow_up_feedback_tether(
    pool: Arc<dyn FeedbackHost>,
    report: &FeedbackReport,
    feedback_id: String,
    source: &str,
    agent_id: Option<String>,
    participant_id: Option<String>,
) -> Result<FeedbackSubmission, String> {
    let entry = FeedbackTetherEntry {
        feedback_id: feedback_id.clone(),
        summary: report.summary.clone(),
        note: Some(report.user_report.clone()),
        category: report.category.clone(),
        source: source.to_string(),
        agent_id,
        participant_id,
        app_version: None,
        grand_central_version: pool.version().to_string(),
        device_id: None,
        device_label: None,
        device_kind: None,
        device_chip: None,
        os: std::env::consts::OS,
        arch: std::env::consts::ARCH,
        follow_up: true,
    };
    match pool.tether_feedback(&entry).await? {
        Some(tether) => Ok(FeedbackSubmission {
            feedback_id,
            screenshot_attached: false,
            tether: Some(tether),
        }),
        None => Err(format!(
            "Feedback {feedback_id} has no shared party thread to tether a follow-up to."
        )),
    }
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

    struct FakeSender {
        feedback_id: String,
        sent: Arc<std::sync::Mutex<Vec<Value>>>,
    }

    #[async_trait::async_trait]
    impl FeedbackSender for FakeSender {
        async fn send(
            &self,
            _route: &FeedbackRoute,
            body: Value,
        ) -> Result<FeedbackSubmission, String> {
            self.sent.lock().unwrap().push(body);
            Ok(FeedbackSubmission {
                feedback_id: self.feedback_id.clone(),
                screenshot_attached: false,
                tether: None,
            })
        }
    }

    struct FakeHost {
        feedback_id: String,
        sent: Arc<std::sync::Mutex<Vec<Value>>>,
        entries: Arc<std::sync::Mutex<Vec<FeedbackTetherEntry>>>,
        tethers: Arc<std::sync::Mutex<std::collections::HashMap<String, FeedbackTether>>>,
        tether_available: bool,
        fail_tether: bool,
    }

    impl FakeHost {
        fn new(feedback_id: &str) -> Self {
            Self {
                feedback_id: feedback_id.to_string(),
                sent: Arc::default(),
                entries: Arc::default(),
                tethers: Arc::default(),
                tether_available: true,
                fail_tether: false,
            }
        }
    }

    #[async_trait::async_trait]
    impl FeedbackHost for FakeHost {
        fn participant_for_runtime_agent(
            &self,
            _agent: &proxy_node_server::mcp_server::RuntimeAgentInfo,
        ) -> Result<Option<String>, String> {
            Ok(None)
        }

        async fn route(
            self: Arc<Self>,
            _data_dir: &Path,
        ) -> Result<(FeedbackRoute, Box<dyn FeedbackSender>), String> {
            Ok((
                FeedbackRoute {
                    username: "liam".to_string(),
                    registry_device_id: "dev_studio".to_string(),
                    device_label: Some("Studio".to_string()),
                    hardware_model: Some("Mac14,2".to_string()),
                    device_kind: Some("mac".to_string()),
                    chip: Some("Apple M2".to_string()),
                    memory_bytes: None,
                    gpu_core_count: None,
                    tflops_fp16: None,
                },
                Box::new(FakeSender {
                    feedback_id: self.feedback_id.clone(),
                    sent: Arc::clone(&self.sent),
                }),
            ))
        }

        fn version(&self) -> &'static str {
            "0.1.0-test"
        }

        async fn tether_feedback(
            &self,
            entry: &FeedbackTetherEntry,
        ) -> Result<Option<FeedbackTether>, String> {
            self.entries.lock().unwrap().push(entry.clone());
            if self.fail_tether {
                return Err("tether store unavailable".to_string());
            }
            if !self.tether_available {
                return Ok(None);
            }
            let mut tethers = self.tethers.lock().unwrap();
            let tether = match tethers.get_mut(&entry.feedback_id) {
                Some(existing) => {
                    existing.updated = true;
                    existing.receipt = format!(
                        "Follow-up added to feedback {} in \"{}\".",
                        entry.feedback_id, existing.party_title
                    );
                    existing.clone()
                }
                None => {
                    let tether = FeedbackTether {
                        conversation_id: "party-1".to_string(),
                        party_title: "Founders".to_string(),
                        message_id: "message-1".to_string(),
                        updated: false,
                        receipt: format!(
                            "Feedback {} tethered to \"Founders\".",
                            entry.feedback_id
                        ),
                    };
                    tethers.insert(entry.feedback_id.clone(), tether.clone());
                    tether
                }
            };
            Ok(Some(tether))
        }
    }

    fn sample_report(extra: Value) -> FeedbackReport {
        let mut args = json!({
            "user_report": "The gear does nothing when I click it.",
            "summary": "Private-thread gear does not open",
            "details": "Observed: clicking the gear does nothing.",
            "capture_screenshot": false
        });
        for (key, value) in extra.as_object().unwrap() {
            args[key] = value.clone();
        }
        parse_report(args).expect("valid feedback")
    }

    #[tokio::test]
    async fn a_successful_submission_tethers_to_the_shared_party_thread_under_its_feedback_id() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let host = Arc::new(FakeHost::new("fb-123"));
        let pool: Arc<dyn FeedbackHost> = host.clone();

        let submission = submit_feedback_report(
            directory.path(),
            pool,
            sample_report(json!({})),
            "proxy-feedback-mcp",
            Some("the-captain".to_string()),
            Some("party-1:the-captain".to_string()),
        )
        .await
        .expect("submission succeeds");

        assert_eq!(submission.feedback_id, "fb-123");
        let tether = submission.tether.expect("tethered");
        assert!(!tether.updated);
        assert_eq!(tether.conversation_id, "party-1");
        assert_eq!(tether.receipt, "Feedback fb-123 tethered to \"Founders\".");

        let entries = host.entries.lock().unwrap();
        assert_eq!(entries.len(), 1);
        let entry = &entries[0];
        assert_eq!(entry.feedback_id, "fb-123");
        assert_eq!(entry.source, "proxy-feedback-mcp");
        assert_eq!(entry.participant_id.as_deref(), Some("party-1:the-captain"));
        assert_eq!(entry.device_id.as_deref(), Some("dev_studio"));
        assert_eq!(entry.device_label.as_deref(), Some("Studio"));
        assert_eq!(entry.grand_central_version, "0.1.0-test");
        assert!(!entry.follow_up);
        assert_eq!(host.sent.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_follow_up_mention_updates_the_same_tether_without_sending_again() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let host = Arc::new(FakeHost::new("fb-123"));
        let pool: Arc<dyn FeedbackHost> = host.clone();

        let first = submit_feedback_report(
            directory.path(),
            pool.clone(),
            sample_report(json!({})),
            "proxy-feedback-mcp",
            Some("the-captain".to_string()),
            Some("party-1:the-captain".to_string()),
        )
        .await
        .expect("first submission succeeds");
        assert!(!first.tether.expect("tethered").updated);

        let follow_up = submit_feedback_report(
            directory.path(),
            pool,
            sample_report(json!({
                "user_report": "Still broken after a restart.",
                "summary": "Gear still does not open",
                "follow_up_to": "fb-123"
            })),
            "proxy-feedback-mcp",
            Some("the-captain".to_string()),
            Some("party-1:the-captain".to_string()),
        )
        .await
        .expect("follow-up succeeds");

        assert_eq!(follow_up.feedback_id, "fb-123");
        assert!(follow_up.tether.expect("tethered").updated);
        assert_eq!(
            host.sent.lock().unwrap().len(),
            1,
            "a follow-up mention does not send a second report"
        );
        let entries = host.entries.lock().unwrap();
        assert_eq!(entries.len(), 2);
        assert!(entries[1].follow_up);
        assert_eq!(entries[1].feedback_id, "fb-123");
        assert_eq!(host.tethers.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_tether_failure_keeps_the_feedback_id_and_the_report() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let mut host = FakeHost::new("fb-123");
        host.fail_tether = true;
        let host = Arc::new(host);
        let pool: Arc<dyn FeedbackHost> = host.clone();

        let submission = submit_feedback_report(
            directory.path(),
            pool,
            sample_report(json!({})),
            "proxy-feedback-mcp",
            Some("the-captain".to_string()),
            Some("party-1:the-captain".to_string()),
        )
        .await
        .expect("the report still lands with the feedback service");

        assert_eq!(submission.feedback_id, "fb-123");
        assert!(submission.tether.is_none());
        assert_eq!(host.sent.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_follow_up_without_a_shared_party_thread_is_refused() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let mut host = FakeHost::new("fb-123");
        host.tether_available = false;
        let host = Arc::new(host);
        let pool: Arc<dyn FeedbackHost> = host.clone();

        let error = submit_feedback_report(
            directory.path(),
            pool,
            sample_report(json!({
                "summary": "Gear still does not open",
                "follow_up_to": "fb-123"
            })),
            "proxy-feedback-mcp",
            Some("the-captain".to_string()),
            None,
        )
        .await
        .expect_err("no tether to follow up on");

        assert!(error.contains("no shared party thread"), "{error}");
        assert!(host.sent.lock().unwrap().is_empty());
    }
}
