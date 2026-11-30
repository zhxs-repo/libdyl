//! MCP Server — 实现 ServerHandler trait，通过 stdio 传输与 MCP 客户端通信

use std::future::Future;
use std::sync::Arc;

use rmcp::{
    handler::server::ServerHandler,
    model::*,
    service::{RequestContext, RoleServer},
    ErrorData as McpError,
};

use crate::session::{CancellationToken, SessionManager};
use crate::tools;

type ToolDispatchResult = Result<serde_json::Value, McpError>;

async fn dispatch_blocking(
    sessions: Arc<SessionManager>,
    name: String,
    args: serde_json::Value,
) -> Result<ToolDispatchResult, tokio::task::JoinError> {
    let cancellation = CancellationToken::new();
    // 调用 future 被丢弃时 Drop 守卫会唤醒阻塞中的事件等待。
    let _cancel_on_drop = cancellation.clone().cancel_on_drop();
    tokio::task::spawn_blocking(move || {
        let tools = tools::DylTools::with_cancellation(sessions, cancellation);
        tools::dispatch_tool(&tools, &name, &args)
    })
    .await
}

pub struct DylServer {
    sessions: Arc<SessionManager>,
}

impl DylServer {
    pub fn new(sessions: Arc<SessionManager>) -> Self {
        Self { sessions }
    }
}

impl ServerHandler for DylServer {
    fn get_info(&self) -> ServerInfo {
        ServerInfo {
            server_info: Implementation {
                name: "dyl-mcp".into(),
                version: "0.1.0".into(),
            },
            capabilities: ServerCapabilities {
                tools: Some(ToolsCapability {
                    list_changed: Some(false),
                }),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn list_tools(
        &self,
        _request: Option<PaginatedRequestParam>,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListToolsResult, McpError>> + Send + '_ {
        let tools: Vec<Tool> = tools::tool_schemas()
            .into_iter()
            .filter_map(|v| match serde_json::from_value::<Tool>(v) {
                Ok(tool) => Some(tool),
                Err(e) => {
                    tracing::warn!("tool schema deserialize failed: {e}");
                    None
                }
            })
            .collect();
        std::future::ready(Ok(ListToolsResult {
            next_cursor: None,
            tools,
        }))
    }

    fn call_tool(
        &self,
        request: CallToolRequestParam,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<CallToolResult, McpError>> + Send + '_ {
        let name = request.name.to_string();
        let args = request
            .arguments
            .map(serde_json::Value::Object)
            .unwrap_or(serde_json::Value::Null);
        let sessions = self.sessions.clone();
        async move {
            let result = dispatch_blocking(sessions, name, args)
                .await
                .map_err(|e| McpError::internal_error(format!("tool worker: {e}"), None))?;
            match result {
                Ok(v) => Ok(CallToolResult {
                    content: vec![Content::text(v.to_string())],
                    is_error: Some(false),
                }),
                Err(e) => Ok(CallToolResult {
                    content: vec![Content::text(format!("{e}"))],
                    is_error: Some(true),
                }),
            }
        }
    }
}
