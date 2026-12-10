use mail_mcp::{Connect, MailServer};
use rmcp::model::{CallToolRequestParams, CallToolResult};
use rmcp::service::RunningService;
use rmcp::{RoleClient, ServiceExt};
use serde_json::Value;

pub type Client = RunningService<RoleClient, ()>;

/// An MCP client connected to `server` over an in-memory pipe.
pub async fn connect<C: Connect>(server: MailServer<C>) -> Client {
    let (client_io, server_io) = tokio::io::duplex(1 << 20);
    tokio::spawn(async move {
        let running = server.serve(server_io).await.unwrap();
        running.waiting().await.unwrap();
    });
    ().serve(client_io).await.unwrap()
}

pub async fn call(client: &Client, tool: &'static str, arguments: Value) -> CallToolResult {
    let Value::Object(arguments) = arguments else {
        panic!("arguments must be an object");
    };
    client
        .call_tool(CallToolRequestParams::new(tool).with_arguments(arguments))
        .await
        .unwrap()
}

pub fn text(result: &CallToolResult) -> &str {
    &result.content[0].as_text().unwrap().text
}

pub fn failed(result: &CallToolResult) -> bool {
    result.is_error == Some(true)
}

/// The JSON between the fence tags of a tool result.
pub fn unfenced(result: &CallToolResult) -> Value {
    let text = text(result);
    let start = text.find('\n').unwrap() + 1;
    let end = text.rfind('\n').unwrap();
    serde_json::from_str(&text[start..end]).unwrap()
}
