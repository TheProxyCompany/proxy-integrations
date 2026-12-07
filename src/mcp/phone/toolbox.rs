//! Phone-control tool definitions and WebDriverAgent HTTP client.
//!
//! The phone station is a WebDriverAgent instance addressed by the
//! `PROXY_PHONE_WDA_URL` environment variable. When the variable is unset no
//! station exists: `phone_status` reports that state and every other tool
//! returns an actionable error.

#[allow(unused_imports)]
use crate::error::ToolCallResultExt as _;
use std::sync::OnceLock;
use std::time::Duration;

use reqwest::Method;
use serde_json::{json, Value};
use tokio::sync::Mutex;

use proxy_node_server::mcp_protocol::{ToolCallResult, ToolContent, ToolDefinition};

const WDA_URL_ENV: &str = "PROXY_PHONE_WDA_URL";

static HTTP: OnceLock<reqwest::Client> = OnceLock::new();
static SESSION: OnceLock<Mutex<Option<String>>> = OnceLock::new();

pub fn all_tools() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            name: "phone_status".to_string(),
            title: Some("Phone Station Status".to_string()),
            description:
                "Report whether a phone station is configured and reachable, including WebDriverAgent health."
                    .to_string(),
            annotations: annotations(true),
            input_schema: json!({ "type": "object", "properties": {} }),
            output_schema: None,
        },
        ToolDefinition {
            name: "phone_screenshot".to_string(),
            title: Some("Phone Screenshot".to_string()),
            description: "Capture the phone screen as a PNG image.".to_string(),
            annotations: annotations(true),
            input_schema: json!({ "type": "object", "properties": {} }),
            output_schema: None,
        },
        ToolDefinition {
            name: "phone_source".to_string(),
            title: Some("Phone Element Tree".to_string()),
            description:
                "Read the phone's current UI element tree as JSON. Use this to find element positions before tapping."
                    .to_string(),
            annotations: annotations(true),
            input_schema: json!({ "type": "object", "properties": {} }),
            output_schema: None,
        },
        ToolDefinition {
            name: "phone_tap".to_string(),
            title: Some("Phone Tap".to_string()),
            description: "Tap the phone screen at a coordinate in points.".to_string(),
            annotations: annotations(false),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "x": { "type": "number", "description": "Horizontal coordinate in points." },
                    "y": { "type": "number", "description": "Vertical coordinate in points." }
                },
                "required": ["x", "y"]
            }),
            output_schema: None,
        },
        ToolDefinition {
            name: "phone_press_button".to_string(),
            title: Some("Phone Press Button".to_string()),
            description: "Press a hardware button on the phone.".to_string(),
            annotations: annotations(false),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "enum": ["home", "volumeUp", "volumeDown", "lock"],
                        "description": "Which hardware button to press."
                    }
                },
                "required": ["name"]
            }),
            output_schema: None,
        },
        ToolDefinition {
            name: "phone_type_text".to_string(),
            title: Some("Phone Type Text".to_string()),
            description:
                "Type text on the phone keyboard. A text field must already be focused."
                    .to_string(),
            annotations: annotations(false),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "text": { "type": "string", "description": "Text to type." }
                },
                "required": ["text"]
            }),
            output_schema: None,
        },
        ToolDefinition {
            name: "phone_swipe".to_string(),
            title: Some("Phone Swipe".to_string()),
            description:
                "Drag from one coordinate to another over a duration. Use short durations for swipes and longer ones for drag-and-drop."
                    .to_string(),
            annotations: annotations(false),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "from_x": { "type": "number", "description": "Start horizontal coordinate in points." },
                    "from_y": { "type": "number", "description": "Start vertical coordinate in points." },
                    "to_x": { "type": "number", "description": "End horizontal coordinate in points." },
                    "to_y": { "type": "number", "description": "End vertical coordinate in points." },
                    "duration": { "type": "number", "description": "Gesture duration in seconds.", "default": 0.5 }
                },
                "required": ["from_x", "from_y", "to_x", "to_y"]
            }),
            output_schema: None,
        },
        ToolDefinition {
            name: "phone_open_url".to_string(),
            title: Some("Phone Open URL".to_string()),
            description:
                "Open a URL on the phone. Supports web URLs and app deep links."
                    .to_string(),
            annotations: annotations(false),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "url": { "type": "string", "description": "URL or deep link to open." }
                },
                "required": ["url"]
            }),
            output_schema: None,
        },
    ]
}

pub async fn handle_phone_tool_call(name: &str, args: Value) -> ToolCallResult {
    if name == "phone_status" {
        return handle_status().await;
    }

    let Some(base) = station_url() else {
        return ToolCallResult::error(format!(
            "No phone station is configured. Set {WDA_URL_ENV} to the WebDriverAgent base URL (e.g. http://127.0.0.1:8100) to enable phone control."
        ));
    };

    let result = match name {
        "phone_screenshot" => handle_screenshot(&base).await,
        "phone_source" => handle_source(&base).await,
        "phone_tap" => handle_tap(&base, &args).await,
        "phone_press_button" => handle_press_button(&base, &args).await,
        "phone_type_text" => handle_type_text(&base, &args).await,
        "phone_swipe" => handle_swipe(&base, &args).await,
        "phone_open_url" => handle_open_url(&base, &args).await,
        _ => return ToolCallResult::error(format!("Unknown phone tool: {name}")),
    };

    result.unwrap_or_else(ToolCallResult::error)
}

async fn handle_status() -> ToolCallResult {
    let Some(base) = station_url() else {
        return ToolCallResult::structured(json!({
            "available": false,
            "reason": format!("{WDA_URL_ENV} is unset; no phone station is configured."),
        }));
    };

    match wda_request(Method::GET, &format!("{base}/status"), None).await {
        Ok(payload) => ToolCallResult::structured(json!({
            "available": true,
            "wda_url": base,
            "session_id": payload.get("sessionId").cloned().unwrap_or(Value::Null),
            "status": payload.get("value").cloned().unwrap_or(Value::Null),
        })),
        Err(reason) => ToolCallResult::structured(json!({
            "available": false,
            "wda_url": base,
            "reason": reason,
        })),
    }
}

async fn handle_screenshot(base: &str) -> Result<ToolCallResult, String> {
    let payload = wda_request(Method::GET, &format!("{base}/screenshot"), None).await?;
    let data = payload
        .get("value")
        .and_then(Value::as_str)
        .ok_or_else(|| "WebDriverAgent screenshot response missing image data".to_string())?;
    Ok(ToolCallResult {
        content: vec![ToolContent::Image {
            data: data.to_string(),
            mime_type: "image/png".to_string(),
        }],
        structured_content: None,
        is_error: None,
    })
}

async fn handle_source(base: &str) -> Result<ToolCallResult, String> {
    let payload = session_request(base, Method::GET, "/source?format=json", None).await?;
    Ok(ToolCallResult::success(
        payload.get("value").cloned().unwrap_or(Value::Null),
    ))
}

async fn handle_tap(base: &str, args: &Value) -> Result<ToolCallResult, String> {
    let x = required_f64(args, "x")?;
    let y = required_f64(args, "y")?;
    session_request(
        base,
        Method::POST,
        "/wda/tap/0",
        Some(json!({ "x": x, "y": y })),
    )
    .await?;
    Ok(ToolCallResult::text(format!("Tapped ({x}, {y})")))
}

async fn handle_press_button(base: &str, args: &Value) -> Result<ToolCallResult, String> {
    let name = required_str(args, "name")?;
    session_request(
        base,
        Method::POST,
        "/wda/pressButton",
        Some(json!({ "name": name })),
    )
    .await?;
    Ok(ToolCallResult::text(format!("Pressed {name}")))
}

async fn handle_type_text(base: &str, args: &Value) -> Result<ToolCallResult, String> {
    let text = required_str(args, "text")?;
    let keys: Vec<String> = text.chars().map(String::from).collect();
    let count = keys.len();
    session_request(
        base,
        Method::POST,
        "/wda/keys",
        Some(json!({ "value": keys })),
    )
    .await?;
    Ok(ToolCallResult::text(format!("Typed {count} characters")))
}

async fn handle_swipe(base: &str, args: &Value) -> Result<ToolCallResult, String> {
    let from_x = required_f64(args, "from_x")?;
    let from_y = required_f64(args, "from_y")?;
    let to_x = required_f64(args, "to_x")?;
    let to_y = required_f64(args, "to_y")?;
    let duration = args.get("duration").and_then(Value::as_f64).unwrap_or(0.5);
    session_request(
        base,
        Method::POST,
        "/wda/dragfromtoforduration",
        Some(json!({
            "fromX": from_x,
            "fromY": from_y,
            "toX": to_x,
            "toY": to_y,
            "duration": duration,
        })),
    )
    .await?;
    Ok(ToolCallResult::text(format!(
        "Swiped ({from_x}, {from_y}) -> ({to_x}, {to_y}) over {duration}s"
    )))
}

async fn handle_open_url(base: &str, args: &Value) -> Result<ToolCallResult, String> {
    let url = required_str(args, "url")?;
    session_request(base, Method::POST, "/url", Some(json!({ "url": url }))).await?;
    Ok(ToolCallResult::text(format!("Opened {url}")))
}

fn station_url() -> Option<String> {
    std::env::var(WDA_URL_ENV)
        .ok()
        .map(|value| value.trim().trim_end_matches('/').to_string())
        .filter(|value| !value.is_empty())
}

fn http() -> &'static reqwest::Client {
    HTTP.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .expect("reqwest client")
    })
}

fn session_cache() -> &'static Mutex<Option<String>> {
    SESSION.get_or_init(|| Mutex::new(None))
}

/// Run a session-scoped WDA request, creating a session on first use and
/// retrying once with a fresh session if the cached one has gone stale.
async fn session_request(
    base: &str,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> Result<Value, String> {
    let session_id = ensure_session(base).await?;
    let url = format!("{base}/session/{session_id}{path}");
    match wda_request(method.clone(), &url, body.clone()).await {
        Ok(payload) => Ok(payload),
        Err(_) => {
            session_cache().lock().await.take();
            let session_id = ensure_session(base).await?;
            let url = format!("{base}/session/{session_id}{path}");
            wda_request(method, &url, body).await
        }
    }
}

async fn ensure_session(base: &str) -> Result<String, String> {
    let mut cached = session_cache().lock().await;
    if let Some(session_id) = cached.as_ref() {
        return Ok(session_id.clone());
    }

    let status = wda_request(Method::GET, &format!("{base}/status"), None).await?;
    let session_id = match status.get("sessionId").and_then(Value::as_str) {
        Some(session_id) => session_id.to_string(),
        None => {
            let created = wda_request(
                Method::POST,
                &format!("{base}/session"),
                Some(json!({ "capabilities": {} })),
            )
            .await?;
            created
                .get("sessionId")
                .or_else(|| created.pointer("/value/sessionId"))
                .and_then(Value::as_str)
                .ok_or_else(|| "WebDriverAgent session response missing sessionId".to_string())?
                .to_string()
        }
    };

    *cached = Some(session_id.clone());
    Ok(session_id)
}

async fn wda_request(method: Method, url: &str, body: Option<Value>) -> Result<Value, String> {
    let mut request = http().request(method, url);
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request
        .send()
        .await
        .map_err(|error| format!("Phone station unreachable at {url}: {error}"))?;
    let status = response.status();
    let payload: Value = response
        .json()
        .await
        .map_err(|error| format!("Invalid WebDriverAgent response from {url}: {error}"))?;
    if !status.is_success() {
        let message = payload
            .pointer("/value/message")
            .or_else(|| payload.pointer("/value/error"))
            .and_then(Value::as_str)
            .unwrap_or("unknown error");
        return Err(format!("WebDriverAgent error ({status}): {message}"));
    }
    Ok(payload)
}

fn required_f64(args: &Value, key: &str) -> Result<f64, String> {
    args.get(key)
        .and_then(Value::as_f64)
        .ok_or_else(|| format!("Missing required numeric argument '{key}'"))
}

fn required_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("Missing required string argument '{key}'"))
}

fn annotations(read_only: bool) -> Value {
    json!({
        "readOnlyHint": read_only,
        "destructiveHint": false,
        "idempotentHint": read_only,
        "openWorldHint": true
    })
}
