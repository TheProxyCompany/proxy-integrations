use async_trait::async_trait;
use proxy_node_server::mcp_protocol::{
    ServerInfo, ToolCallRequest, ToolCallResult, ToolDefinition, ToolGrant,
};
use proxy_node_server::mcp_server::McpToolSurface;
use serde_json::{json, Value};
use std::sync::Arc;

#[async_trait]
pub trait XHost: Send + Sync {
    async fn stage_write(
        &self,
        operation: &str,
        arguments: Value,
        agent: Option<String>,
        seat: Option<String>,
    ) -> Result<Value, String>;
    async fn read(&self, operation: &str, arguments: Value) -> Result<Value, String>;
}

pub struct XToolSurface(pub Arc<dyn XHost>);

const READS: &[(&str, &str, &str)] = &[
    ("x_get_post", "post", "Read an X post by its numeric ID."),
    (
        "x_get_bookmarks",
        "bookmarks",
        "Sync saved posts and return the latest 30 cached bookmarks in save order.",
    ),
    (
        "x_get_timeline",
        "timeline",
        "Read posts on the connected account's timeline.",
    ),
    (
        "x_get_mentions",
        "mentions",
        "Read posts mentioning the connected account.",
    ),
    (
        "x_get_likes",
        "likes",
        "Read posts liked by the connected account.",
    ),
    ("x_search_posts", "search", "Search recent X posts."),
];

#[async_trait]
impl McpToolSurface for XToolSurface {
    fn name(&self) -> &'static str {
        "x"
    }
    fn session_prefix(&self) -> &'static str {
        "x-session-"
    }
    fn allows_unattributed_owner(&self) -> bool {
        false
    }
    fn participant_grant(&self, _: &str) -> ToolGrant {
        ToolGrant::Seat
    }
    fn server_info(&self) -> ServerInfo {
        ServerInfo {
            name: "x".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            description: Some("Connected X accounts".into()),
        }
    }
    fn all_tools(&self) -> Vec<ToolDefinition> {
        READS.iter().map(|&(name, operation, description)| {
            let mut properties = json!({"account":{"type":"string","description":"Connected @handle. Required with multiple accounts."}});
            let mut required = Vec::new();
            match operation {
                "post" => {
                    properties["post_id"] = json!({"type":"string","pattern":"^[0-9]{1,20}$"});
                    required.push("post_id");
                }
                "search" => {
                    properties["query"] = json!({"type":"string","maxLength":512});
                    required.push("query");
                }
                _ => {}
            }
            ToolDefinition { name: name.into(), title: None, description: description.into(),
                input_schema: json!({"type":"object","properties":properties,"required":required,"additionalProperties":false}),
                output_schema: None, annotations: json!({"readOnlyHint":true}) }
        }).chain(super::x_write::definitions()).collect()
    }
    async fn handle_tool_call(
        &self,
        call: &ToolCallRequest,
        agent: Option<String>,
        seat: Option<String>,
    ) -> ToolCallResult {
        let args = call.arguments.clone().unwrap_or_else(|| json!({}));
        if let Some(op) = super::x_write::operation(&call.name) {
            return match self.0.stage_write(op, args, agent, seat).await {
                Ok(value) => ToolCallResult::structured(value),
                Err(error) => ToolCallResult::error_text(error),
            };
        }
        let Some(&(_, op, _)) = READS.iter().find(|&&(name, _, _)| name == call.name) else {
            return ToolCallResult::error_text("Unknown X tool".into());
        };
        if op == "post" {
            if let Some(id) = args["post_id"].as_str() {
                if let Some(post) = super::x_public::public_post(id).await {
                    return ToolCallResult::structured(post);
                }
            }
        }
        let post_id = args["post_id"].as_str().map(str::to_owned);
        match self.0.read(op, args).await {
            Ok(value) if op == "post" => {
                match post_id.and_then(|id| super::x_public::api_post(&id, &value)) {
                    Some(post) => ToolCallResult::structured(post),
                    None => ToolCallResult::error_text("X returned an incomplete post.".into()),
                }
            }
            Ok(value) => ToolCallResult::structured(value),
            Err(message) => ToolCallResult::error_text(message),
        }
    }
}
