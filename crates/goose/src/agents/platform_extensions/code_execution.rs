use super::javascript::{self, ToolCallback, ToolFuture};
use crate::agents::extension::PlatformExtensionContext;
use crate::agents::extension_manager::{
    get_tool_owner, get_tool_resource_uri, is_tool_owned_by_extension, CallRequest,
};
use crate::agents::platform_extensions::PlatformExtension;
use crate::agents::reply_parts::is_tool_visible_to_model;
use crate::agents::tool_execution::ToolCallContext;
use anyhow::Result;
use async_trait::async_trait;
use oi_kit_agent::mcp::client::Error;
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ContentBlock, Implementation, InitializeResult,
    JsonObject, Role, ServerCapabilities, Tool as McpTool, ToolAnnotations,
};
use schemars::{schema_for, JsonSchema};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub static EXTENSION_NAME: &str = "code_execution";

const INSTRUCTIONS: &str = "Discover exact Goose tool names with list_functions and inspect unfamiliar parameters with get_function_details. Pass JavaScript defining async function run() to execute_javascript. Goose calls run() automatically. Do not call run() yourself. Inside run(), call tools using await tools.call(\"extension__tool_name\", { ... }); no imports or generated namespaces are needed. Core working tools are advertised directly; other available tools are listed by list_functions and callable through tools.call. Unprefixed tools also accept extension-prefixed names such as developer__shell, and both __ and . separators are accepted. Await every tool call and batch independent operations with Promise.all. Return or log only information needed for the next step. JavaScript contexts are isolated, with no filesystem, shell, network, packages, or environment access; use discovered tools for authorized external operations.";

pub struct CodeExecutionClient {
    info: InitializeResult,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
struct ToolGraphNode {
    /// Exact Goose tool name, such as shell or extension__tool_name.
    tool: String,
    /// Brief description of what this call does.
    description: String,
    /// Indices of nodes this depends on (empty if independent).
    #[serde(default)]
    depends_on: Vec<usize>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ExecuteWithToolGraph {
    /// JavaScript defining async function run(). Goose calls run() automatically.
    /// Do not call run() yourself. Await tools.call(name, arguments) inside run().
    code: String,
    /// Optional DAG of tool calls for desktop display.
    #[serde(default)]
    tool_graph: Vec<ToolGraphNode>,
}

#[derive(Deserialize, JsonSchema)]
struct GetFunctionDetailsInput {
    /// Exact tool names returned by list_functions.
    functions: Vec<String>,
}

fn callable_catalog(tools: Vec<McpTool>) -> Vec<McpTool> {
    tools
        .into_iter()
        .filter(|tool| {
            get_tool_resource_uri(tool).is_none()
                && is_tool_visible_to_model(tool)
                && !is_tool_owned_by_extension(tool, EXTENSION_NAME)
                && !is_summon_delegate(tool)
        })
        .collect()
}

fn tool_aliases(tool: &McpTool) -> Vec<String> {
    let mut aliases = Vec::new();
    if let Some(owner) = get_tool_owner(tool) {
        let has_owner_prefix = tool.name.starts_with(&format!("{}__", owner))
            || tool.name.starts_with(&format!("{}.", owner));
        if !has_owner_prefix {
            aliases.push(format!("{}__{}", owner, tool.name));
            aliases.push(format!("{}.{}", owner, tool.name));
        }
    }
    if tool.name.contains("__") {
        aliases.push(tool.name.replace("__", "."));
    }
    aliases.retain(|alias| alias != &tool.name);
    aliases.sort();
    aliases.dedup();
    aliases
}

fn resolve_tool_name(catalog: &[McpTool], requested: &str) -> Option<String> {
    let requested = requested.trim();
    if let Some(tool) = catalog.iter().find(|tool| tool.name == requested) {
        return Some(tool.name.to_string());
    }
    let dotted_to_prefixed = requested.replace('.', "__");
    if let Some(tool) = catalog.iter().find(|tool| tool.name == dotted_to_prefixed) {
        return Some(tool.name.to_string());
    }

    let split = requested
        .split_once("__")
        .or_else(|| requested.split_once('.'));
    for tool in catalog {
        if tool_aliases(tool).iter().any(|alias| alias == requested) {
            return Some(tool.name.to_string());
        }
        if tool.name.contains("__") || tool.name.contains('.') {
            continue;
        }
        let Some((prefix, suffix)) = split else {
            continue;
        };
        if suffix != tool.name {
            continue;
        }
        let owner_matches = match get_tool_owner(tool) {
            Some(owner) => owner.eq_ignore_ascii_case(prefix),
            None => true,
        };
        if owner_matches {
            return Some(tool.name.to_string());
        }
    }
    None
}

fn function_details(catalog: &[McpTool], names: &[String]) -> Result<Value, String> {
    names
        .iter()
        .map(|name| {
            let resolved =
                resolve_tool_name(catalog, name).ok_or_else(|| unknown_tool(catalog, name))?;
            let tool = catalog
                .iter()
                .find(|tool| tool.name == resolved)
                .expect("resolved tool exists");
            let mut details = json!({
                "name": tool.name,
                "description": tool.description,
                "input_schema": tool.input_schema,
                "output_schema": tool.output_schema,
                "aliases": tool_aliases(tool),
            });
            if resolved != *name {
                details["requested_name"] = json!(name);
            }
            Ok(details)
        })
        .collect::<Result<Vec<_>, String>>()
        .map(Value::Array)
}

fn unknown_tool(catalog: &[McpTool], name: &str) -> String {
    let lowercase = name.to_lowercase();
    let mut suggestions: Vec<String> = Vec::new();
    for tool in catalog {
        for candidate in std::iter::once(tool.name.to_string()).chain(tool_aliases(tool)) {
            let candidate_lower = candidate.to_lowercase();
            if candidate_lower.contains(&lowercase) || lowercase.contains(&candidate_lower) {
                if !suggestions.contains(&candidate) {
                    suggestions.push(candidate);
                }
                if suggestions.len() >= 3 {
                    break;
                }
            }
        }
        if suggestions.len() >= 3 {
            break;
        }
    }
    if suggestions.is_empty() {
        format!("Unknown tool {name:?}; use list_functions and get_function_details to discover callable tools in the current snapshot")
    } else {
        format!("Unknown tool {name:?}; did you mean {}? Use list_functions and get_function_details to discover callable tools in the current snapshot", suggestions.join(", "))
    }
}

impl CodeExecutionClient {
    pub fn new(_context: PlatformExtensionContext) -> Result<Self> {
        let info = InitializeResult::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(EXTENSION_NAME, "1.0.0").with_title("Code Mode"))
            .with_instructions(INSTRUCTIONS);
        Ok(Self { info })
    }

    async fn handle_execute_javascript(
        &self,
        ctx: &ToolCallContext,
        arguments: Option<JsonObject>,
        cancellation_token: CancellationToken,
    ) -> Result<Vec<ContentBlock>, String> {
        let input: ExecuteWithToolGraph = parse_arguments(arguments)?;
        let catalog = callable_catalog(ctx.tools().tools().await);
        let dispatch = cancellation_token.child_token();
        let callback: ToolCallback = Arc::new({
            let ctx = ctx.clone();
            let dispatch = dispatch.clone();
            let rt = tokio::runtime::Handle::current();
            move |name, args| {
                let Some(resolved) = resolve_tool_name(&catalog, &name) else {
                    let message = unknown_tool(&catalog, &name);
                    return Box::pin(async move { Err(message) });
                };
                if dispatch.is_cancelled() {
                    return Box::pin(async { Err("Execution cancelled".into()) });
                }
                dispatch_tool(ctx.clone(), resolved, dispatch.clone(), rt.clone(), args)
            }
        });
        let output = javascript::execute(
            input.code,
            callback,
            execution_timeout(),
            cancellation_token,
            dispatch,
        )
        .await?;
        Ok(vec![ContentBlock::text(output)])
    }
}

fn parse_arguments<T: serde::de::DeserializeOwned>(
    arguments: Option<JsonObject>,
) -> Result<T, String> {
    serde_json::from_value(Value::Object(arguments.ok_or("Missing arguments")?))
        .map_err(|e| format!("Invalid arguments: {e}; inspect the tool's input schema"))
}

fn is_summon_delegate(tool: &McpTool) -> bool {
    tool.name == "delegate" && is_tool_owned_by_extension(tool, super::summon::EXTENSION_NAME)
}

fn execution_timeout() -> Duration {
    let secs = crate::config::Config::global()
        .get_goose_default_extension_timeout()
        .unwrap_or(crate::config::DEFAULT_EXTENSION_TIMEOUT);
    Duration::from_secs(secs)
}

fn dispatch_tool(
    ctx: ToolCallContext,
    full_name: String,
    cancellation_token: CancellationToken,
    rt: tokio::runtime::Handle,
    args: Value,
) -> ToolFuture {
    Box::pin(async move {
        let arguments = args
            .as_object()
            .cloned()
            .ok_or("Tool arguments must be a JSON object")?;
        let tool_call = CallToolRequestParams::new(full_name).with_arguments(arguments);
        let handle = rt.spawn(async move {
            let execution = async {
                ctx.authorize_nested_tool_call(&tool_call).await?;
                let dispatch_result = ctx
                    .tools()
                    .call(
                        tool_call,
                        CallRequest::from(&ctx),
                        cancellation_token.clone(),
                    )
                    .await;
                match dispatch_result {
                    Ok(dispatch_result) => match dispatch_result.result.await {
                        Ok(result) if result.is_error == Some(true) => {
                            Err(callback_result_to_value(&result).to_string())
                        }
                        Ok(result) => Ok(callback_result_to_value(&result)),
                        Err(e) => Err(format!("Tool error: {}", e.message)),
                    },
                    Err(e) => Err(format!("Dispatch error: {e}")),
                }
            };
            tokio::pin!(execution);
            tokio::select! {
                biased;
                result = &mut execution => result,
                _ = cancellation_token.cancelled() => {
                    // Cleanup runs on Goose's runtime even if the Boa worker cannot yield.
                    tokio::time::timeout(javascript::DRAIN_TIMEOUT, &mut execution)
                        .await
                        .unwrap_or_else(|_| Err("Execution cancelled".into()))
                }
            }
        });
        struct AbortOnDrop(tokio::task::AbortHandle);
        impl Drop for AbortOnDrop {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        let _guard = AbortOnDrop(handle.abort_handle());
        handle
            .await
            .unwrap_or_else(|e| Err(format!("Callback task failed: {e}")))
    })
}

fn callback_result_to_value(result: &CallToolResult) -> Value {
    let text = result
        .content
        .iter()
        .filter_map(|content| match content {
            ContentBlock::Text(text)
                if text
                    .annotations
                    .as_ref()
                    .and_then(|annotations| annotations.audience.as_ref())
                    .is_none_or(|audiences| {
                        audiences.is_empty() || audiences.contains(&Role::Assistant)
                    }) =>
            {
                Some(text.text.clone())
            }
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    serde_json::from_str(&text).unwrap_or(Value::String(text))
}

#[async_trait]
impl PlatformExtension for CodeExecutionClient {
    async fn list_tools(&self, _: &str) -> Result<Vec<McpTool>, Error> {
        fn schema<T: JsonSchema>() -> JsonObject {
            serde_json::to_value(schema_for!(T))
                .expect("valid schema")
                .as_object()
                .expect("object schema")
                .clone()
        }
        let read_only =
            ToolAnnotations::from_raw(None, Some(true), Some(false), Some(true), Some(false));
        Ok(vec![
                McpTool::new("list_functions", "List callable tools with their exact Goose names, accepted aliases, and short descriptions. Inspect unfamiliar parameters with get_function_details before calling tools.", json!({"type":"object","properties":{}}).as_object().unwrap().clone()).annotate(read_only.clone()),
                McpTool::new("get_function_details", "Get descriptions and original JSON input/output schemas for tool names returned by list_functions. Accepts extension__tool, extension.tool, and extension-prefixed unprefixed tool names. Schemas are data, including recursive references.", schema::<GetFunctionDetailsInput>()).annotate(read_only),
                McpTool::new("execute_javascript", format!("Execute JavaScript and return captured console output, the JSON result, or an error. {INSTRUCTIONS}"), schema::<ExecuteWithToolGraph>()).annotate(ToolAnnotations::from_raw(Some("Execute JavaScript".into()), Some(false), Some(true), Some(false), Some(true))),
            ])
    }

    async fn call_tool(
        &self,
        ctx: &ToolCallContext,
        name: &str,
        arguments: Option<JsonObject>,
        cancellation_token: CancellationToken,
    ) -> Result<CallToolResult, Error> {
        let result = match name {
            "list_functions" => {
                let catalog = callable_catalog(ctx.tools().tools().await);
                let functions: Vec<_> = catalog.iter().map(|tool| json!({
                    "name": tool.name,
                    "aliases": tool_aliases(tool),
                    "description": tool.description.as_deref().unwrap_or("").lines().next().unwrap_or("").chars().take(240).collect::<String>()
                })).collect();
                Ok(vec![ContentBlock::text(json!(functions).to_string())])
            }
            "get_function_details" => {
                let catalog = callable_catalog(ctx.tools().tools().await);
                parse_arguments::<GetFunctionDetailsInput>(arguments)
                    .and_then(|input| function_details(&catalog, &input.functions))
                    .map(|details| vec![ContentBlock::text(details.to_string())])
            }
            "execute_javascript" => {
                self.handle_execute_javascript(ctx, arguments, cancellation_token)
                    .await
            }
            _ => Err(format!("Unknown tool: {name}")),
        };
        Ok(match result {
            Ok(content) => CallToolResult::success(content),
            Err(error) => CallToolResult::error(vec![ContentBlock::text(javascript::limit_error(
                format!("Error: {error}"),
            ))]),
        })
    }

    fn get_info(&self) -> Option<&InitializeResult> {
        Some(&self.info)
    }

    async fn get_moim(&self, _: &str) -> Option<String> {
        Some(INSTRUCTIONS.to_string())
    }
}
