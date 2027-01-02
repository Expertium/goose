use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use async_trait::async_trait;
use futures::FutureExt;
use rmcp::model::{CallToolResult, ContentBlock, Tool};
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::CancellationToken;

use super::ops_toolcalling::{
    extension_prompt_parts, pending_tool_requests, requests_can_resolve_tools, ToolDisposition,
    ToolExecution,
};
use super::{
    messages_since_kickoff, not_applicable, Emitter, GooseEffect, Operation, OperationResult,
};
use crate::agents::platform_extensions::developer::{
    self, image::ImageReadParams, image::ImageTool, parse_args, shell::ShellParams,
    SHELL_TOOL_NAME, VIEW_IMAGE_TOOL_NAME,
};
use crate::agents::platform_extensions::native_tools;
use crate::agents::tool_execution::{ToolCallNotificationEmitter, ToolCallResult};
use crate::agents::tool_snapshot::ToolSnapshot;
use crate::agents::StateMachineServices;
use crate::conversation::message::ToolRequest;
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

    fn native_call(
        &self,
        session: &Session,
        request: &ToolRequest,
        cancel: CancellationToken,
    ) -> ToolCallResult {
        let call = request
            .tool_call
            .as_ref()
            .expect("selected calls are parsed");
        let working_dir = session.working_dir.clone();
        let session_id = session.id.clone();
        let arguments = call.arguments.clone();
        match call.name.as_ref() {
            SHELL_TOOL_NAME => match parse_args::<ShellParams>(arguments) {
                Ok(params) => {
                    let tool = self.services.native_shell_tool(&session_id);
                    let (sender, receiver) = tokio::sync::mpsc::channel(64);
                    let emitter = ToolCallNotificationEmitter::new(sender);
                    ToolCallResult {
                        result: Box::new(
                            async move {
                                Ok(tool
                                    .shell_with_cwd_and_emitter(
                                        params,
                                        Some(working_dir.as_path()),
                                        Some(session_id.as_str()),
                                        Some(emitter),
                                        cancel,
                                    )
                                    .await)
                            }
                            .boxed(),
                        ),
                        notification_stream: Some(Box::new(ReceiverStream::new(receiver))),
                        action_required_stream: None,
                    }
                }
                Err(message) => error_call(message),
            },
            VIEW_IMAGE_TOOL_NAME => match parse_args::<ImageReadParams>(arguments) {
                Ok(params) => ToolCallResult {
                    result: Box::new(
                        async move {
                            Ok(ImageTool::new()
                                .image_read_with_cwd(params, Some(working_dir.as_path()))
                                .await)
                        }
                        .boxed(),
                    ),
                    notification_stream: None,
                    action_required_stream: None,
                },
                Err(message) => error_call(message),
            },
            name if native_tools::is_dispatchable_native_tool_name(name) => {
                let services = Arc::clone(&self.services);
                let tools = Arc::clone(&self.tools);
                let session = session.clone();
                let selection_changed =
                    native_tools::changes_extension_selection(name, arguments.as_ref());
                let name = name.to_string();
                ToolCallResult {
                    result: Box::new(
                        async move {
                            let snapshot =
                                ToolSnapshot::for_session(&tools, &services, &session.id)
                                    .await
                                    .ok();
                            let result = native_tools::call(
                                services, &session, snapshot, &name, arguments, cancel,
                            )
                            .await;
                            if selection_changed && result.is_error != Some(true) {
                                *tools.lock().expect("tool snapshot unavailable") = None;
                            }
                            Ok(result)
                        }
                        .boxed(),
                    ),
                    notification_stream: None,
                    action_required_stream: None,
                }
            }
            name => error_call(format!("{name} is not a native tool")),
        }
    }
}

fn error_call(message: String) -> ToolCallResult {
    let result = CallToolResult::error(vec![ContentBlock::text(format!("Error: {message}"))]);
    ToolCallResult {
        result: Box::new(futures::future::ready(Ok(result)).boxed()),
        notification_stream: None,
        action_required_stream: None,
    }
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
        advertised.extend(native_tools::tools(session));
        Ok(advertised)
    }

    async fn prompt_parts(
        &self,
        session: &Session,
        _conversation: &Conversation,
    ) -> Result<Vec<(String, String)>> {
        let tools = ToolSnapshot::for_session(&self.tools, &self.services, &session.id).await?;
        let mut extensions = tools.platform.instructions().await;
        extensions.sort_by(|a, b| a.name.cmp(&b.name));
        let mut parts = if extensions.is_empty() {
            Vec::new()
        } else {
            extension_prompt_parts(&extensions, false)
        };
        parts.extend(
            native_tools::skills_prompt_parts(
                &self.services,
                session,
                &tools,
                crate::config::Config::global(),
            )
            .await,
        );
        Ok(parts)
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
        let advertised_native: HashSet<String> = developer::native_tools()
            .into_iter()
            .chain(native_tools::tools(&session))
            .map(|tool| tool.name.to_string())
            .collect();
        let mut calls = Vec::new();
        let mut platform_requests = Vec::new();
        for (request, disposition) in pending {
            let is_native = disposition == ToolDisposition::Execute
                && matches!(
                    &request.tool_call,
                    Ok(call) if advertised_native.contains(call.name.as_ref())
                );
            if is_native {
                let result = self.native_call(&session, &request, emit.cancel_token().clone());
                calls.push((request, result));
            } else {
                platform_requests.push(request);
            }
        }
        let platform_calls = tools
            .platform
            .prepare(
                &tools,
                platform_requests,
                &session,
                emit.cancel_token().clone(),
                &self.services,
            )
            .await;
        calls.extend(platform_calls);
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
