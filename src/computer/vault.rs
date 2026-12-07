//! Zero-knowledge 1Password for Agents (`libop_sdk_ipc_client` Desktop SDK IPC +
//! `brokered-credentials` Agentic Autofill OAuth) & native macOS `Security.framework` Keychain
//! credential autofill for Computer Use.
//!
//! No CLI subprocesses (`op` or `security`) are spawned:
//! - 1Password Desktop App integration links directly against `1Password.app`'s bundled
//!   `libop_sdk_ipc_client.dylib` (`op_sdk_ipc_send_message` / `op_sdk_ipc_free_response`) using
//!   the official 1Password SDK `DesktopAuth` IPC protocol (`init_client`, `SecretsResolve`,
//!   `VaultsList`, `ItemsList`, `ItemsGet`, `ItemsCreate`, `release_client`).
//! - 1Password Agentic Autofill Brokered Credentials OAuth client exchanges/refreshes tokens at
//!   `https://api.1password.com/v1/oauth/token` (`brokered-credentials:request-access` and
//!   `brokered-credentials:read`) and builds v2 `createAccessRequest` payloads.
//! - macOS Keychain fallback calls `Security.framework` directly via `security_framework`.

use std::ffi::CString;
use std::path::PathBuf;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::ToolCallResultExt as _;
use proxy_node_server::mcp_protocol::{ToolCallResult, ToolContent, ToolDefinition};

pub const BROKERED_CREDENTIALS_SCOPES: &str =
    "brokered-credentials:request-access brokered-credentials:read";

#[path = "vault_identity.rs"]
mod identity;
pub use identity::generate_strong_password;
use identity::{fill_element, BoundIdentity};

#[path = "vault_tools.rs"]
mod tools;
pub use tools::all_tools;

pub fn is_vault_tool(name: &str) -> bool {
    matches!(name, "vault_autofill" | "vault_generate_and_fill")
}

pub async fn handle_vault_tool_call(name: &str, args: Value) -> ToolCallResult {
    match name {
        "vault_autofill" => handle_vault_autofill(args).await,
        "vault_generate_and_fill" => handle_vault_generate_and_fill(args).await,
        _ => ToolCallResult::error(format!("Unknown vault tool: {name}")),
    }
}

pub struct ResolvedCredential {
    pub source: &'static str,
    pub username: Option<String>,
    pub password: String,
    pub totp: Option<String>,
}

// ============================================================================
// 1. Native 1Password Desktop SDK IPC (`libop_sdk_ipc_client.dylib`)
// ============================================================================

#[cfg(unix)]
type OpSendMessageFn = unsafe extern "C" fn(
    msg_ptr: *const u8,
    msg_len: usize,
    out_buf: *mut *mut u8,
    out_len: *mut usize,
    out_cap: *mut usize,
) -> i32;

#[cfg(unix)]
type OpFreeResponseFn = unsafe extern "C" fn(out_buf: *mut u8, out_len: usize, out_cap: usize);

pub fn find_1password_sdk_ipc_lib() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    #[cfg(target_os = "macos")]
    {
        candidates.push(PathBuf::from(
            "/Applications/1Password.app/Contents/Frameworks/libop_sdk_ipc_client.dylib",
        ));
        if let Some(home) = dirs::home_dir() {
            candidates.push(
                home.join(
                    "Applications/1Password.app/Contents/Frameworks/libop_sdk_ipc_client.dylib",
                ),
            );
        }
    }
    #[cfg(target_os = "linux")]
    {
        candidates.push(PathBuf::from("/usr/bin/1password/libop_sdk_ipc_client.so"));
        candidates.push(PathBuf::from("/opt/1Password/libop_sdk_ipc_client.so"));
        candidates.push(PathBuf::from("/snap/bin/1password/libop_sdk_ipc_client.so"));
    }
    candidates.into_iter().find(|p| p.is_file())
}

#[cfg(unix)]
pub struct OnePasswordDesktopSdk {
    handle: *mut libc::c_void,
    send_message: OpSendMessageFn,
    free_response: OpFreeResponseFn,
    account_name: String,
    client_id: Option<i64>,
}

#[cfg(unix)]
unsafe impl Send for OnePasswordDesktopSdk {}

#[cfg(unix)]
impl OnePasswordDesktopSdk {
    pub fn connect(account_name: &str) -> Result<Self, String> {
        let lib_path = find_1password_sdk_ipc_lib().ok_or_else(|| {
            "1Password desktop application (`libop_sdk_ipc_client`) not found".to_string()
        })?;
        let c_path = CString::new(lib_path.to_string_lossy().as_bytes())
            .map_err(|e| format!("Invalid library path: {e}"))?;
        let send_sym = CString::new("op_sdk_ipc_send_message").unwrap();
        let free_sym = CString::new("op_sdk_ipc_free_response").unwrap();

        unsafe {
            let handle = libc::dlopen(c_path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
            if handle.is_null() {
                return Err("dlopen failed on libop_sdk_ipc_client".into());
            }
            let send_ptr = libc::dlsym(handle, send_sym.as_ptr());
            let free_ptr = libc::dlsym(handle, free_sym.as_ptr());
            if send_ptr.is_null() || free_ptr.is_null() {
                libc::dlclose(handle);
                return Err("Missing op_sdk_ipc symbols in libop_sdk_ipc_client".into());
            }
            let send_message: OpSendMessageFn = std::mem::transmute(send_ptr);
            let free_response: OpFreeResponseFn = std::mem::transmute(free_ptr);

            let mut sdk = Self {
                handle,
                send_message,
                free_response,
                account_name: account_name.to_owned(),
                client_id: None,
            };
            let config = json!({
                "programmingLanguage": "Rust",
                "sdkVersion": "0.4.1",
                "integrationName": "The Proxy Company",
                "integrationVersion": env!("CARGO_PKG_VERSION"),
                "requestLibraryName": "reqwest",
                "requestLibraryVersion": "0.12.28",
                "os": std::env::consts::OS,
                "osVersion": "0.0.0",
                "architecture": std::env::consts::ARCH,
            });
            let resp = sdk.call_shared_library(&config.to_string(), "init_client")?;
            let cid: i64 = serde_json::from_str(&resp)
                .map_err(|e| format!("Invalid init_client response: {e}"))?;
            sdk.client_id = Some(cid);
            Ok(sdk)
        }
    }

    fn call_shared_library(&self, payload: &str, operation_kind: &str) -> Result<String, String> {
        let encoded_payload = BASE64.encode(payload.as_bytes());
        let envelope = json!({
            "kind": operation_kind,
            "account_name": self.account_name,
            "payload": encoded_payload,
        });
        let msg_bytes = serde_json::to_vec(&envelope).map_err(|e| e.to_string())?;
        let mut out_buf: *mut u8 = std::ptr::null_mut();
        let mut out_len: usize = 0;
        let mut out_cap: usize = 0;

        let ret = unsafe {
            (self.send_message)(
                msg_bytes.as_ptr(),
                msg_bytes.len(),
                &mut out_buf,
                &mut out_len,
                &mut out_cap,
            )
        };
        if ret != 0 {
            return Err(format!(
                "1Password Desktop SDK IPC returned error code {ret}"
            ));
        }
        if out_buf.is_null() {
            return Err("1Password Desktop SDK IPC returned null buffer".into());
        }
        let raw_bytes = unsafe { std::slice::from_raw_parts(out_buf, out_len).to_vec() };
        unsafe {
            (self.free_response)(out_buf, out_len, out_cap);
        }
        let parsed: Value =
            serde_json::from_slice(&raw_bytes).map_err(|e| format!("Invalid IPC JSON: {e}"))?;
        let payload_bytes: Vec<u8> = parsed
            .get("payload")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_u64().map(|b| b as u8))
                    .collect()
            })
            .unwrap_or_default();
        let payload_str = String::from_utf8(payload_bytes).map_err(|e| e.to_string())?;
        if parsed.get("success").and_then(Value::as_bool) != Some(true) {
            return Err(payload_str);
        }
        Ok(payload_str)
    }

    pub fn invoke(&self, method_name: &str, parameters: Value) -> Result<Value, String> {
        let cid = self
            .client_id
            .ok_or_else(|| "Client not initialized".to_string())?;
        let invoke_payload = json!({
            "invocation": {
                "clientId": cid,
                "parameters": {
                    "name": method_name,
                    "parameters": parameters,
                }
            }
        });
        let resp_str = self.call_shared_library(&invoke_payload.to_string(), "invoke")?;
        if resp_str.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&resp_str).map_err(|e| format!("Invalid invoke JSON: {e}"))
    }

    pub fn resolve_secret(&self, secret_reference: &str) -> Result<String, String> {
        let val = self.invoke(
            "SecretsResolve",
            json!({ "secret_reference": secret_reference }),
        )?;
        val.as_str()
            .map(str::to_owned)
            .ok_or_else(|| "SecretsResolve did not return string".into())
    }

    pub fn lookup_login(
        &self,
        service: &str,
        account: Option<&str>,
        vault_filter: Option<&str>,
    ) -> Option<ResolvedCredential> {
        if service.starts_with("op://") {
            let password = self.resolve_secret(service).ok()?;
            return Some(ResolvedCredential {
                source: "1Password Desktop SDK",
                username: account.map(str::to_owned),
                password,
                totp: None,
            });
        }

        let vaults = self
            .invoke("VaultsList", json!({ "params": null }))
            .ok()?
            .as_array()?
            .clone();
        let service_lc = service.to_ascii_lowercase();

        for v in vaults {
            let vault_id = v.get("id").and_then(Value::as_str)?;
            let vault_title = v.get("title").and_then(Value::as_str).unwrap_or_default();
            if let Some(vf) = vault_filter {
                if !vault_id.eq_ignore_ascii_case(vf) && !vault_title.eq_ignore_ascii_case(vf) {
                    continue;
                }
            }
            let items = self
                .invoke(
                    "ItemsList",
                    json!({
                        "vault_id": vault_id,
                        "filters": [{ "type": "ByState", "content": { "active": true, "archived": false } }]
                    }),
                )
                .ok()
                .and_then(|val| val.as_array().cloned())
                .unwrap_or_default();

            for overview in items {
                let item_id = match overview.get("id").and_then(Value::as_str) {
                    Some(id) => id,
                    None => continue,
                };
                let title = overview
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                let website_match = overview
                    .get("websites")
                    .and_then(Value::as_array)
                    .map(|ws| {
                        ws.iter().any(|w| {
                            w.get("url")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_ascii_lowercase()
                                .contains(&service_lc)
                        })
                    })
                    .unwrap_or(false);
                if !title.contains(&service_lc) && !website_match {
                    continue;
                }
                let Ok(item) = self.invoke(
                    "ItemsGet",
                    json!({ "vault_id": vault_id, "item_id": item_id }),
                ) else {
                    continue;
                };
                let Some(fields) = item.get("fields").and_then(Value::as_array) else {
                    continue;
                };
                let mut username = None;
                let mut password = None;
                let mut totp = None;
                for f in fields {
                    let fid = f.get("id").and_then(Value::as_str).unwrap_or_default();
                    let ftitle = f.get("title").and_then(Value::as_str).unwrap_or_default();
                    let ftype = f
                        .get("fieldType")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let fval = f.get("value").and_then(Value::as_str).unwrap_or_default();
                    if ftype.eq_ignore_ascii_case("Concealed")
                        || fid.eq_ignore_ascii_case("password")
                        || ftitle.eq_ignore_ascii_case("password")
                    {
                        if !fval.is_empty() {
                            password = Some(fval.to_owned());
                        }
                    } else if fid.eq_ignore_ascii_case("username")
                        || ftitle.eq_ignore_ascii_case("username")
                        || ftype.eq_ignore_ascii_case("Email")
                    {
                        if !fval.is_empty() {
                            username = Some(fval.to_owned());
                        }
                    } else if ftype.eq_ignore_ascii_case("Totp") {
                        if let Some(code) = f
                            .get("details")
                            .and_then(|d| d.get("content"))
                            .and_then(|c| c.get("code"))
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            totp = Some(code.to_owned());
                        }
                    }
                }
                if let Some(acc_filter) = account {
                    if let Some(ref u) = username {
                        if !u.eq_ignore_ascii_case(acc_filter) {
                            continue;
                        }
                    }
                }
                if let Some(pw) = password {
                    return Some(ResolvedCredential {
                        source: "1Password Desktop SDK",
                        username: username.or_else(|| account.map(str::to_owned)),
                        password: pw,
                        totp,
                    });
                }
            }
        }
        None
    }

    pub fn create_login(
        &self,
        service: &str,
        account: &str,
        vault_filter: Option<&str>,
        password: &str,
    ) -> Result<String, String> {
        let vaults = self
            .invoke("VaultsList", json!({ "params": null }))?
            .as_array()
            .cloned()
            .ok_or_else(|| "VaultsList returned non-array".to_string())?;
        let target_vault_id = vaults
            .iter()
            .find(|v| {
                if let Some(vf) = vault_filter {
                    let id = v.get("id").and_then(Value::as_str).unwrap_or_default();
                    let title = v.get("title").and_then(Value::as_str).unwrap_or_default();
                    id.eq_ignore_ascii_case(vf) || title.eq_ignore_ascii_case(vf)
                } else {
                    true
                }
            })
            .and_then(|v| v.get("id").and_then(Value::as_str))
            .ok_or_else(|| "No accessible 1Password vault found".to_string())?;

        let website_url = if service.starts_with("http://") || service.starts_with("https://") {
            service.to_owned()
        } else {
            format!("https://{service}")
        };
        let params = json!({
            "category": "Login",
            "vaultId": target_vault_id,
            "title": service,
            "websites": [{
                "url": website_url,
                "label": "website",
                "autofillBehavior": "AnywhereOnWebsite"
            }],
            "fields": [
                {
                    "id": "username",
                    "title": "username",
                    "fieldType": "Text",
                    "value": account
                },
                {
                    "id": "password",
                    "title": "password",
                    "fieldType": "Concealed",
                    "value": password
                }
            ]
        });
        let created = self.invoke("ItemsCreate", json!({ "params": params }))?;
        Ok(created
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("created")
            .to_owned())
    }
}

#[cfg(unix)]
impl Drop for OnePasswordDesktopSdk {
    fn drop(&mut self) {
        if let Some(cid) = self.client_id.take() {
            let _ = self.call_shared_library(&cid.to_string(), "release_client");
        }
        if !self.handle.is_null() {
            unsafe {
                libc::dlclose(self.handle);
            }
        }
    }
}

// ============================================================================
// 2. 1Password Agentic Autofill Brokered Credentials OAuth & Request Protocol
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrokeredTokenResponse {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_in: Option<u64>,
    pub token_type: Option<String>,
}

pub struct OnePasswordBrokeredOAuth {
    pub base_url: String,
    pub client_id: String,
    pub client_secret: String,
}

impl OnePasswordBrokeredOAuth {
    pub fn new(
        base_url: impl Into<String>,
        client_id: impl Into<String>,
        client_secret: impl Into<String>,
    ) -> Self {
        Self {
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            client_id: client_id.into(),
            client_secret: client_secret.into(),
        }
    }

    pub async fn exchange_code(
        &self,
        code: &str,
        redirect_uri: &str,
        code_verifier: &str,
    ) -> Result<BrokeredTokenResponse, String> {
        let client = reqwest::Client::new();
        let resp = client
            .post(format!("{}/v1/oauth/token", self.base_url))
            .basic_auth(&self.client_id, Some(&self.client_secret))
            .header("User-Agent", "TheProxyCompany/2026.11.2")
            .form(&[
                ("grant_type", "authorization_code"),
                ("code", code),
                ("redirect_uri", redirect_uri),
                ("code_verifier", code_verifier),
            ])
            .send()
            .await
            .map_err(|e| format!("1Password OAuth token exchange failed: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("1Password OAuth returned HTTP {}", resp.status()));
        }
        resp.json::<BrokeredTokenResponse>()
            .await
            .map_err(|e| format!("Invalid 1Password OAuth response: {e}"))
    }

    pub async fn refresh_token(
        &self,
        refresh_token: &str,
    ) -> Result<BrokeredTokenResponse, String> {
        let client = reqwest::Client::new();
        let resp = client
            .post(format!("{}/v1/oauth/token", self.base_url))
            .basic_auth(&self.client_id, Some(&self.client_secret))
            .header("User-Agent", "TheProxyCompany/2026.11.2")
            .form(&[
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh_token),
                ("scope", BROKERED_CREDENTIALS_SCOPES),
            ])
            .send()
            .await
            .map_err(|e| format!("1Password OAuth refresh failed: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!(
                "1Password OAuth refresh returned HTTP {}",
                resp.status()
            ));
        }
        resp.json::<BrokeredTokenResponse>()
            .await
            .map_err(|e| format!("Invalid 1Password OAuth refresh response: {e}"))
    }

    pub fn build_access_request(goal: &str, website: &str, reason: &str) -> Value {
        json!({
            "requests": {
                "version": 2,
                "goal": goal,
                "entries": [
                    {
                        "type": "login",
                        "parameters": { "website": website },
                        "reason": reason
                    }
                ]
            }
        })
    }
}

// ============================================================================
// 3. Native macOS `Security.framework` Keychain Fallback (No CLI Subprocess)
// ============================================================================

#[cfg(target_os = "macos")]
fn lookup_macos_keychain(service: &str, account: Option<&str>) -> Option<ResolvedCredential> {
    let acc = account.unwrap_or_default();
    let bytes = security_framework::passwords::get_generic_password(service, acc).ok()?;
    let password = String::from_utf8(bytes).ok()?.trim().to_owned();
    if password.is_empty() {
        return None;
    }
    Some(ResolvedCredential {
        source: "macOS Security.framework Keychain",
        username: account.map(str::to_owned),
        password,
        totp: None,
    })
}

#[cfg(not(target_os = "macos"))]
fn lookup_macos_keychain(_service: &str, _account: Option<&str>) -> Option<ResolvedCredential> {
    None
}

#[cfg(target_os = "macos")]
fn store_macos_keychain(service: &str, account: &str, password: &str) -> bool {
    security_framework::passwords::set_generic_password(service, account, password.as_bytes())
        .is_ok()
}

#[cfg(not(target_os = "macos"))]
fn store_macos_keychain(_service: &str, _account: &str, _password: &str) -> bool {
    false
}

fn lookup_1password_native(
    service: &str,
    account: Option<&str>,
    onepassword_account: Option<&str>,
    vault: Option<&str>,
) -> Option<ResolvedCredential> {
    #[cfg(unix)]
    {
        let acct_candidates: Vec<String> = onepassword_account
            .map(|s| vec![s.to_owned()])
            .or_else(|| std::env::var("OP_ACCOUNT").ok().map(|s| vec![s]))
            .unwrap_or_else(|| {
                vec![
                    "The Proxy Company".to_owned(),
                    "my.1password.com".to_owned(),
                ]
            });
        for acct in acct_candidates {
            if let Ok(sdk) = OnePasswordDesktopSdk::connect(&acct) {
                if let Some(cred) = sdk.lookup_login(service, account, vault) {
                    return Some(cred);
                }
            }
        }
    }
    None
}

async fn handle_vault_autofill(args: Value) -> ToolCallResult {
    let identity = BoundIdentity::from_adapter_args(&args);
    let Some(service) = args
        .get("service")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ToolCallResult::error("vault_autofill requires a non-empty 'service'");
    };
    let Some(password_token) = args
        .get("password_element_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ToolCallResult::error(
            "vault_autofill requires a non-empty 'password_element_token'",
        );
    };
    let account = args
        .get("account")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let op_account = args
        .get("onepassword_account")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let vault = args
        .get("vault")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let pid = args.get("pid").and_then(Value::as_i64);
    let window_id = args.get("window_id").and_then(Value::as_i64);
    let username_token = args
        .get("username_element_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let totp_token = args
        .get("totp_element_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let svc = service.to_owned();
    let acc = account.map(str::to_owned);
    let op_acc = op_account.map(str::to_owned);
    let vlt = vault.map(str::to_owned);
    let resolved = tokio::task::spawn_blocking(move || {
        lookup_1password_native(&svc, acc.as_deref(), op_acc.as_deref(), vlt.as_deref())
            .or_else(|| lookup_macos_keychain(&svc, acc.as_deref()))
    })
    .await
    .ok()
    .flatten();

    let Some(cred) = resolved else {
        return ToolCallResult::error(format!(
            "No credential found in 1Password Desktop SDK or macOS Keychain for service '{service}'"
        ));
    };

    let mut filled = Vec::new();
    if let (Some(u_tok), Some(u_val)) = (username_token, cred.username.as_deref()) {
        if let Err(err) = fill_element(pid, window_id, &identity, u_tok, u_val).await {
            return ToolCallResult::error(format!("Username autofill failed: {err}"));
        }
        filled.push("username");
    }
    if let Err(err) = fill_element(pid, window_id, &identity, password_token, &cred.password).await
    {
        return ToolCallResult::error(format!("Password autofill failed: {err}"));
    }
    filled.push("password");

    if let (Some(t_tok), Some(t_val)) = (totp_token, cred.totp.as_deref()) {
        if let Err(err) = fill_element(pid, window_id, &identity, t_tok, t_val).await {
            return ToolCallResult::error(format!("TOTP autofill failed: {err}"));
        }
        filled.push("totp");
    }

    ToolCallResult {
        content: vec![ToolContent::Text {
            text: format!(
                "Autofilled [{}] for '{}' from {} without exposing secret to agent context.",
                filled.join(", "),
                service,
                cred.source
            ),
        }],
        structured_content: Some(json!({
            "service": service,
            "account": cred.username,
            "source": cred.source,
            "filled_fields": filled,
            "zero_knowledge": true
        })),
        is_error: None,
    }
}

fn store_credential_native(
    service: &str,
    account: &str,
    onepassword_account: Option<&str>,
    vault: Option<&str>,
    password: &str,
) -> Vec<&'static str> {
    let mut stored = Vec::new();
    #[cfg(unix)]
    {
        let acct_candidates: Vec<String> = onepassword_account
            .map(|s| vec![s.to_owned()])
            .or_else(|| std::env::var("OP_ACCOUNT").ok().map(|s| vec![s]))
            .unwrap_or_else(|| {
                vec![
                    "The Proxy Company".to_owned(),
                    "my.1password.com".to_owned(),
                ]
            });
        for acct in acct_candidates {
            if let Ok(sdk) = OnePasswordDesktopSdk::connect(&acct) {
                if sdk.create_login(service, account, vault, password).is_ok() {
                    stored.push("1Password Desktop SDK");
                    break;
                }
            }
        }
    }
    if store_macos_keychain(service, account, password) {
        stored.push("macOS Security.framework Keychain");
    }
    stored
}

async fn handle_vault_generate_and_fill(args: Value) -> ToolCallResult {
    let identity = BoundIdentity::from_adapter_args(&args);
    let Some(service) = args
        .get("service")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ToolCallResult::error("vault_generate_and_fill requires a non-empty 'service'");
    };
    let Some(account) = args
        .get("account")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ToolCallResult::error("vault_generate_and_fill requires a non-empty 'account'");
    };
    let Some(password_token) = args
        .get("password_element_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ToolCallResult::error(
            "vault_generate_and_fill requires a non-empty 'password_element_token'",
        );
    };
    let confirm_token = args
        .get("confirm_password_element_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let op_account = args
        .get("onepassword_account")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let vault = args
        .get("vault")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let pid = args.get("pid").and_then(Value::as_i64);
    let window_id = args.get("window_id").and_then(Value::as_i64);

    let password = generate_strong_password();
    let svc = service.to_owned();
    let acc = account.to_owned();
    let op_acc = op_account.map(str::to_owned);
    let vlt = vault.map(str::to_owned);
    let pw_clone = password.clone();
    let stored = tokio::task::spawn_blocking(move || {
        store_credential_native(&svc, &acc, op_acc.as_deref(), vlt.as_deref(), &pw_clone)
    })
    .await
    .unwrap_or_default();

    if stored.is_empty() {
        return ToolCallResult::error(
            "Failed to store generated password in 1Password Desktop SDK or macOS Keychain",
        );
    }

    if let Err(err) = fill_element(pid, window_id, &identity, password_token, &password).await {
        return ToolCallResult::error(format!(
            "Stored credential in [{}], but password field autofill failed: {err}",
            stored.join(", ")
        ));
    }
    if let Some(c_tok) = confirm_token {
        if let Err(err) = fill_element(pid, window_id, &identity, c_tok, &password).await {
            return ToolCallResult::error(format!(
                "Stored credential in [{}], but confirm-password autofill failed: {err}",
                stored.join(", ")
            ));
        }
    }

    ToolCallResult {
        content: vec![ToolContent::Text {
            text: format!(
                "Generated and stored credential for '{account}' on '{service}' in [{}] and autofilled password field without exposing secret to agent context.",
                stored.join(", ")
            ),
        }],
        structured_content: Some(json!({
            "service": service,
            "account": account,
            "stored_in": stored,
            "zero_knowledge": true
        })),
        is_error: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strong_password_meets_complexity_requirements() {
        let pw = generate_strong_password();
        assert_eq!(pw.len(), 24);
        assert!(pw.chars().any(|c| c.is_ascii_uppercase()));
        assert!(pw.chars().any(|c| c.is_ascii_lowercase()));
        assert!(pw.chars().any(|c| c.is_ascii_digit()));
        assert!(pw.chars().any(|c| !c.is_ascii_alphanumeric()));
    }

    #[test]
    fn brokered_access_request_matches_v2_agentic_autofill_contract() {
        let req = OnePasswordBrokeredOAuth::build_access_request(
            "Sign in to Spotify",
            "https://accounts.spotify.com/en/login",
            "Authenticate The Proxy Company account",
        );
        assert_eq!(req["requests"]["version"], 2);
        assert_eq!(req["requests"]["entries"][0]["type"], "login");
        assert_eq!(
            req["requests"]["entries"][0]["parameters"]["website"],
            "https://accounts.spotify.com/en/login"
        );
    }
}
