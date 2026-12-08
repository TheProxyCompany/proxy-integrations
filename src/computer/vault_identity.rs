use serde_json::{json, Value};

use crate::computer::toolbox;

#[derive(Clone, Default)]
pub(super) struct BoundIdentity {
    pub(super) session: Option<String>,
    pub(super) session_id: Option<String>,
    pub(super) transport_session_id: Option<String>,
    pub(super) input_origin: Option<String>,
}

impl BoundIdentity {
    pub(super) fn from_adapter_args(args: &Value) -> Self {
        let session_id = args
            .get("_session_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let transport_session_id = args
            .get("_transport_session_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let input_origin = args
            .get("_input_origin")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let session = if session_id.is_some() {
            args.get("session")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        } else {
            None
        };
        Self {
            session,
            session_id,
            transport_session_id,
            input_origin,
        }
    }
}

pub(super) async fn fill_element(
    pid: Option<i64>,
    window_id: Option<i64>,
    identity: &BoundIdentity,
    element_token: &str,
    value: &str,
) -> Result<(), String> {
    let mut payload = json!({
        "element_token": element_token,
        "value": value,
    });
    if let Some(obj) = payload.as_object_mut() {
        if let Some(p) = pid {
            obj.insert("pid".into(), json!(p));
        }
        if let Some(w) = window_id {
            obj.insert("window_id".into(), json!(w));
        }
        if let Some(ref s) = identity.session {
            obj.insert("session".into(), json!(s));
        }
        if let Some(ref sid) = identity.session_id {
            obj.insert("_session_id".into(), json!(sid));
        }
        if let Some(ref tid) = identity.transport_session_id {
            obj.insert("_transport_session_id".into(), json!(tid));
        }
        obj.insert(
            "_input_origin".into(),
            json!(identity.input_origin.as_deref().unwrap_or("agent")),
        );
    }
    let res = toolbox::invoke_native_tool("set_value", payload).await;
    if res.is_error == Some(true) {
        Err("Failed to set value on target accessibility element".into())
    } else {
        Ok(())
    }
}

pub fn generate_strong_password() -> String {
    const UPPER: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ";
    const LOWER: &[u8] = b"abcdefghijkmnopqrstuvwxyz";
    const DIGITS: &[u8] = b"23456789";
    const SYMBOLS: &[u8] = b"!@#$%^&*-_";
    const ALL: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789!@#$%^&*-_";

    let mut entropy = [0u8; 48];
    entropy[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    entropy[16..32].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    entropy[32..48].copy_from_slice(uuid::Uuid::new_v4().as_bytes());

    let mut chars = Vec::with_capacity(24);
    chars.push(UPPER[usize::from(entropy[0]) % UPPER.len()] as char);
    chars.push(LOWER[usize::from(entropy[1]) % LOWER.len()] as char);
    chars.push(DIGITS[usize::from(entropy[2]) % DIGITS.len()] as char);
    chars.push(SYMBOLS[usize::from(entropy[3]) % SYMBOLS.len()] as char);
    for &b in &entropy[4..24] {
        chars.push(ALL[usize::from(b) % ALL.len()] as char);
    }
    for (k, i) in (1..chars.len()).rev().enumerate() {
        let j = usize::from(entropy[24 + k]) % (i + 1);
        chars.swap(i, j);
    }
    chars.into_iter().collect()
}
