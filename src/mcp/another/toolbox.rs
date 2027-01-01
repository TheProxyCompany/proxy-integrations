//! Tool definitions and dispatch for the first-class Another.app MCP surface.

use crate::ToolCallResultExt as _;
use serde_json::{json, Map, Value};

use proxy_node_server::mcp_protocol::{ToolCallRequest, ToolCallResult, ToolDefinition};

use super::client::AnotherClient;

fn branch_schema_properties() -> Map<String, Value> {
    let mut props = Map::new();
    props.insert(
        "title".to_string(),
        json!({
            "type": "string",
            "description": "Short, clean human-readable option title (no model names or AI chrome)."
        }),
    );
    props.insert(
        "slot".to_string(),
        json!({
            "type": "string",
            "description": "Optional slot label (e.g. A, B, C, D). Auto-assigned when omitted."
        }),
    );
    props.insert(
        "badge".to_string(),
        json!({
            "type": "string",
            "description": "Optional short category badge."
        }),
    );
    props.insert(
        "summary".to_string(),
        json!({
            "type": "string",
            "description": "Optional brief summary of what changed."
        }),
    );
    props.insert(
        "design_notes".to_string(),
        json!({
            "type": "string",
            "description": "Optional rationale notes stored in disk metadata."
        }),
    );
    props.insert(
        "weight".to_string(),
        json!({
            "type": "number",
            "description": "Optional relative preference weight."
        }),
    );
    props.insert(
        "image_path".to_string(),
        json!({
            "type": "string",
            "description": "Absolute path to a local PNG/JPG/WebP image for this branch."
        }),
    );
    props.insert(
        "image_base64".to_string(),
        json!({
            "type": "string",
            "description": "Base64-encoded PNG/JPEG image bytes for this branch."
        }),
    );
    props.insert(
        "draft".to_string(),
        json!({
            "type": "string",
            "description": "Full revised markdown/text draft content for text boards."
        }),
    );
    props.insert(
        "text".to_string(),
        json!({
            "type": "string",
            "description": "Alias for draft text content."
        }),
    );
    props.insert(
        "document".to_string(),
        json!({
            "type": "object",
            "description": "Optional native AnotherDocument layer-tree JSON for Core Graphics rendering."
        }),
    );
    props
}

pub fn all_tools() -> Vec<ToolDefinition> {
    let branch_props = branch_schema_properties();
    let mut push_branch_props = branch_props.clone();
    push_branch_props.insert(
        "board_id".to_string(),
        json!({
            "type": "string",
            "description": "Target board ID. Defaults to the active board when omitted."
        }),
    );
    push_branch_props.insert(
        "step".to_string(),
        json!({
            "type": "integer",
            "description": "Target step 1..3. Defaults to the board's active step."
        }),
    );
    push_branch_props.insert(
        "parent_branch_id".to_string(),
        json!({
            "type": "string",
            "description": "Optional parent branch UUID."
        }),
    );
    push_branch_props.insert(
        "select".to_string(),
        json!({
            "type": "boolean",
            "description": "Select this branch for live preview immediately (default false)."
        }),
    );

    vec![
        ToolDefinition {
            name: "another_status".to_string(),
            title: Some("Another Status".to_string()),
            description: "Check whether Another.app is installed, running, and reachable on its local MCP endpoint.".to_string(),
            annotations: json!({
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            }),
            input_schema: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
            output_schema: None,
        },
        ToolDefinition {
            name: "another_open".to_string(),
            title: Some("Open Another".to_string()),
            description: "Launch or focus Another.app on macOS and wait until its local MCP server is ready.".to_string(),
            annotations: json!({
                "readOnlyHint": false,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            }),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "bring_to_front": {
                        "type": "boolean",
                        "description": "Activate and focus Another.app (default true)."
                    },
                    "wait_for_ready": {
                        "type": "boolean",
                        "description": "Wait for the local MCP server to respond to ping before returning (default true)."
                    },
                    "timeout_ms": {
                        "type": "integer",
                        "minimum": 500,
                        "maximum": 30000,
                        "description": "Maximum milliseconds to wait for Another.app to start (default 8000)."
                    }
                },
                "additionalProperties": false
            }),
            output_schema: None,
        },
        ToolDefinition {
            name: "another_list_boards".to_string(),
            title: Some("List Another Boards".to_string()),
            description: "List all boards in Another.app with modality, view mode, active step, selection status, and disk session paths.".to_string(),
            annotations: json!({
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            }),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "modality": {
                        "type": "string",
                        "enum": ["all", "ui", "icon", "draft"],
                        "description": "Optional modality filter (default all)."
                    },
                    "status": {
                        "type": "string",
                        "enum": ["all", "active", "locked"],
                        "description": "Optional status filter (default all)."
                    },
                    "query": {
                        "type": "string",
                        "description": "Optional case-insensitive substring filter matching board id, title, or goal."
                    }
                },
                "additionalProperties": false
            }),
            output_schema: None,
        },
        ToolDefinition {
            name: "another_create_board".to_string(),
            title: Some("Create Another Board".to_string()),
            description: "Create a new board in Another.app for a UI screen, icon/graphic, or markdown/text draft, launching Another.app automatically if it is not yet running.".to_string(),
            annotations: json!({
                "readOnlyHint": false,
                "destructiveHint": false,
                "idempotentHint": false,
                "openWorldHint": false
            }),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "title": {
                        "type": "string",
                        "description": "Clean human-readable board title."
                    },
                    "modality": {
                        "type": "string",
                        "enum": ["ui", "icon", "draft"],
                        "description": "Board modality: ui (default for images), icon (square/graphic), or draft (text/markdown)."
                    },
                    "mode": {
                        "type": "string",
                        "enum": ["gallery", "timeline"],
                        "description": "Initial view mode: gallery (window-shopping grid) or timeline (Side by Side / Split)."
                    },
                    "goal": {
                        "type": "string",
                        "description": "Optional design or editorial goal for the board."
                    },
                    "source_path": {
                        "type": "string",
                        "description": "Optional absolute file path to a local image or markdown/text file."
                    },
                    "image_path": {
                        "type": "string",
                        "description": "Optional absolute path to a local PNG/JPG/WebP image."
                    },
                    "image_base64": {
                        "type": "string",
                        "description": "Optional base64-encoded PNG/JPEG image."
                    },
                    "text": {
                        "type": "string",
                        "description": "Initial markdown or plain text content for draft boards."
                    },
                    "appearance": {
                        "type": "string",
                        "enum": ["dark", "light"],
                        "description": "Optional appearance override."
                    },
                    "focus_region": {
                        "type": "object",
                        "description": "Optional initial focal region in image pixels.",
                        "properties": {
                            "x": { "type": "number" },
                            "y": { "type": "number" },
                            "width": { "type": "number" },
                            "height": { "type": "number" }
                        },
                        "required": ["x", "y", "width", "height"]
                    },
                    "open_in_app": {
                        "type": "boolean",
                        "description": "Navigate Another.app to this board immediately (default true)."
                    },
                    "bring_to_front": {
                        "type": "boolean",
                        "description": "Activate and raise Another.app window (default false)."
                    },
                    "auto_launch": {
                        "type": "boolean",
                        "description": "Automatically launch Another.app if its local MCP server is not running yet (default true)."
                    }
                },
                "additionalProperties": false
            }),
            output_schema: None,
        },
        ToolDefinition {
            name: "another_get_state".to_string(),
            title: Some("Get Another Board State".to_string()),
            description: "Return full board metadata, view mode, active step/branch, selection state, focus region, and all disk-cached branches.".to_string(),
            annotations: json!({
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            }),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "board_id": {
                        "type": "string",
                        "description": "Board ID. Defaults to the currently open board in Another.app when omitted."
                    },
                    "include_documents": {
                        "type": "boolean",
                        "description": "Include full native layer-tree documents on each branch (default false)."
                    }
                },
                "additionalProperties": false
            }),
            output_schema: None,
        },
        ToolDefinition {
            name: "another_set_axes".to_string(),
            title: Some("Set Another Exploration Axes".to_string()),
            description: "Configure the ordered list of exploration axes/phases on a board without losing cached branches.".to_string(),
            annotations: json!({
                "readOnlyHint": false,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            }),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "board_id": {
                        "type": "string",
                        "description": "Target board ID. Defaults to the active board when omitted."
                    },
                    "axes": {
                        "type": "array",
                        "description": "Ordered array of axes with {name, question?}.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "name": {
                                    "type": "string",
                                    "description": "Clean axis name such as Material, Surface, Symbol, Relief, Lighting, Color, Composition."
                                },
                                "question": {
                                    "type": "string",
                                    "description": "Optional plain-English prompt question for this axis."
                                }
                            },
                            "required": ["name"]
                        }
                    }
                },
                "required": ["axes"],
                "additionalProperties": false
            }),
            output_schema: None,
        },
        ToolDefinition {
            name: "another_push_branch".to_string(),
            title: Some("Push Another Branch".to_string()),
            description: "Push one branch with rendered image, draft text, or layer-tree document to a board and refresh Another.app immediately.".to_string(),
            annotations: json!({
                "readOnlyHint": false,
                "destructiveHint": false,
                "idempotentHint": false,
                "openWorldHint": false
            }),
            input_schema: json!({
                "type": "object",
                "properties": Value::Object(push_branch_props),
                "required": ["title"],
                "additionalProperties": false
            }),
            output_schema: None,
        },
        ToolDefinition {
            name: "another_push_variants".to_string(),
            title: Some("Push Another Variants".to_string()),
            description: "Push multiple competing before/after variants at a step in one call and immediately refresh Another.app.".to_string(),
            annotations: json!({
                "readOnlyHint": false,
                "destructiveHint": false,
                "idempotentHint": false,
                "openWorldHint": false
            }),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "board_id": {
                        "type": "string",
                        "description": "Target board ID. Defaults to the active board when omitted."
                    },
                    "step": {
                        "type": "integer",
                        "description": "Target step 1..3. Defaults to the board's active step."
                    },
                    "mode": {
                        "type": "string",
                        "enum": ["gallery", "timeline"],
                        "description": "Optional view mode override. Boards with 5+ variants at step 1 default to gallery."
                    },
                    "axis_name": {
                        "type": "string",
                        "description": "Optional step axis label."
                    },
                    "axis_question": {
                        "type": "string",
                        "description": "Optional step axis question."
                    },
                    "replace": {
                        "type": "boolean",
                        "description": "Replace existing branches at this step (default true). Pass false to append."
                    },
                    "parent_branch_id": {
                        "type": "string",
                        "description": "Optional parent branch UUID."
                    },
                    "variants": {
                        "type": "array",
                        "description": "Array of competing branch definitions.",
                        "items": {
                            "type": "object",
                            "properties": Value::Object(branch_props),
                            "required": ["title"],
                            "additionalProperties": false
                        }
                    }
                },
                "required": ["variants"],
                "additionalProperties": false
            }),
            output_schema: None,
        },
        ToolDefinition {
            name: "another_get_selection".to_string(),
            title: Some("Get Another Selection".to_string()),
            description: "Read the user's selected, pinned, hovered, or multi-selected gallery branches, locked steps, and comparison view state.".to_string(),
            annotations: json!({
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            }),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "board_id": {
                        "type": "string",
                        "description": "Board ID. Defaults to the active board when omitted."
                    }
                },
                "additionalProperties": false
            }),
            output_schema: None,
        },
        ToolDefinition {
            name: "another_get_focus_region".to_string(),
            title: Some("Get Another Focus Region".to_string()),
            description: "Read the user's dragged pixel focus box or highlighted text passage, along with the full-context artifact path.".to_string(),
            annotations: json!({
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            }),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "board_id": {
                        "type": "string",
                        "description": "Board ID. Defaults to the active board when omitted."
                    }
                },
                "additionalProperties": false
            }),
            output_schema: None,
        },
        ToolDefinition {
            name: "another_read_events".to_string(),
            title: Some("Read Another Events".to_string()),
            description: "Read recent drag-and-drop, focus region, branch selection, axis click, and blend events from Another.app (another://events).".to_string(),
            annotations: json!({
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            }),
            input_schema: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
            output_schema: None,
        },
    ]
}

pub async fn handle_tool_call(client: &AnotherClient, call: &ToolCallRequest) -> ToolCallResult {
    let mut args = call.arguments.clone().unwrap_or_else(|| json!({}));

    match call.name.as_str() {
        "another_status" => {
            let status = client.status().await;
            ToolCallResult::structured(serde_json::to_value(status).unwrap_or_else(|_| json!({})))
        }
        "another_open" => {
            let bring_to_front = args
                .get("bring_to_front")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let wait_for_ready = args
                .get("wait_for_ready")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let timeout_ms = args.get("timeout_ms").and_then(Value::as_u64);
            match client
                .open_app(bring_to_front, wait_for_ready, timeout_ms)
                .await
            {
                Ok(result) => ToolCallResult::structured(
                    serde_json::to_value(result).unwrap_or_else(|_| json!({})),
                ),
                Err(error) => ToolCallResult::error(error),
            }
        }
        "another_create_board" => {
            let auto_launch = args
                .as_object_mut()
                .and_then(|map| map.remove("auto_launch"))
                .and_then(|value| value.as_bool())
                .unwrap_or(true);
            let bring_to_front = args
                .get("bring_to_front")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            match client
                .call_remote_tool("create_board", args, auto_launch, bring_to_front)
                .await
            {
                Ok(payload) => ToolCallResult::structured(payload),
                Err(error) => ToolCallResult::error(error),
            }
        }
        "another_list_boards" => forward_tool(client, "list_boards", args).await,
        "another_get_state" => forward_tool(client, "get_state", args).await,
        "another_set_axes" => forward_tool(client, "set_axes", args).await,
        "another_push_branch" => forward_tool(client, "push_branch", args).await,
        "another_push_variants" => forward_tool(client, "push_variants", args).await,
        "another_get_selection" => forward_tool(client, "get_selection", args).await,
        "another_get_focus_region" => forward_tool(client, "get_focus_region", args).await,
        "another_read_events" => match client.read_resource("another://events").await {
            Ok(payload) => ToolCallResult::structured(payload),
            Err(error) => ToolCallResult::error(error),
        },
        unknown => ToolCallResult::error(format!("Unknown Another tool: {unknown}")),
    }
}

async fn forward_tool(client: &AnotherClient, remote_name: &str, args: Value) -> ToolCallResult {
    match client
        .call_remote_tool(remote_name, args, false, false)
        .await
    {
        Ok(payload) => ToolCallResult::structured(payload),
        Err(error) => ToolCallResult::error(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::another::client::{AnotherClient, DiscoveryMetadata, DEFAULT_ANOTHER_MCP_URL};
    use crate::mcp::another::AnotherToolSurface;
    use proxy_node_server::mcp_server::McpToolSurface;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_mock_another_server() -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock Another MCP server");
        let addr = listener.local_addr().expect("local addr");
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 65536];
                    let Ok(n) = stream.read(&mut buf).await else {
                        return;
                    };
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let body = req.split("\r\n\r\n").nth(1).unwrap_or("");
                    let parsed: Value = serde_json::from_str(body).unwrap_or_else(|_| json!({}));
                    let method = parsed.get("method").and_then(Value::as_str).unwrap_or("");
                    let id = parsed.get("id").cloned().unwrap_or(json!(1));

                    let response_json = match method {
                        "ping" => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {}
                        }),
                        "tools/call" => {
                            let name = parsed["params"]["name"].as_str().unwrap_or("");
                            let args = parsed["params"]["arguments"].clone();
                            match name {
                                "list_boards" => json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "structuredContent": {
                                            "boards": [{ "id": "b1", "title": "Icon Study", "modality": "icon" }],
                                            "active_board_id": "b1"
                                        },
                                        "isError": false
                                    }
                                }),
                                "create_board" => json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "structuredContent": {
                                            "board_id": "b2",
                                            "title": args["title"],
                                            "had_auto_launch_key": args.get("auto_launch").is_some()
                                        },
                                        "isError": false
                                    }
                                }),
                                "get_selection" => json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "structuredContent": {
                                            "error": "No board found"
                                        },
                                        "isError": true
                                    }
                                }),
                                _ => json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "structuredContent": { "echo_tool": name, "args": args },
                                        "isError": false
                                    }
                                }),
                            }
                        }
                        "resources/read" => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "contents": [{
                                    "uri": "another://events",
                                    "mimeType": "application/json",
                                    "text": "{\"events\":[{\"seq\":1,\"event_type\":\"branch_selected\"}]}"
                                }]
                            }
                        }),
                        _ => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": { "code": -32601, "message": "Method not found" }
                        }),
                    };

                    let payload = serde_json::to_string(&response_json).expect("serialize");
                    let http = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        payload.len(),
                        payload
                    );
                    let _ = stream.write_all(http.as_bytes()).await;
                });
            }
        });

        (format!("http://{addr}/mcp"), handle)
    }

    #[test]
    fn surface_exposes_all_eleven_canonical_tools() {
        let surface = AnotherToolSurface::new();
        assert_eq!(surface.name(), "another");
        let names: Vec<String> = surface.all_tools().into_iter().map(|t| t.name).collect();
        assert_eq!(
            names,
            vec![
                "another_status",
                "another_open",
                "another_list_boards",
                "another_create_board",
                "another_get_state",
                "another_set_axes",
                "another_push_branch",
                "another_push_variants",
                "another_get_selection",
                "another_get_focus_region",
                "another_read_events",
            ]
        );
    }

    #[test]
    fn endpoint_resolution_prefers_override_then_env_then_discovery_then_default() {
        let meta = DiscoveryMetadata {
            endpoint: Some("http://127.0.0.1:4800/mcp".to_string()),
            sse_endpoint: None,
            host: Some("127.0.0.1".to_string()),
            port: Some(4801),
            pid: Some(1234),
            stdio_bridge: None,
            protocol_versions: vec!["2025-03-26".to_string()],
            started_at: None,
        };
        assert_eq!(
            AnotherClient::resolve_endpoint_from_parts(
                Some("http://127.0.0.1:9999/mcp"),
                Some("http://127.0.0.1:8888/mcp"),
                Some(&meta)
            ),
            "http://127.0.0.1:9999/mcp"
        );
        assert_eq!(
            AnotherClient::resolve_endpoint_from_parts(
                None,
                Some("http://127.0.0.1:8888/mcp"),
                Some(&meta)
            ),
            "http://127.0.0.1:8888/mcp"
        );
        assert_eq!(
            AnotherClient::resolve_endpoint_from_parts(None, None, Some(&meta)),
            "http://127.0.0.1:4800/mcp"
        );

        let port_only = DiscoveryMetadata {
            endpoint: None,
            sse_endpoint: None,
            host: Some("127.0.0.1".to_string()),
            port: Some(4802),
            pid: None,
            stdio_bridge: None,
            protocol_versions: vec![],
            started_at: None,
        };
        assert_eq!(
            AnotherClient::resolve_endpoint_from_parts(None, None, Some(&port_only)),
            "http://127.0.0.1:4802/mcp"
        );
        assert_eq!(
            AnotherClient::resolve_endpoint_from_parts(None, None, None),
            DEFAULT_ANOTHER_MCP_URL
        );
    }

    #[tokio::test]
    async fn surface_forwards_tools_resources_and_errors_over_http() {
        let (endpoint, handle) = spawn_mock_another_server().await;
        let surface = AnotherToolSurface::with_endpoint(endpoint.clone());

        let status = surface
            .handle_tool_call(
                &ToolCallRequest {
                    caller: Default::default(),
                    grant: Default::default(),
                    name: "another_status".to_string(),
                    arguments: Some(json!({})),
                },
                None,
                None,
            )
            .await;
        assert_ne!(status.is_error, Some(true));
        let status_json = status.structured_content.expect("structured status");
        assert_eq!(status_json["reachable"], json!(true));
        assert_eq!(status_json["endpoint"], json!(endpoint));

        let boards = surface
            .handle_tool_call(
                &ToolCallRequest {
                    caller: Default::default(),
                    grant: Default::default(),
                    name: "another_list_boards".to_string(),
                    arguments: Some(json!({ "modality": "icon" })),
                },
                None,
                None,
            )
            .await;
        assert_ne!(boards.is_error, Some(true));
        assert_eq!(
            boards.structured_content.expect("boards")["active_board_id"],
            json!("b1")
        );

        let created = surface
            .handle_tool_call(
                &ToolCallRequest {
                    caller: Default::default(),
                    grant: Default::default(),
                    name: "another_create_board".to_string(),
                    arguments: Some(json!({
                        "title": "Sidebar Study",
                        "modality": "ui",
                        "auto_launch": false
                    })),
                },
                None,
                None,
            )
            .await;
        assert_ne!(created.is_error, Some(true));
        let created_json = created.structured_content.expect("created");
        assert_eq!(created_json["board_id"], json!("b2"));
        assert_eq!(created_json["had_auto_launch_key"], json!(false));

        let events = surface
            .handle_tool_call(
                &ToolCallRequest {
                    caller: Default::default(),
                    grant: Default::default(),
                    name: "another_read_events".to_string(),
                    arguments: Some(json!({})),
                },
                None,
                None,
            )
            .await;
        assert_ne!(events.is_error, Some(true));
        assert_eq!(
            events.structured_content.expect("events")["events"][0]["event_type"],
            json!("branch_selected")
        );

        let err = surface
            .handle_tool_call(
                &ToolCallRequest {
                    caller: Default::default(),
                    grant: Default::default(),
                    name: "another_get_selection".to_string(),
                    arguments: Some(json!({ "board_id": "missing" })),
                },
                None,
                None,
            )
            .await;
        assert_eq!(err.is_error, Some(true));

        handle.abort();
    }

    #[test]
    fn ensure_builtin_another_mcp_seeds_expected_row() {
        let conn = rusqlite::Connection::open_in_memory().expect("in-memory sqlite");
        conn.execute_batch("PRAGMA foreign_keys = ON;")
            .expect("enable foreign keys");
        let manager = crate::IntegrationManager::new(&conn);
        manager.init_schema().expect("init schema");

        let integration = manager
            .ensure_builtin_another_mcp(Some(51711))
            .expect("seed another builtin");
        assert_eq!(integration.id, crate::ANOTHER_MCP_INTEGRATION_ID);
        assert_eq!(integration.slug, crate::ANOTHER_MCP_SLUG);
        assert!(integration.built_in);
        assert!(crate::is_builtin_integration_slug(&integration.slug));
        match integration.transport_config {
            Some(crate::TransportConfig::Http { url, .. }) => {
                assert_eq!(url, "http://127.0.0.1:51711/mcp/another");
            }
            other => panic!("expected http transport config, got {other:?}"),
        }
    }
}
