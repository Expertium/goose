//! Replaces old tool call arguments and results with compact placeholders in
//! provider requests while keeping the cached prompt prefix mostly intact.
//!
//! Placeholders are applied only in batches. The boundary advances when the
//! savings of the newly eligible pairs outweigh the still-visible suffix by at
//! least `min_ratio`, so a cache miss from changing older messages is paid
//! rarely and amortized over later requests.

use std::collections::{BTreeMap, HashMap, HashSet};

use rmcp::model::{CallToolResult, ContentBlock, JsonObject, TextContent, Tool};
use serde::{Deserialize, Serialize};

use crate::conversation::message::{Message, MessageContent};
use crate::session::extension_data::ExtensionState;
use crate::token_counter::TokenCounter;

const EXTENSION_NAME: &str = "tool_call_placeholders";
const VERSION: &str = "v1";

pub const DEFAULT_KEEP_TOOL_CALLS: usize = 7;
pub const DEFAULT_MIN_RATIO: f64 = 2.0;
/// Do not move the placeholder boundary when the provider already reports a
/// context size close to the auto-compaction threshold. The window between the
/// cache invalidation and the next compaction is too short to amortize the
/// cache miss.
const NEAR_COMPACTION_FRACTION: f64 = 0.9;

/// Returns true when `reported_tokens` is close enough to the auto-compaction
/// threshold that an advance would likely be invalidated by compaction before
/// it pays for its cache miss.
pub fn is_near_compaction(
    reported_tokens: Option<i64>,
    context_limit: usize,
    compaction_threshold: f64,
) -> bool {
    if context_limit == 0 || compaction_threshold <= 0.0 || compaction_threshold >= 1.0 {
        return false;
    }
    let Some(tokens) = reported_tokens else {
        return false;
    };
    (tokens.max(0) as f64 / context_limit as f64) >= compaction_threshold * NEAR_COMPACTION_FRACTION
}

#[derive(Clone, Debug)]
pub struct ToolCallPlaceholderSettings {
    /// The most recent tool calls that stay unmasked.
    pub keep: usize,
    /// Advance the boundary only when savings are at least this multiple of
    /// the tokens that remain after the first changed message.
    pub min_ratio: f64,
}

impl Default for ToolCallPlaceholderSettings {
    fn default() -> Self {
        Self {
            keep: DEFAULT_KEEP_TOOL_CALLS,
            min_ratio: DEFAULT_MIN_RATIO,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCallPlaceholderState {
    #[serde(default)]
    pub placeholders: BTreeMap<String, ToolCallPlaceholder>,
}

impl ExtensionState for ToolCallPlaceholderState {
    const EXTENSION_NAME: &'static str = EXTENSION_NAME;
    const VERSION: &'static str = VERSION;
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCallPlaceholder {
    pub text: String,
    pub is_error: bool,
}

struct RequestInfo {
    message_index: usize,
    name: String,
    arguments: Option<JsonObject>,
    read_only: bool,
    tokens: usize,
}

struct ResponseInfo {
    message_index: usize,
    is_error: bool,
    error_message: Option<String>,
    tokens: usize,
}

/// Returns an updated state when the boundary should advance, or `None` when
/// the currently unmasked window should stay unchanged.
pub fn advance_tool_call_placeholders(
    current: &ToolCallPlaceholderState,
    messages: &[Message],
    tools: &[Tool],
    settings: &ToolCallPlaceholderSettings,
    counter: &TokenCounter,
) -> Option<ToolCallPlaceholderState> {
    let mut order: Vec<String> = Vec::new();
    let mut requests: HashMap<String, RequestInfo> = HashMap::new();
    let mut responses: HashMap<String, ResponseInfo> = HashMap::new();

    for (message_index, message) in messages.iter().enumerate() {
        for content in &message.content {
            match content {
                MessageContent::ToolRequest(request) => {
                    if requests.contains_key(&request.id) {
                        continue;
                    }
                    let (name, arguments, tokens) = match &request.tool_call {
                        Ok(call) => {
                            let tokens = counter.count_tokens(&format!(
                                "{}:{}:{:?}",
                                request.id, call.name, call.arguments
                            ));
                            (call.name.to_string(), call.arguments.clone(), tokens)
                        }
                        Err(_) => ("unknown".to_string(), None, 0),
                    };
                    order.push(request.id.clone());
                    requests.insert(
                        request.id.clone(),
                        RequestInfo {
                            message_index,
                            read_only: is_read_only(tools, &name),
                            name,
                            arguments,
                            tokens,
                        },
                    );
                }
                MessageContent::ToolResponse(response) => {
                    let (is_error, error_message, tokens) = response_details(content, counter);
                    responses.insert(
                        response.id.clone(),
                        ResponseInfo {
                            message_index,
                            is_error,
                            error_message,
                            tokens,
                        },
                    );
                }
                _ => {}
            }
        }
    }

    let protected: HashSet<&str> = order
        .iter()
        .rev()
        .take(settings.keep)
        .map(String::as_str)
        .collect();
    let eligible: Vec<&str> = order
        .iter()
        .map(String::as_str)
        .filter(|id| {
            !protected.contains(id)
                && !current.placeholders.contains_key(*id)
                && requests.contains_key(*id)
                && responses.contains_key(*id)
        })
        .collect();
    if eligible.is_empty() {
        return None;
    }

    let first_changed = eligible
        .iter()
        .filter_map(|id| {
            let request = requests.get(*id)?;
            let response = responses.get(*id)?;
            Some(request.message_index.min(response.message_index))
        })
        .min()?;

    let mut new_placeholders = current.placeholders.clone();
    let mut total_savings = 0usize;
    for id in &eligible {
        let request = &requests[*id];
        let response = &responses[*id];
        let pair_tokens = request.tokens + response.tokens;

        let targets = extract_targets(request.arguments.as_ref());
        let provisional = format_placeholder(
            &request.name,
            request.read_only,
            &targets,
            response.is_error,
            response.error_message.as_deref(),
            0,
        );
        let omitted_tokens = omitted_arguments_tokens(counter, id, &request.name);
        let provisional_cost = counter.count_tokens(&provisional) + omitted_tokens;
        let saved = pair_tokens.saturating_sub(provisional_cost);
        let text = format_placeholder(
            &request.name,
            request.read_only,
            &targets,
            response.is_error,
            response.error_message.as_deref(),
            saved,
        );
        let cost = counter.count_tokens(&text) + omitted_tokens;
        let saved = pair_tokens.saturating_sub(cost);
        let text = format_placeholder(
            &request.name,
            request.read_only,
            &targets,
            response.is_error,
            response.error_message.as_deref(),
            saved,
        );
        total_savings += pair_tokens.saturating_sub(counter.count_tokens(&text) + omitted_tokens);
        new_placeholders.insert(
            id.to_string(),
            ToolCallPlaceholder {
                text,
                is_error: response.is_error,
            },
        );
    }

    let visible_from_boundary: usize = messages[first_changed..]
        .iter()
        .map(|message| provider_message_tokens(message, counter))
        .sum();
    let visible_after = visible_from_boundary.saturating_sub(total_savings);
    let threshold = settings.min_ratio.max(0.0) * visible_after as f64;
    if total_savings == 0 || (total_savings as f64) < threshold {
        return None;
    }

    let state = ToolCallPlaceholderState {
        placeholders: new_placeholders,
    };
    (state != *current).then_some(state)
}

pub fn apply_tool_call_placeholders(messages: &mut [Message], state: &ToolCallPlaceholderState) {
    if state.placeholders.is_empty() {
        return;
    }
    for message in messages {
        for content in &mut message.content {
            match content {
                MessageContent::ToolRequest(request) => {
                    if state.placeholders.contains_key(&request.id) {
                        if let Ok(call) = &mut request.tool_call {
                            call.arguments = Some(omitted_arguments());
                        }
                    }
                }
                MessageContent::ToolResponse(response) => {
                    if let Some(placeholder) = state.placeholders.get(&response.id) {
                        let mut result = CallToolResult::success(vec![ContentBlock::Text(
                            TextContent::new(placeholder.text.clone()),
                        )]);
                        result.is_error = Some(placeholder.is_error);
                        response.tool_result = Ok(result);
                    }
                }
                _ => {}
            }
        }
    }
}

fn omitted_arguments() -> JsonObject {
    let mut arguments = JsonObject::new();
    arguments.insert("omitted".to_string(), serde_json::Value::Bool(true));
    arguments
}

fn omitted_arguments_tokens(counter: &TokenCounter, id: &str, name: &str) -> usize {
    counter.count_tokens(&format!("{}:{}:{:?}", id, name, Some(omitted_arguments())))
}

fn is_read_only(tools: &[Tool], name: &str) -> bool {
    fn short_name(value: &str) -> &str {
        value.rsplit("__").next().unwrap_or(value)
    }
    let tool = tools
        .iter()
        .find(|tool| tool.name.as_ref() == name)
        .or_else(|| {
            tools.iter().find(|tool| {
                short_name(tool.name.as_ref()) == short_name(name)
                    && (tool.name.as_ref().ends_with(&format!("__{name}"))
                        || name.ends_with(&format!("__{}", tool.name.as_ref())))
            })
        });
    tool.and_then(|tool| tool.annotations.as_ref())
        .and_then(|annotations| annotations.read_only_hint)
        .unwrap_or(false)
}

fn response_details(
    content: &MessageContent,
    counter: &TokenCounter,
) -> (bool, Option<String>, usize) {
    let MessageContent::ToolResponse(response) = content else {
        return (false, None, 0);
    };
    match &response.tool_result {
        Ok(result) => {
            let is_error = result.is_error.unwrap_or(false);
            let text = content.as_tool_response_text().unwrap_or_default();
            let tokens = if text.is_empty() {
                0
            } else {
                counter.count_tokens(&text)
            };
            (is_error, is_error.then_some(text), tokens)
        }
        Err(error) => {
            let tokens = counter.count_tokens(&error.message);
            (true, Some(error.message.to_string()), tokens)
        }
    }
}

fn provider_message_tokens(message: &Message, counter: &TokenCounter) -> usize {
    let mut tokens = crate::token_counter::TOKENS_PER_MESSAGE;
    for content in &message.content {
        tokens += match content {
            MessageContent::Text(text) => counter.count_tokens(&text.text),
            MessageContent::ToolRequest(request) => match &request.tool_call {
                Ok(call) => counter.count_tokens(&format!(
                    "{}:{}:{:?}",
                    request.id, call.name, call.arguments
                )),
                Err(_) => 0,
            },
            MessageContent::ToolResponse(response) => match &response.tool_result {
                Ok(_) => counter.count_tokens(&content.as_tool_response_text().unwrap_or_default()),
                Err(error) => counter.count_tokens(&error.message),
            },
            _ => 0,
        };
    }
    tokens
}

fn extract_targets(arguments: Option<&JsonObject>) -> Vec<String> {
    let Some(arguments) = arguments else {
        return Vec::new();
    };
    let mut targets = Vec::new();
    for (key, value) in arguments {
        let lower = key.to_ascii_lowercase();
        let is_path_key = lower.contains("path") || lower.contains("file") || lower.contains("dir");
        if !is_path_key {
            continue;
        }
        match value {
            serde_json::Value::String(text) => targets.push(text.clone()),
            serde_json::Value::Array(items) => {
                for item in items {
                    if let Some(text) = item.as_str() {
                        targets.push(text.to_string());
                    }
                }
            }
            _ => {}
        }
    }
    let mut seen = HashSet::new();
    targets
        .into_iter()
        .filter(|target| !target.trim().is_empty() && seen.insert(target.clone()))
        .take(5)
        .map(|target| target.replace('\\', "/"))
        .collect()
}

fn format_placeholder(
    name: &str,
    read_only: bool,
    targets: &[String],
    is_error: bool,
    error_message: Option<&str>,
    tokens_saved: usize,
) -> String {
    let mut fields = vec![
        name.to_string(),
        if read_only {
            "read-only".to_string()
        } else {
            "changing".to_string()
        },
    ];
    if !targets.is_empty() {
        fields.push(targets.join(", "));
    }
    if is_error {
        let message = error_message
            .map(|message| {
                let mut compact = message.split_whitespace().collect::<Vec<_>>().join(" ");
                for prefix in ["Error:", "error:"] {
                    if let Some(rest) = compact.strip_prefix(prefix) {
                        compact = rest.trim().to_string();
                        break;
                    }
                }
                if compact.is_empty() {
                    "error".to_string()
                } else if compact.chars().count() > 100 {
                    format!("{}...", compact.chars().take(100).collect::<String>())
                } else {
                    compact
                }
            })
            .unwrap_or_else(|| "error".to_string());
        fields.push(format!("error: {message}"));
    } else {
        fields.push("success".to_string());
    }
    fields.push(format!("{tokens_saved} tokens saved"));
    format!("Tool call and result omitted: {}.", fields.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::model::{CallToolRequestParams, ToolAnnotations};
    use rmcp::object;

    fn counter() -> TokenCounter {
        futures::executor::block_on(crate::token_counter::create_token_counter()).unwrap()
    }

    fn tool(name: &str, read_only: bool) -> Tool {
        Tool::new(name.to_string(), String::new(), object!({"type": "object"}))
            .annotate(ToolAnnotations::new().read_only(read_only))
    }

    fn call(name: &str, arguments: serde_json::Value) -> CallToolRequestParams {
        CallToolRequestParams::new(name.to_string())
            .with_arguments(arguments.as_object().unwrap().clone())
    }

    fn response_text(content: &str) -> CallToolResult {
        CallToolResult::success(vec![ContentBlock::Text(TextContent::new(content))])
    }

    #[test]
    fn leaves_short_history_untouched_until_savings_outweigh_kept_window() {
        let counter = counter();
        let tools = vec![tool("read_file", true)];
        let mut messages = Vec::new();
        for index in 0..4 {
            let id = format!("call-{index}");
            messages.push(Message::assistant().with_tool_request(
                id.clone(),
                Ok(call(
                    "read_file",
                    serde_json::json!({"path": format!("src/{index}.rs")}),
                )),
            ));
            messages
                .push(Message::user().with_tool_response(id, Ok(response_text("small result"))));
        }

        let settings = ToolCallPlaceholderSettings {
            keep: 1,
            ..Default::default()
        };
        let state = ToolCallPlaceholderState::default();
        assert!(
            advance_tool_call_placeholders(&state, &messages, &tools, &settings, &counter)
                .is_none()
        );

        messages[1] = Message::user()
            .with_tool_response("call-0", Ok(response_text(&"line of output\n".repeat(300))));
        let next = advance_tool_call_placeholders(&state, &messages, &tools, &settings, &counter)
            .expect("batch should trigger");
        assert!(next.placeholders.contains_key("call-0"));
        assert!(!next.placeholders.contains_key("call-3"));
    }

    #[test]
    fn placeholder_is_stable_and_keeps_pair_relationship() {
        let counter = counter();
        let tools = vec![tool("apply_patch", false)];
        let mut messages = vec![
            Message::assistant().with_tool_request(
                "call-0",
                Ok(call(
                    "apply_patch",
                    serde_json::json!({"path": "src/main.rs", "patch": "x".repeat(4000)}),
                )),
            ),
            Message::user().with_tool_response(
                "call-0",
                Ok(CallToolResult::error(vec![ContentBlock::Text(
                    TextContent::new("Error: unexpected indent"),
                )])),
            ),
            Message::assistant().with_tool_request(
                "call-1",
                Ok(call(
                    "apply_patch",
                    serde_json::json!({"path": "src/lib.rs", "patch": "y".repeat(100)}),
                )),
            ),
            Message::user().with_tool_response("call-1", Ok(response_text("ok"))),
        ];

        let settings = ToolCallPlaceholderSettings {
            keep: 1,
            min_ratio: 0.0,
        };
        let state = advance_tool_call_placeholders(
            &ToolCallPlaceholderState::default(),
            &messages,
            &tools,
            &settings,
            &counter,
        )
        .unwrap();
        apply_tool_call_placeholders(&mut messages, &state);

        let first_request = messages[0].content[0].as_tool_request().unwrap();
        assert_eq!(
            first_request.tool_call.as_ref().unwrap().arguments,
            Some(omitted_arguments())
        );
        let first_text = messages[1].content[0].as_tool_response_text().unwrap();
        assert!(first_text.starts_with("Tool call and result omitted: apply_patch, changing, src/main.rs, error: unexpected indent, "));
        assert!(first_text.ends_with("tokens saved."));
        assert!(messages[1].content[0]
            .as_tool_response()
            .unwrap()
            .tool_result
            .as_ref()
            .unwrap()
            .is_error
            .unwrap());

        let second_request = messages[2].content[0].as_tool_request().unwrap();
        assert!(second_request
            .tool_call
            .as_ref()
            .unwrap()
            .arguments
            .as_ref()
            .unwrap()
            .contains_key("patch"));

        let mut again = messages.clone();
        apply_tool_call_placeholders(&mut again, &state);
        assert_eq!(messages, again);
    }

    #[test]
    fn read_only_is_classified_from_tool_annotations() {
        let counter = counter();
        let tools = vec![tool("read_file", true), tool("write", false)];
        let mut messages = vec![Message::assistant()
            .with_tool_request(
                "call-0",
                Ok(call("read_file", serde_json::json!({"path": "src/a.rs"}))),
            )
            .with_tool_response("call-0", Ok(response_text(&"a".repeat(4000))))
            .with_tool_request(
                "call-1",
                Ok(call("write", serde_json::json!({"path": "src/b.rs"}))),
            )
            .with_tool_response("call-1", Ok(response_text("ok")))];
        let settings = ToolCallPlaceholderSettings {
            keep: 0,
            min_ratio: 0.0,
        };
        let state = advance_tool_call_placeholders(
            &ToolCallPlaceholderState::default(),
            &messages,
            &tools,
            &settings,
            &counter,
        )
        .unwrap();
        apply_tool_call_placeholders(&mut messages, &state);
        assert!(messages[0].content[1]
            .as_tool_response_text()
            .unwrap()
            .contains("read_file, read-only, src/a.rs, success"));
    }
    #[test]
    fn near_compaction_guard_stops_advances_close_to_the_limit() {
        assert!(is_near_compaction(Some(107_181), 131_072, 0.8));
        assert!(is_near_compaction(Some(25_789), 32_768, 0.8));
        assert!(!is_near_compaction(Some(37_176), 65_536, 0.8));
        assert!(!is_near_compaction(Some(45_056), 65_536, 0.8));
        assert!(!is_near_compaction(None, 65_536, 0.8));
        assert!(!is_near_compaction(Some(60_000), 65_536, 1.0));
        assert!(!is_near_compaction(Some(60_000), 0, 0.8));
    }
}
