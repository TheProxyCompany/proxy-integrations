//! Swift bridge callback system.
//!
//! Provides a generic JSON RPC-style bridge from Rust (Grand Central) to Swift.

use std::ffi::{c_char, c_void, CStr, CString};
use std::sync::Mutex;

use serde_json::Value;

use crate::IntegrationError;

/// Callback function type that Swift registers.
///
/// Parameters:
/// - `command`: operation name (e.g., "keychain.get")
/// - `payload`: JSON string payload
///
/// Returns:
/// - Heap-allocated C string containing JSON result
/// - Caller (Rust) must free with `free_bridge_result`
pub type SwiftBridgeCallback =
    extern "C" fn(command: *const c_char, payload: *const c_char) -> *mut c_char;

/// Global bridge callback storage.
static SWIFT_BRIDGE_CALLBACK: Mutex<Option<SwiftBridgeCallback>> = Mutex::new(None);

/// Register the Swift bridge callback.
pub fn register_swift_bridge(callback: SwiftBridgeCallback) {
    if let Ok(mut guard) = SWIFT_BRIDGE_CALLBACK.lock() {
        *guard = Some(callback);
        tracing::info!("Swift bridge callback registered");
    } else {
        tracing::warn!("Failed to register Swift bridge callback: lock poisoned");
    }
}

/// Whether the Swift app has registered its bridge.
pub fn swift_bridge_registered() -> bool {
    SWIFT_BRIDGE_CALLBACK
        .lock()
        .is_ok_and(|callback| callback.is_some())
}

/// Free a bridge result C string allocated by Swift.
///
/// # Safety
/// `ptr` must be a valid pointer allocated by Swift via `strdup`/`malloc`.
pub unsafe fn free_bridge_result(ptr: *mut c_char) {
    if !ptr.is_null() {
        libc::free(ptr as *mut c_void);
    }
}

/// Call the registered Swift bridge callback synchronously.
pub fn call_swift(command: &str, payload: &Value) -> Result<Value, IntegrationError> {
    let callback = {
        let guard = SWIFT_BRIDGE_CALLBACK
            .lock()
            .map_err(|_| IntegrationError::DatabaseLock)?;
        guard.as_ref().copied().ok_or_else(|| {
            IntegrationError::Other("Swift bridge callback not registered".to_string())
        })?
    };

    let command_c = CString::new(command)
        .map_err(|e| IntegrationError::InvalidArgument(format!("Invalid command string: {}", e)))?;
    let payload_json = serde_json::to_string(payload)?;
    let payload_c = CString::new(payload_json).map_err(|e| {
        IntegrationError::InvalidArgument(format!("Invalid payload JSON string: {}", e))
    })?;

    let result_ptr = callback(command_c.as_ptr(), payload_c.as_ptr());
    if result_ptr.is_null() {
        return Err(IntegrationError::Other(
            "Swift bridge callback returned null".to_string(),
        ));
    }

    let result_str = unsafe {
        let c_str = CStr::from_ptr(result_ptr);
        match c_str.to_str() {
            Ok(value) => value.to_string(),
            Err(e) => {
                free_bridge_result(result_ptr);
                return Err(IntegrationError::Other(format!(
                    "Swift bridge callback returned invalid UTF-8: {}",
                    e
                )));
            }
        }
    };

    unsafe {
        free_bridge_result(result_ptr);
    }

    let parsed: Value = serde_json::from_str(&result_str).map_err(|e| {
        IntegrationError::Other(format!(
            "Swift bridge callback returned invalid JSON: {}",
            e
        ))
    })?;

    if let Some(error_message) = parsed.get("error").and_then(Value::as_str) {
        let is_error_envelope = parsed
            .as_object()
            .map(|object| object.len() == 1)
            .unwrap_or(false);
        if is_error_envelope {
            return Err(IntegrationError::Other(format!(
                "Swift bridge command '{}' failed: {}",
                command, error_message
            )));
        }
    }

    Ok(parsed)
}

/// Call the Swift bridge callback from async contexts without blocking Tokio workers.
pub async fn call_swift_async(command: &str, payload: &Value) -> Result<Value, IntegrationError> {
    let command = command.to_string();
    let payload = payload.clone();

    tokio::task::spawn_blocking(move || call_swift(&command, &payload))
        .await
        .map_err(|e| IntegrationError::Other(format!("Swift bridge task join error: {}", e)))?
}
