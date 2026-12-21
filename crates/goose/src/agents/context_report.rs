use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use anyhow::Result;
use rmcp::model::{Role, Tool};
use tokio_util::sync::CancellationToken;

pub use goose_acp_types::custom_requests::{
    ContextCategory, ContextPart, ContextReportModel, ContextReportResponse, ContextSegment,
};

use crate::agents::extension_manager::get_tool_owner;
use crate::agents::tool_call_placeholders::{
    advance_tool_call_placeholders, apply_tool_call_placeholders, is_near_compaction,
    ToolCallPlaceholderSettings, ToolCallPlaceholderState,
};
use crate::agents::{PromptManager, SessionConfig, StateMachineServices};
use crate::conversation::message::{Message, MessageContent};
use crate::conversation::{
    effective_role, fix_conversation, merge_consecutive_messages_for_request, Conversation,
};
use crate::providers::toolshim::{
    convert_tool_messages_to_text, format_tool_info, modify_system_prompt_for_tool_json,
    toolshim_system_prompt_appendix,
};
use crate::session::extension_data::ExtensionState;
use crate::token_counter::{TokenCounter, TOKENS_PER_MESSAGE};

const MAX_PREVIEW_CHARS: usize = 2_000;

fn preview(text: &str) -> String {
    let count = text.chars().count();
    if count <= MAX_PREVIEW_CHARS {
        return text.to_string();
    }
    let kept: String = text.chars().take(MAX_PREVIEW_CHARS).collect();
    format!("{kept}… (+{} more chars)", count - MAX_PREVIEW_CHARS)
}

pub(super) const NEXT_PROMPT_STAND_IN: &str = "[next user prompt]";

/// A stand-in keeps the last assistant reply from looking like a dangling
/// message while the next request is repaired, then disappears from the report.
fn next_request_messages(persisted: &Conversation) -> Vec<Message> {
    let mut messages = persisted.agent_visible_messages();
    messages.push(Message::user().with_text(NEXT_PROMPT_STAND_IN));
    let (fixed, _) = fix_conversation(Conversation::new_unvalidated(messages));
    let mut messages: Vec<Message> = fixed.into_iter().collect();
    if let Some(last) = messages.last_mut() {
        if matches!(
            last.content.last(),
            Some(MessageContent::Text(text)) if text.text == NEXT_PROMPT_STAND_IN
        ) {
            last.content.pop();
        }
        if last.content.is_empty() {
            messages.pop();
        }
    }
    messages
}

fn text_segment(
    category: ContextCategory,
    label: impl Into<String>,
    source: Option<String>,
    text: &str,
    token_counter: &TokenCounter,
) -> ContextSegment {
    ContextSegment {
        category,
        label: label.into(),
        source,
        token_count: token_counter.count_tokens(text) as u64,
        content_preview: Some(preview(text)),
        parts: Vec::new(),
    }
}

impl StateMachineServices {
    pub(crate) async fn estimate_context_tokens(self: &Arc<Self>, session_id: &str) -> Option<u64> {
        let token_counter = crate::token_counter::create_token_counter().await.ok()?;
        self.build_context_report(session_id, &token_counter)
            .await
            .ok()
            .map(|report| report.total_tokens)
    }

    pub async fn build_context_report(
        self: &Arc<Self>,
        session_id: &str,
        token_counter: &TokenCounter,
    ) -> Result<ContextReportResponse> {
        let session = self.session_manager.get_session(session_id, true).await?;
        let provider = self.provider(session_id).await?;
        let model_config = self.effective_model_config_for_session(session_id).await?;
        let context_limit =
            crate::context_limit::get_context_limit(provider.as_ref(), &model_config.model_name)
                .await
                .unwrap_or_else(|_| model_config.context_limit());
        let model = ContextReportModel {
            provider: session.provider_name.clone(),
            model_name: model_config.model_name.clone(),
            context_limit: context_limit as u64,
        };
        if provider.manages_own_context() {
            return Ok(ContextReportResponse {
                model,
                provider_manages_context: true,
                ..Default::default()
            });
        }
        let persisted = session
            .conversation
            .clone()
            .unwrap_or_else(Conversation::empty);

        let (session, lease) = self.current_session_snapshot(&session).await?;
        let code_execution_active = {
            #[cfg(feature = "code-mode")]
            {
                lease.is_enabled(crate::agents::platform_extensions::code_execution::EXTENSION_NAME)
            }
            #[cfg(not(feature = "code-mode"))]
            {
                false
            }
        };
        let tool_snapshot = Arc::new(std::sync::Mutex::new(Some(Arc::new(lease))));

        let mut next_messages = session
            .conversation
            .clone()
            .unwrap_or_else(Conversation::empty)
            .into_iter()
            .collect::<Vec<_>>();
        next_messages.push(Message::user().with_text(NEXT_PROMPT_STAND_IN));
        let next_conversation = Conversation::new_unvalidated(next_messages);
        let machine = self
            .create_state_machine_with_lease(
                provider.clone(),
                model_config.clone(),
                context_limit,
                SessionConfig {
                    id: session.id.clone(),
                    schedule_id: session.schedule_id.clone(),
                    max_turns: None,
                },
                CancellationToken::new(),
                self.runtime.steer_queue(session_id),
                tool_snapshot,
            )
            .await?;
        let input = machine
            .collect_inference_input(&session, &next_conversation)
            .await?;
        if session.goose_mode == crate::config::GooseMode::SmartApprove {
            self.tool_inspection_manager
                .apply_tool_annotations(&input.tools);
        }
        let tools = crate::agents::reply_parts::prepare_inference_tools(
            input.tools,
            code_execution_active,
            session.goose_mode,
            &self.tool_inspection_manager,
        );
        let prompt = PromptManager::new().build_system_prompt_parts(
            &session,
            input.prompt_parts,
            session.goose_mode,
        )?;
        let turn_context = crate::agents::moim::turn_context_event(
            &session.working_dir,
            Some(context_limit),
            input.moim_parts,
            chrono::Local::now(),
        );
        let toolshim = model_config.toolshim;

        let mut system_prompt = prompt.join();
        if toolshim {
            system_prompt = modify_system_prompt_for_tool_json(&system_prompt, &tools);
        }

        let mut messages = next_request_messages(&persisted);
        // The prompt that will follow is unknown, but the turn-context event
        // appended after it is not.
        messages.extend(turn_context);
        let mut request_message_list = merge_consecutive_messages_for_request(messages.clone());
        if let Some(settings) =
            self.tool_call_placeholder_settings(provider.as_ref(), &model_config)
        {
            let placeholder_state =
                ToolCallPlaceholderState::from_extension_data(&session.extension_data)
                    .unwrap_or_default();
            apply_placeholders_for_next_request(
                &mut messages,
                &mut request_message_list,
                placeholder_state,
                &settings,
                &tools,
                token_counter,
                session.usage.total_tokens,
                context_limit,
            );
        }
        let messages = Conversation::new_unvalidated(messages);
        let (request_tools, request_messages, counted_messages) = if toolshim {
            (
                Vec::new(),
                convert_tool_messages_to_text(&request_message_list),
                convert_tool_messages_to_text(messages.messages()),
            )
        } else {
            (
                tools.clone(),
                Conversation::new_unvalidated(request_message_list),
                messages.clone(),
            )
        };
        let request_tokens = token_counter.count_chat_tokens(
            &system_prompt,
            request_messages.messages(),
            &request_tools,
        ) as u64;
        let auto_compaction_pending = crate::context_mgmt::check_if_compaction_needed(
            provider.as_ref(),
            &persisted,
            None,
            &session,
            Some(request_tokens as usize),
        )
        .await?;

        let mut segments = Vec::new();
        segments.push(text_segment(
            ContextCategory::SystemPrompt,
            "Base system prompt",
            Some(if prompt.base_is_override {
                "override".to_string()
            } else {
                "prompts/system.md".to_string()
            }),
            &prompt.base,
            token_counter,
        ));
        for (key, value) in &prompt.extras {
            let (category, label, source) = extra_descriptor(key);
            segments.push(text_segment(category, label, source, value, token_counter));
        }
        if toolshim {
            segments.push(toolshim_tool_segment(&tools, token_counter));
        } else {
            segments.extend(tool_segments(&tools, token_counter));
        }
        segments.extend(message_segments(
            messages.messages(),
            counted_messages.messages(),
            token_counter,
        ));

        // Tokenizing the rows one by one is not additive with tokenizing the
        // joined request: a positive residual is the overhead row, a negative
        // one comes off the prompt rows, so the rows always sum to the request.
        let attributed: u64 = segments.iter().map(|segment| segment.token_count).sum();
        if request_tokens > attributed {
            segments.push(ContextSegment {
                category: ContextCategory::SystemPrompt,
                label: "Prompt overhead".to_string(),
                source: None,
                token_count: request_tokens - attributed,
                content_preview: None,
                parts: Vec::new(),
            });
        } else {
            let mut excess = attributed - request_tokens;
            for segment in &mut segments {
                if excess == 0 {
                    break;
                }
                let taken = segment.token_count.min(excess);
                segment.token_count -= taken;
                excess -= taken;
            }
        }

        // The provider-reported usage is what the compact indicator shows and
        // what auto-compaction compares against the threshold. Trailing tool
        // results after the last provider response count toward both.
        let unreported_tool_tokens = if session.usage_estimated {
            0
        } else {
            crate::context_mgmt::unreported_trailing_tool_tokens(&persisted, token_counter)
        };
        let total_tokens = reported_total_tokens(
            session.usage.total_tokens,
            session.usage_estimated,
            request_tokens,
            unreported_tool_tokens,
        );
        rescale_segments(&mut segments, total_tokens);

        Ok(ContextReportResponse {
            model,
            total_tokens,
            segments,
            provider_manages_context: false,
            auto_compaction_pending,
        })
    }
}

/// Reflect the tool-call placeholder pass that `prepare_provider_messages` executes
/// before the next request is sent, without persisting the simulated advance.
#[allow(clippy::too_many_arguments)]
fn apply_placeholders_for_next_request(
    messages: &mut [Message],
    request_messages: &mut [Message],
    state: ToolCallPlaceholderState,
    settings: &ToolCallPlaceholderSettings,
    tools: &[Tool],
    token_counter: &TokenCounter,
    reported_tokens: Option<i64>,
    context_limit: usize,
) -> ToolCallPlaceholderState {
    let mut state = state;
    let compaction_threshold = crate::context_mgmt::auto_compact_threshold(context_limit);
    if !is_near_compaction(reported_tokens, context_limit, compaction_threshold) {
        if let Some(next) =
            advance_tool_call_placeholders(&state, request_messages, tools, settings, token_counter)
        {
            state = next;
        }
    }
    apply_tool_call_placeholders(request_messages, &state);
    apply_tool_call_placeholders(messages, &state);
    state
}

/// Compute the total context size from persistent usage and any tokens that
/// appeared after the latest provider response. Local estimates already cover
/// the whole visible conversation, so they do not get trailing tokens added.
fn reported_total_tokens(
    session_tokens: Option<i64>,
    usage_estimated: bool,
    request_tokens: u64,
    unreported_tool_tokens: u64,
) -> u64 {
    if usage_estimated {
        return request_tokens;
    }
    match session_tokens.filter(|&tokens| tokens > 0) {
        Some(tokens) if request_tokens > 0 => {
            (tokens as u64).saturating_add(unreported_tool_tokens)
        }
        _ => request_tokens,
    }
}

/// Scale every segment (and its parts) proportionally so the segments sum to
/// `total`, using the largest-remainder method for an exact, stable split.
fn rescale_segments(segments: &mut [ContextSegment], total: u64) {
    let current: u64 = segments.iter().map(|segment| segment.token_count).sum();
    let scaled_tokens: Vec<u64> = if current == 0 {
        vec![0; segments.len()]
    } else if current == total {
        segments.iter().map(|segment| segment.token_count).collect()
    } else {
        let weights: Vec<u64> = segments.iter().map(|segment| segment.token_count).collect();
        allocate_proportionally(&weights, total)
    };
    for (segment, scaled) in segments.iter_mut().zip(scaled_tokens) {
        let old_tokens = segment.token_count;
        segment.token_count = scaled;
        if segment.parts.is_empty() {
            continue;
        }
        if old_tokens == 0 || scaled == 0 {
            for part in &mut segment.parts {
                part.token_count = 0;
            }
            continue;
        }
        let part_weights: Vec<u64> = segment.parts.iter().map(|part| part.token_count).collect();
        let part_total: u64 = part_weights.iter().sum();
        let part_target =
            ((part_total as f64 * scaled as f64 / old_tokens as f64).round() as u64).min(scaled);
        for (part, tokens) in segment
            .parts
            .iter_mut()
            .zip(allocate_proportionally(&part_weights, part_target))
        {
            part.token_count = tokens;
        }
    }
}

/// Split `total` across `weights` in proportion to each weight.
fn allocate_proportionally(weights: &[u64], total: u64) -> Vec<u64> {
    let weight_sum: u64 = weights.iter().sum();
    if weight_sum == 0 {
        return vec![0; weights.len()];
    }
    let mut allocations = Vec::with_capacity(weights.len());
    let mut remainders = Vec::with_capacity(weights.len());
    let mut assigned = 0u64;
    for (index, &weight) in weights.iter().enumerate() {
        let exact = weight as f64 * total as f64 / weight_sum as f64;
        let floor = exact.floor() as u64;
        assigned += floor;
        allocations.push(floor);
        remainders.push((index, exact - floor as f64));
    }
    remainders.sort_by(|left, right| {
        right
            .1
            .partial_cmp(&left.1)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let mut leftover = total.saturating_sub(assigned);
    for (index, _) in remainders {
        if leftover == 0 {
            break;
        }
        if weights[index] == 0 {
            continue;
        }
        allocations[index] += 1;
        leftover -= 1;
    }
    allocations
}

fn extra_descriptor(key: &str) -> (ContextCategory, String, Option<String>) {
    if key == "hints" {
        (
            ContextCategory::AdditionalInstructions,
            "Hint files".to_string(),
            None,
        )
    } else if key == "extensions" {
        (
            ContextCategory::ExtensionInstructions,
            "Extensions".to_string(),
            None,
        )
    } else if let Some(name) = key.strip_prefix("extension:") {
        (
            ContextCategory::ExtensionInstructions,
            name.to_string(),
            None,
        )
    } else {
        (
            ContextCategory::AdditionalInstructions,
            key.to_string(),
            None,
        )
    }
}

fn tool_content(tool: &Tool) -> String {
    serde_json::to_string_pretty(&serde_json::json!({
        "name": tool.name,
        "description": tool.description,
        "inputSchema": tool.input_schema,
    }))
    .unwrap_or_default()
}

/// Tools are counted in request order as marginal additions to a growing
/// prefix so the parts sum to exactly what `count_tokens_for_tools` charges
/// the request; owners appear in the order their first tool does.
fn tool_segments(tools: &[Tool], token_counter: &TokenCounter) -> Vec<ContextSegment> {
    let mut segments: Vec<ContextSegment> = Vec::new();
    let mut segment_by_owner: HashMap<String, usize> = HashMap::new();
    let mut cumulative: Vec<Tool> = Vec::with_capacity(tools.len());
    let mut cumulative_tokens = 0usize;
    for tool in tools {
        let before = cumulative_tokens;
        cumulative.push(tool.clone());
        cumulative_tokens = token_counter.count_tokens_for_tools(&cumulative);
        let part = ContextPart {
            label: tool.name.to_string(),
            source: None,
            token_count: (cumulative_tokens - before) as u64,
            content_preview: Some(preview(&tool_content(tool))),
        };
        let owner = get_tool_owner(tool).unwrap_or_else(|| "ungrouped".to_string());
        let index = *segment_by_owner.entry(owner.clone()).or_insert_with(|| {
            segments.push(ContextSegment {
                category: ContextCategory::ToolDefinitions,
                label: owner,
                source: None,
                token_count: 0,
                content_preview: None,
                parts: Vec::new(),
            });
            segments.len() - 1
        });
        segments[index].token_count += part.token_count;
        segments[index].parts.push(part);
    }
    for segment in &mut segments {
        segment.source = Some(format!("{} tools", segment.parts.len()));
    }
    segments
}

fn toolshim_tool_segment(tools: &[Tool], token_counter: &TokenCounter) -> ContextSegment {
    let mut cumulative: Vec<Tool> = Vec::with_capacity(tools.len());
    let mut appendix = toolshim_system_prompt_appendix(&cumulative);
    let mut cumulative_tokens = token_counter.count_tokens(&appendix);

    let mut parts = Vec::with_capacity(tools.len() + 1);
    parts.push(ContextPart {
        label: "Tool calling instructions".to_string(),
        source: None,
        token_count: cumulative_tokens as u64,
        content_preview: Some(preview(&appendix)),
    });
    for tool in tools {
        cumulative.push(tool.clone());
        appendix = toolshim_system_prompt_appendix(&cumulative);
        let before = cumulative_tokens;
        cumulative_tokens = token_counter.count_tokens(&appendix);
        parts.push(ContextPart {
            label: tool.name.to_string(),
            source: None,
            token_count: (cumulative_tokens - before) as u64,
            content_preview: Some(preview(&format_tool_info(std::slice::from_ref(tool)))),
        });
    }

    ContextSegment {
        category: ContextCategory::ToolDefinitions,
        label: "Toolshim tool instructions".to_string(),
        source: Some(format!("{} tools", tools.len())),
        token_count: cumulative_tokens as u64,
        content_preview: None,
        parts,
    }
}

fn message_text(message: &Message) -> String {
    message
        .content
        .iter()
        .filter_map(|content| {
            if let Some(text) = content.as_text() {
                Some(text.to_string())
            } else if let Some(request) = content.as_tool_request() {
                request.tool_call.as_ref().ok().map(|call| {
                    format!(
                        "{}({})",
                        call.name,
                        serde_json::to_string(&call.arguments).unwrap_or_default()
                    )
                })
            } else {
                content.as_tool_response_text()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum MessageKind {
    TurnContext,
    CompactionSummary,
    User,
    Assistant,
    ToolCalls,
    ToolResults,
}

impl MessageKind {
    fn classify(message: &Message) -> Self {
        if message.is_turn_context() {
            MessageKind::TurnContext
        } else if crate::context_mgmt::is_compaction_summary(message) {
            MessageKind::CompactionSummary
        } else if message
            .content
            .iter()
            .any(|c| c.as_tool_response().is_some())
        {
            MessageKind::ToolResults
        } else if message
            .content
            .iter()
            .any(|c| c.as_tool_request().is_some())
        {
            MessageKind::ToolCalls
        } else if message.role == Role::Assistant {
            MessageKind::Assistant
        } else {
            MessageKind::User
        }
    }

    fn category(self) -> ContextCategory {
        match self {
            MessageKind::TurnContext => ContextCategory::TurnContext,
            MessageKind::CompactionSummary => ContextCategory::CompactionSummary,
            _ => ContextCategory::Messages,
        }
    }

    fn label(self) -> &'static str {
        match self {
            MessageKind::TurnContext => "Turn context",
            MessageKind::CompactionSummary => "Conversation summary",
            MessageKind::User => "User messages",
            MessageKind::Assistant => "Assistant messages",
            MessageKind::ToolCalls => "Tool calls",
            MessageKind::ToolResults => "Tool results",
        }
    }
}

/// Splits on `##` headings outside fenced blocks, since code samples can
/// contain heading lines.
fn summary_sections(text: &str) -> Vec<(String, String)> {
    let mut sections: Vec<(String, String)> = Vec::new();
    let mut open_fence: Option<usize> = None;

    for line in text.lines() {
        let backticks = line.trim_start().chars().take_while(|c| *c == '`').count();
        match open_fence {
            Some(len) if backticks >= len => open_fence = None,
            Some(_) => {}
            None if backticks >= 3 => open_fence = Some(backticks),
            None => {
                if let Some(heading) = line.strip_prefix("## ") {
                    sections.push((heading.trim().to_string(), String::new()));
                    continue;
                }
            }
        }
        if let Some((_, body)) = sections.last_mut() {
            body.push_str(line);
            body.push('\n');
        }
    }

    sections.retain_mut(|(_, body)| {
        *body = body.trim().to_string();
        !body.is_empty()
    });
    sections
}

/// `counted_messages` is `messages` after any toolshim conversion, so previews
/// come from the original while token counts come from what is sent.
fn message_segments(
    messages: &[Message],
    counted_messages: &[Message],
    token_counter: &TokenCounter,
) -> Vec<ContextSegment> {
    let mut grouped: BTreeMap<MessageKind, Vec<(ContextPart, String)>> = BTreeMap::new();
    for (index, message) in messages.iter().enumerate() {
        let counted = counted_messages.get(index).unwrap_or(message);
        let kind = MessageKind::classify(message);
        let text = message_text(message);
        // The request merges same-role neighbours into one message, which pays
        // the per-message framing once; charge the follow-on messages only for
        // their content so the rows sum to what the request pays.
        let merged_into_previous = index
            .checked_sub(1)
            .is_some_and(|previous| effective_role(&messages[previous]) == effective_role(message));
        let mut token_count = token_counter.count_message_tokens(counted);
        if merged_into_previous {
            token_count -= TOKENS_PER_MESSAGE;
        }
        let part = ContextPart {
            label: format!("#{}", index + 1),
            source: None,
            token_count: token_count as u64,
            content_preview: Some(preview(&text)),
        };
        grouped.entry(kind).or_default().push((part, text));
    }

    grouped
        .into_iter()
        .map(|(kind, parts)| {
            let token_count = parts.iter().map(|(part, _)| part.token_count).sum();
            let parts = match (kind, parts.as_slice()) {
                (MessageKind::CompactionSummary, [(_, text)]) => {
                    compaction_summary_parts(text, token_counter)
                        .unwrap_or_else(|| parts.into_iter().map(|(part, _)| part).collect())
                }
                _ => parts.into_iter().map(|(part, _)| part).collect(),
            };
            ContextSegment {
                category: kind.category(),
                label: kind.label().to_string(),
                source: None,
                token_count,
                content_preview: None,
                parts,
            }
        })
        .collect()
}

/// Section counts are measured on the text alone, so they sum to just under
/// the segment, which also carries the message framing.
fn compaction_summary_parts(
    summary: &str,
    token_counter: &TokenCounter,
) -> Option<Vec<ContextPart>> {
    let sections = summary_sections(summary);
    if sections.is_empty() {
        return None;
    }
    Some(
        sections
            .into_iter()
            .map(|(heading, body)| ContextPart {
                label: heading,
                source: None,
                token_count: token_counter.count_tokens(&body) as u64,
                content_preview: Some(preview(&body)),
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation::message::MessageMetadata;
    use std::sync::Arc;

    fn test_tool(name: &str, owner: Option<&str>) -> Tool {
        let mut tool = Tool::new(
            name.to_string(),
            format!("{name} does a thing."),
            Arc::new(rmcp::object!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "File path to operate on." },
                    "mode": { "type": "string", "enum": ["read", "write"] }
                }
            })),
        );
        if let Some(owner) = owner {
            tool.meta = Some(rmcp::model::MetaObject(
                rmcp::object!({ "goose_extension": owner }),
            ));
        }
        tool
    }

    fn part_total(segment: &ContextSegment) -> u64 {
        segment.parts.iter().map(|part| part.token_count).sum()
    }

    #[tokio::test]
    async fn tool_segments_account_for_every_tool_token_exactly() {
        let token_counter = TokenCounter::new().await.unwrap();
        let tools = vec![
            test_tool("orphan", None),
            test_tool("beta__search", Some("beta")),
            test_tool("alpha__read", Some("alpha")),
            test_tool("beta__write", Some("beta")),
            test_tool("alpha__write", Some("alpha")),
        ];

        let segments = tool_segments(&tools, &token_counter);

        let owners: Vec<&str> = segments
            .iter()
            .map(|segment| segment.label.as_str())
            .collect();
        assert_eq!(owners, ["ungrouped", "beta", "alpha"]);
        assert_eq!(segments[1].parts.len(), 2);
        for segment in &segments {
            assert_eq!(segment.category, ContextCategory::ToolDefinitions);
            assert_eq!(segment.token_count, part_total(segment));
        }
        let segment_total: u64 = segments.iter().map(|segment| segment.token_count).sum();
        assert_eq!(
            segment_total,
            token_counter.count_tokens_for_tools(&tools) as u64
        );
    }

    const RENDERED_SUMMARY: &str = "# Conversation Summary

## User Intent
- Fix the parser bug

## Files + Code
### src/parser.rs
Fixed off-by-one in scan loop
````
## heading inside a fence
fn scan() {}
````

## Next Step
Finish the regression test
";

    #[test]
    fn estimated_usage_does_not_add_trailing_tokens() {
        assert_eq!(reported_total_tokens(Some(500), true, 900, 40), 900);
        assert_eq!(reported_total_tokens(Some(0), true, 900, 40), 900);
        assert_eq!(reported_total_tokens(Some(500), false, 900, 40), 540);
    }

    #[test]
    fn extension_extras_report_as_extension_instructions() {
        // Instructions can carry their own markdown headings, so the key is
        // what names the extension.
        assert_eq!(
            extra_descriptor("extension:autovisualiser"),
            (
                ContextCategory::ExtensionInstructions,
                "autovisualiser".to_string(),
                None
            )
        );
        assert_eq!(
            extra_descriptor("recipe"),
            (
                ContextCategory::AdditionalInstructions,
                "recipe".to_string(),
                None
            )
        );
    }

    #[tokio::test]
    async fn message_segments_group_by_kind_and_sum_to_the_messages() {
        let token_counter = TokenCounter::new().await.unwrap();
        let messages = vec![
            Message::user()
                .with_text(RENDERED_SUMMARY)
                .with_metadata(MessageMetadata::agent_only().with_compaction_summary()),
            Message::assistant().with_text("continuing where we left off"),
            Message::user().with_text("now add the test"),
            Message::user()
                .with_text("<turn-context>\n<current-time>now</current-time>\n</turn-context>")
                .with_metadata(MessageMetadata::agent_only().with_turn_context()),
            Message::assistant().with_tool_request(
                "call_1",
                Ok(rmcp::model::CallToolRequestParams::new("read_file")
                    .with_arguments(rmcp::object!({"path": "a.txt"}))),
            ),
            Message::user().with_tool_response(
                "call_1",
                Ok(rmcp::model::CallToolResult::success(vec![
                    rmcp::model::ContentBlock::text("file contents"),
                ])),
            ),
        ];

        let segments = message_segments(&messages, &messages, &token_counter);

        let labels: Vec<&str> = segments
            .iter()
            .map(|segment| segment.label.as_str())
            .collect();
        assert_eq!(
            labels,
            vec![
                "Turn context",
                "Conversation summary",
                "User messages",
                "Assistant messages",
                "Tool calls",
                "Tool results",
            ]
        );
        let summary = &segments[1];
        assert_eq!(summary.category, ContextCategory::CompactionSummary);
        let headings: Vec<&str> = summary
            .parts
            .iter()
            .map(|part| part.label.as_str())
            .collect();
        assert_eq!(headings, vec!["User Intent", "Files + Code", "Next Step"]);
        assert!(summary.parts[1]
            .content_preview
            .as_deref()
            .unwrap()
            .contains("## heading inside a fence"));
        assert!(part_total(summary) <= summary.token_count);
        assert_eq!(segments[0].category, ContextCategory::TurnContext);
        assert_eq!(segments[2].category, ContextCategory::Messages);
        assert!(segments[4].parts[0]
            .content_preview
            .as_deref()
            .unwrap()
            .contains("read_file"));

        // The prompt and its turn-context event merge into one request message.
        let expected_total: u64 = merge_consecutive_messages_for_request(messages.clone())
            .iter()
            .map(|message| token_counter.count_message_tokens(message) as u64)
            .sum();
        let segment_total: u64 = segments.iter().map(|segment| segment.token_count).sum();
        assert_eq!(segment_total, expected_total);
    }

    #[test]
    fn next_request_keeps_the_last_reply_and_drops_unanswered_tool_requests() {
        let persisted = Conversation::new_unvalidated(vec![
            Message::user().with_text("read a.txt"),
            Message::assistant()
                .with_tool_request(
                    "answered",
                    Ok(rmcp::model::CallToolRequestParams::new("read_file")),
                )
                .with_tool_request(
                    "unanswered",
                    Ok(rmcp::model::CallToolRequestParams::new("read_file")),
                ),
            Message::user().with_tool_response(
                "answered",
                Ok(rmcp::model::CallToolResult::success(vec![
                    rmcp::model::ContentBlock::text("a"),
                ])),
            ),
            Message::assistant().with_text("done"),
        ]);

        let messages = next_request_messages(&persisted);

        assert_eq!(messages.len(), 4);
        let requests: Vec<&str> = messages[1]
            .content
            .iter()
            .filter_map(|content| content.as_tool_request())
            .map(|request| request.id.as_str())
            .collect();
        assert_eq!(requests, ["answered"]);
        assert!(matches!(
            messages[3].content.as_slice(),
            [MessageContent::Text(text)] if text.text == "done"
        ));
    }

    #[test]
    fn next_request_stand_in_leaves_no_trace_in_a_trailing_prompt() {
        let persisted = Conversation::new_unvalidated(vec![
            Message::user().with_text("hello"),
            Message::assistant().with_text("hi"),
            Message::user().with_text("interrupted before a reply"),
        ]);

        let messages = next_request_messages(&persisted);

        assert_eq!(messages.len(), 3);
        assert!(matches!(
            messages[2].content.as_slice(),
            [MessageContent::Text(text)] if text.text == "interrupted before a reply"
        ));
    }

    #[tokio::test]
    async fn next_request_report_applies_tool_call_placeholders_without_persisting() {
        let token_counter = TokenCounter::new().await.unwrap();
        let big = "lorem ipsum dolor sit amet ".repeat(2000);
        let mut messages = vec![
            Message::user().with_text("run it"),
            Message::assistant().with_tool_request(
                "call_1",
                Ok(rmcp::model::CallToolRequestParams::new("read_file")
                    .with_arguments(rmcp::object!({"path": "/a.txt", "extra": big}))),
            ),
            Message::user().with_tool_response(
                "call_1",
                Ok(rmcp::model::CallToolResult::success(vec![
                    rmcp::model::ContentBlock::text(big.clone()),
                ])),
            ),
            Message::assistant().with_text("done"),
        ];
        let mut request_messages = merge_consecutive_messages_for_request(messages.clone());
        let before: u64 = message_segments(&messages, &messages, &token_counter)
            .iter()
            .map(|segment| segment.token_count)
            .sum();

        let state = apply_placeholders_for_next_request(
            &mut messages,
            &mut request_messages,
            ToolCallPlaceholderState::default(),
            &ToolCallPlaceholderSettings {
                keep: 0,
                min_ratio: 0.0,
            },
            &[test_tool("read_file", None)],
            &token_counter,
            None,
            1_000_000,
        );

        assert!(!state.placeholders.is_empty());
        let after: u64 = message_segments(&messages, &messages, &token_counter)
            .iter()
            .map(|segment| segment.token_count)
            .sum();
        assert!(
            after < before / 2,
            "placeholders should shrink {before} -> {after}"
        );
        assert!(!message_text(&messages[1]).contains("lorem ipsum"));
        assert!(message_text(&messages[2]).contains("Tool call and result omitted"));
        assert!(message_text(&request_messages[2]).contains("Tool call and result omitted"));
    }

    #[tokio::test]
    async fn report_segments_rescale_to_reported_usage() {
        let token_counter = TokenCounter::new().await.unwrap();
        let messages = vec![Message::user().with_text("hello world ".repeat(200))];
        let mut segments = message_segments(&messages, &messages, &token_counter);
        let raw: u64 = segments.iter().map(|segment| segment.token_count).sum();

        rescale_segments(&mut segments, 221_000);

        assert!(raw < 221_000);
        assert_eq!(
            segments
                .iter()
                .map(|segment| segment.token_count)
                .sum::<u64>(),
            221_000
        );
        for segment in &segments {
            assert!(part_total(segment) <= segment.token_count);
        }
    }

    #[tokio::test]
    async fn rescaling_to_a_tiny_total_zeroes_segment_parts() {
        let token_counter = TokenCounter::new().await.unwrap();
        let messages = vec![
            Message::user().with_text("hello world ".repeat(50)),
            Message::assistant().with_text("reply text ".repeat(50)),
        ];
        let mut segments = message_segments(&messages, &messages, &token_counter);
        assert!(segments.len() >= 2);

        rescale_segments(&mut segments, 1);

        assert_eq!(
            segments
                .iter()
                .map(|segment| segment.token_count)
                .sum::<u64>(),
            1
        );
        assert!(segments
            .iter()
            .any(|segment| segment.token_count == 0 && !segment.parts.is_empty()));
        for segment in &segments {
            assert!(part_total(segment) <= segment.token_count);
        }
    }

    #[tokio::test]
    async fn matching_total_rescaling_clamps_segment_parts() {
        let token_counter = TokenCounter::new().await.unwrap();
        let messages = vec![
            Message::user().with_text("hello world ".repeat(50)),
            Message::assistant().with_text("reply text ".repeat(50)),
        ];
        let mut segments = message_segments(&messages, &messages, &token_counter);
        segments[0].token_count = 0;
        let total: u64 = segments.iter().map(|segment| segment.token_count).sum();
        assert!(total > 0);

        rescale_segments(&mut segments, total);

        assert!(segments[0].parts.iter().all(|part| part.token_count == 0));
        for segment in &segments {
            assert!(part_total(segment) <= segment.token_count);
        }
    }

    #[test]
    fn proportional_allocation_sums_to_the_target() {
        let allocation = allocate_proportionally(&[3, 1, 0, 6], 10);
        assert_eq!(allocation.iter().sum::<u64>(), 10);
        assert_eq!(allocation[2], 0);
        assert_eq!(allocate_proportionally(&[0, 0], 10), vec![0, 0]);
        assert_eq!(
            allocate_proportionally(&[1, 1, 1], 2).iter().sum::<u64>(),
            2
        );
    }

    #[tokio::test]
    async fn unreported_tool_tokens_counts_results_after_the_last_request() {
        let token_counter = TokenCounter::new().await.unwrap();
        let tool_output = "tool output ".repeat(100);
        let messages = vec![
            Message::user().with_text("run"),
            Message::assistant().with_tool_request(
                "call_1",
                Ok(rmcp::model::CallToolRequestParams::new("read_file")),
            ),
            Message::user().with_tool_response(
                "call_1",
                Ok(rmcp::model::CallToolResult::success(vec![
                    rmcp::model::ContentBlock::text(tool_output),
                ])),
            ),
        ];
        let trailing = Conversation::new_unvalidated(messages.clone());
        let tokens =
            crate::context_mgmt::unreported_trailing_tool_tokens(&trailing, &token_counter);
        assert!(tokens > 50, "expected trailing tool tokens, got {tokens}");

        let mut answered_messages = messages.clone();
        answered_messages.push(Message::assistant().with_text("done"));
        let answered = Conversation::new_unvalidated(answered_messages);
        assert_eq!(
            crate::context_mgmt::unreported_trailing_tool_tokens(&answered, &token_counter),
            0
        );

        let orphan = Conversation::new_unvalidated(vec![messages[2].clone()]);
        let orphan_tokens =
            crate::context_mgmt::unreported_trailing_tool_tokens(&orphan, &token_counter);
        assert!(orphan_tokens > 50);
        let orphan_with_history = Conversation::new_unvalidated(vec![
            Message::user().with_text("user context ".repeat(200)),
            Message::assistant().with_text("assistant response ".repeat(200)),
            messages[2].clone(),
        ]);
        assert_eq!(
            crate::context_mgmt::unreported_trailing_tool_tokens(
                &orphan_with_history,
                &token_counter
            ),
            orphan_tokens
        );

        let steering = Message::user().with_text("lots of steering text ".repeat(200));
        let with_steering =
            Conversation::new_unvalidated(vec![messages[1].clone(), messages[2].clone(), steering]);
        assert!(
            crate::context_mgmt::unreported_trailing_tool_tokens(&with_steering, &token_counter)
                > tokens + 100
        );

        let mut hidden_request = messages[1].clone();
        hidden_request.metadata.agent_visible = false;
        let boundary = Conversation::new_unvalidated(vec![
            messages[0].clone(),
            hidden_request,
            messages[2].clone(),
        ]);
        assert!(
            crate::context_mgmt::unreported_trailing_tool_tokens(&boundary, &token_counter)
                > tokens
        );

        let mut hidden_assistant = Message::assistant().with_text("hidden");
        hidden_assistant.metadata.agent_visible = false;
        let mut with_invisible = messages;
        with_invisible.push(hidden_assistant);
        let invisible_conversation = Conversation::new_unvalidated(with_invisible);
        assert_eq!(
            crate::context_mgmt::unreported_trailing_tool_tokens(
                &invisible_conversation,
                &token_counter
            ),
            tokens
        );
    }
}
