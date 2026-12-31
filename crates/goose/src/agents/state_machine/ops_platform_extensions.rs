use std::sync::{Arc, Mutex};

use anyhow::Result;
use async_trait::async_trait;
use rmcp::model::{CallToolResult, ContentBlock, JsonObject, Tool};

use super::ops_toolcalling::{
    extension_prompt_parts, pending_tool_requests, requests_can_resolve_tools, ToolDisposition,
    ToolExecution,
};
use super::{
    applied, messages_since_kickoff, not_applicable, Emitter, GooseEffect, Operation,
    OperationResult,
};
use crate::agents::platform_extensions::developer::{
    self, image::ImageReadParams, image::ImageTool, parse_args, shell::ShellParams,
    SHELL_TOOL_NAME, VIEW_IMAGE_TOOL_NAME,
};
use crate::agents::tool_execution::ToolCallNotificationEmitter;
use crate::agents::tool_snapshot::ToolSnapshot;
use crate::agents::StateMachineServices;
use crate::conversation::message::Message;
use crate::conversation::Conversation;
use crate::session::Session;

pub(crate) struct PlatformExtensionOperation {
    services: Arc<StateMachineServices>,
    tools: Arc<Mutex<Option<Arc<ToolSnapshot>>>>,
    execution: ToolExecution,
}

impl PlatformExtensionOperation {
    pub(crate) fn new(
        services: Arc<StateMachineServices>,
        tools: Arc<Mutex<Option<Arc<ToolSnapshot>>>>,
    ) -> Self {
        Self {
            services,
            tools,
            execution: ToolExecution::new(),
        }
    }

    async fn run_shell(
        &self,
        session: &Session,
        arguments: Option<JsonObject>,
        emit: &Emitter,
    ) -> CallToolResult {
        let params: ShellParams = match parse_args(arguments) {
            Ok(params) => params,
            Err(error) => return error_result(error),
        };
        let tool = self.services.native_shell_tool(&session.id);
        let (sender, mut receiver) = tokio::sync::mpsc::channel(64);
        let emitter = ToolCallNotificationEmitter::new(sender);
        let future = tool.shell_with_cwd_and_emitter(
            params,
            Some(&session.working_dir),
            Some(&session.id),
            Some(emitter),
            emit.cancel_token().clone(),
        );
        tokio::pin!(future);
        loop {
            tokio::select! {
                result = &mut future => return result,
                Some(notification) = receiver.recv() => {
                    emit.emit(crate::agents::AgentEvent::McpNotification((
                        SHELL_TOOL_NAME.to_string(),
                        notification,
                    )));
                }
            }
        }
    }

    async fn run_view_image(
        &self,
        session: &Session,
        arguments: Option<JsonObject>,
    ) -> CallToolResult {
        let params: ImageReadParams = match parse_args(arguments) {
            Ok(params) => params,
            Err(error) => return error_result(error),
        };
        ImageTool::new()
            .image_read_with_cwd(params, Some(&session.working_dir))
            .await
    }
}

fn error_result(message: String) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(format!("Error: {message}"))])
}

#[async_trait]
impl Operation<Session, GooseEffect> for PlatformExtensionOperation {
    fn name(&self) -> &'static str {
        "platform_extensions"
    }

    async fn inference_tools(&self, session: &Session) -> Result<Vec<Tool>> {
        let tools = ToolSnapshot::for_session(&self.tools, &self.services, &session.id).await?;
        let mut advertised = tools.platform_tools().await;
        advertised.extend(developer::native_tools());
        Ok(advertised)
    }

    async fn prompt_parts(
        &self,
        session: &Session,
        _conversation: &Conversation,
    ) -> Result<Vec<(String, String)>> {
        let tools = ToolSnapshot::for_session(&self.tools, &self.services, &session.id).await?;
        #[cfg(feature = "code-mode")]
        if tools.is_enabled(crate::agents::platform_extensions::code_execution::EXTENSION_NAME) {
            return Ok(Vec::new());
        }
        let mut extensions = tools.platform.instructions().await;
        extensions.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(if extensions.is_empty() {
            Vec::new()
        } else {
            extension_prompt_parts(&extensions, false)
        })
    }

    async fn moim_parts(
        &self,
        session: &Session,
        _conversation: &Conversation,
    ) -> Result<Vec<String>> {
        Ok(
            ToolSnapshot::for_session(&self.tools, &self.services, &session.id)
                .await?
                .moim()
                .await,
        )
    }

    async fn run(
        &self,
        session: &Session,
        conversation: &Conversation,
        emit: &Emitter,
    ) -> Result<OperationResult<GooseEffect>> {
        let messages = messages_since_kickoff(conversation)?;
        let pending = pending_tool_requests(messages);
        if pending.is_empty() {
            return not_applicable();
        }
        let tools = self
            .tools
            .lock()
            .expect("tool snapshot unavailable")
            .clone();
        let tools = match tools {
            Some(tools) => tools,
            None if requests_can_resolve_tools(
                messages,
                pending
                    .iter()
                    .filter(|(_, disposition)| *disposition == ToolDisposition::Execute)
                    .map(|(request, _)| request),
            ) =>
            {
                ToolSnapshot::for_session(&self.tools, &self.services, &session.id).await?
            }
            None => return not_applicable(),
        };
        let mut session = session.clone();
        if let Some(directory) = tools.working_dir() {
            session.working_dir = directory.to_path_buf();
        }
        let native = pending
            .iter()
            .filter(|(_, disposition)| *disposition == ToolDisposition::Execute)
            .filter_map(|(request, _)| match &request.tool_call {
                Ok(call) if call.name == SHELL_TOOL_NAME || call.name == VIEW_IMAGE_TOOL_NAME => {
                    Some(request.clone())
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        if !native.is_empty() {
            let mut response = Message::user();
            for request in native {
                let call = request
                    .tool_call
                    .as_ref()
                    .expect("selected calls are parsed");
                let result = match call.name.as_ref() {
                    SHELL_TOOL_NAME => self.run_shell(&session, call.arguments.clone(), emit).await,
                    VIEW_IMAGE_TOOL_NAME => {
                        self.run_view_image(&session, call.arguments.clone()).await
                    }
                    _ => unreachable!(),
                };
                response.add_tool_response_with_metadata(
                    request.id,
                    Ok(result),
                    request.metadata.as_ref(),
                );
            }
            let response = emit.message(response);
            return applied([response.into()]);
        }
        let calls = tools
            .platform
            .prepare(
                &tools,
                pending.into_iter().map(|(request, _)| request).collect(),
                &session,
                emit.cancel_token().clone(),
                &self.services,
            )
            .await;
        if calls.is_empty() {
            return not_applicable();
        }
        self.execution.run(calls, &session, emit).await
    }

    async fn finalize_cancellation(
        &self,
        _session: &Session,
        _conversation: &Conversation,
        emit: &Emitter,
    ) -> Vec<GooseEffect> {
        self.execution.finalize_cancellation(emit)
    }
}
