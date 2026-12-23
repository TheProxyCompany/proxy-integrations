//! First-class Spotify MCP tool surface.

pub mod auth;
pub mod client;
pub mod local_app;
pub mod toolbox;

use async_trait::async_trait;
use proxy_node_server::mcp_protocol::{
    ServerInfo, ToolCallRequest, ToolCallResult, ToolDefinition,
};
use proxy_node_server::mcp_server::McpToolSurface;

pub struct SpotifyToolSurface {
    tools: Vec<ToolDefinition>,
}

impl Default for SpotifyToolSurface {
    fn default() -> Self {
        Self::new()
    }
}

impl SpotifyToolSurface {
    pub fn new() -> Self {
        Self {
            tools: toolbox::tools(),
        }
    }
}

#[async_trait]
impl McpToolSurface for SpotifyToolSurface {
    fn name(&self) -> &'static str {
        "spotify"
    }

    fn session_prefix(&self) -> &'static str {
        "spotify-session-"
    }

    fn server_info(&self) -> ServerInfo {
        ServerInfo {
            name: "spotify".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            description: Some(
                "Spotify playback, devices, queue, search, playlists, library, and taste tools."
                    .to_string(),
            ),
        }
    }

    fn all_tools(&self) -> Vec<ToolDefinition> {
        self.tools.clone()
    }

    async fn handle_tool_call(
        &self,
        call: &ToolCallRequest,
        _agent_id: Option<String>,
        _participant_id: Option<String>,
    ) -> ToolCallResult {
        toolbox::handle_tool_call(call).await
    }
}
