use crate::agents::platform_extensions::developer::{visible_text, DeveloperClient};
use crate::agents::platform_extensions::PlatformExtension;
use crate::agents::ToolCallContext;
use anyhow::Result;
use oi_kit_agent::mcp::client::Error;
use rmcp::model::{CallToolResult, InitializeResult, JsonObject, Tool};
use tokio_util::sync::CancellationToken;

/// Tool-owner key kept from the removed developer extension so existing tool
/// labels and session metadata stay stable.
pub(crate) const EXTENSION_NAME: &str = "developer";

const NATIVE_TOOLS: [&str; 2] = ["shell", "read_image"];

pub(crate) fn prune_native_available_tools(available_tools: &mut Vec<String>) -> bool {
    if available_tools.is_empty() {
        return false;
    }
    available_tools.retain(|tool| NATIVE_TOOLS.contains(&tool.as_str()));
    if available_tools.is_empty() {
        available_tools.push("__no_native_tools__".to_string());
        return true;
    }
    false
}

pub(crate) struct NativeToolsClient {
    developer: DeveloperClient,
}

impl NativeToolsClient {
    pub(crate) fn new() -> Result<Self> {
        Ok(Self {
            developer: DeveloperClient::new()?,
        })
    }

    pub(crate) fn get_tools() -> Vec<Tool> {
        DeveloperClient::get_tools()
            .into_iter()
            .filter(|tool| NATIVE_TOOLS.contains(&tool.name.as_ref()))
            .collect()
    }
}

#[async_trait::async_trait]
impl PlatformExtension for NativeToolsClient {
    async fn list_tools(&self, _session_id: &str) -> Result<Vec<Tool>, Error> {
        Ok(Self::get_tools())
    }

    async fn call_tool(
        &self,
        ctx: &ToolCallContext,
        name: &str,
        arguments: Option<JsonObject>,
        cancel_token: CancellationToken,
    ) -> Result<CallToolResult, Error> {
        if !NATIVE_TOOLS.contains(&name) {
            return Ok(CallToolResult::error(vec![visible_text(format!(
                "Error: Unknown tool: {name}"
            ))]));
        }
        self.developer
            .call_tool(ctx, name, arguments, cancel_token)
            .await
    }

    fn get_info(&self) -> Option<&InitializeResult> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_only_shell_and_read_image() {
        let names = NativeToolsClient::get_tools()
            .into_iter()
            .map(|tool| tool.name.to_string())
            .collect::<Vec<_>>();
        assert_eq!(names, vec!["shell".to_string(), "read_image".to_string()]);
    }

    #[tokio::test]
    async fn rejects_developer_tools_removed_from_the_native_set() {
        let client = NativeToolsClient::new().unwrap();
        for name in [
            "write",
            "edit",
            "read_file",
            "grep",
            "tree",
            "system_status",
            "spawn_job",
        ] {
            let ctx = ToolCallContext::new("session".to_string(), None, None);
            let result = client
                .call_tool(&ctx, name, None, CancellationToken::new())
                .await
                .unwrap();
            let text = result.content[0].as_text().unwrap();
            assert!(
                text.text.contains("Unknown tool"),
                "{name} should be rejected: {}",
                text.text
            );
        }
    }
}
