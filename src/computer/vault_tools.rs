use super::*;

pub fn all_tools() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            name: "vault_autofill".to_string(),
            title: Some("1Password for Agents / Keychain Native Autofill".to_string()),
            description: "Autofill a sign-in form using the native 1Password Desktop SDK (`libop_sdk_ipc_client.dylib` DesktopAuth IPC) or macOS Security.framework Keychain directly into accessibility fields without exposing the password or TOTP code to the agent context.".to_string(),
            annotations: json!({
                "readOnlyHint": false,
                "destructiveHint": false,
                "idempotentHint": false,
                "openWorldHint": true
            }),
            input_schema: json!({
                "type": "object",
                "required": ["service", "password_element_token"],
                "properties": {
                    "service": {
                        "type": "string",
                        "description": "Domain, vault item title, or `op://vault/item/field` secret reference (e.g. 'spotify.com')."
                    },
                    "account": {
                        "type": "string",
                        "description": "Optional username/email or 1Password account name."
                    },
                    "onepassword_account": {
                        "type": "string",
                        "description": "Optional 1Password Desktop App account name for DesktopAuth IPC."
                    },
                    "vault": {
                        "type": "string",
                        "description": "Optional 1Password vault name or ID."
                    },
                    "pid": {
                        "type": "integer",
                        "description": "Target application PID."
                    },
                    "window_id": {
                        "type": "integer",
                        "description": "Target window ID."
                    },
                    "username_element_token": {
                        "type": "string",
                        "description": "Optional accessibility element token for the username/email input."
                    },
                    "password_element_token": {
                        "type": "string",
                        "description": "Accessibility element token for the password input."
                    },
                    "totp_element_token": {
                        "type": "string",
                        "description": "Optional accessibility element token for the 2FA/TOTP input."
                    }
                }
            }),
            output_schema: None,
        },
        ToolDefinition {
            name: "vault_generate_and_fill".to_string(),
            title: Some("Zero-Knowledge 1Password SDK / Keychain Password Generator & Autofill".to_string()),
            description: "Generate a high-entropy password in Rust, persist it natively via the 1Password Desktop SDK (`ItemsCreate` over `libop_sdk_ipc_client.dylib`) and/or macOS `Security.framework`, and autofill the sign-up password field directly without exposing the password to the agent context.".to_string(),
            annotations: json!({
                "readOnlyHint": false,
                "destructiveHint": false,
                "idempotentHint": false,
                "openWorldHint": true
            }),
            input_schema: json!({
                "type": "object",
                "required": ["service", "account", "password_element_token"],
                "properties": {
                    "service": {
                        "type": "string",
                        "description": "Domain or service name (e.g. 'spotify.com')."
                    },
                    "account": {
                        "type": "string",
                        "description": "Account username or email (e.g. 'team@theproxycompany.com')."
                    },
                    "onepassword_account": {
                        "type": "string",
                        "description": "Optional 1Password Desktop App account name for DesktopAuth IPC."
                    },
                    "vault": {
                        "type": "string",
                        "description": "Optional 1Password vault name or ID."
                    },
                    "pid": {
                        "type": "integer",
                        "description": "Target application PID."
                    },
                    "window_id": {
                        "type": "integer",
                        "description": "Target window ID."
                    },
                    "password_element_token": {
                        "type": "string",
                        "description": "Accessibility element token for the password input."
                    },
                    "confirm_password_element_token": {
                        "type": "string",
                        "description": "Optional accessibility element token for the confirm-password input."
                    }
                }
            }),
            output_schema: None,
        },
    ]
}
