use std::sync::Arc;

use std::path::PathBuf;

use crate::agents::container::Container;
pub use crate::agents::extension_runtime::{ToolCallNotificationEmitter, ToolCallResult};

/// Context passed through the tool call dispatch chain.
#[derive(Clone)]
pub struct ToolCallContext {
    pub session_id: String,
    pub working_dir: Option<PathBuf>,
    pub tool_call_request_id: Option<String>,
    container: Option<Container>,
    tool_snapshot: Option<Arc<ToolSnapshot>>,
    notification_emitter: Option<ToolCallNotificationEmitter>,
    services: Option<Arc<StateMachineServices>>,
}

impl ToolCallContext {
    pub fn new(
        session_id: String,
        working_dir: Option<PathBuf>,
        tool_call_request_id: Option<String>,
    ) -> Self {
        Self {
            session_id,
            working_dir,
            tool_call_request_id,
            container: None,
            tool_snapshot: None,
            services: None,
            notification_emitter: None,
        }
    }

    pub(crate) fn with_container(mut self, container: Option<Container>) -> Self {
        self.container = container;
        self
    }

    pub(crate) fn container(&self) -> Option<&Container> {
        self.container.as_ref()
    }

    pub(crate) fn with_services(mut self, services: Arc<StateMachineServices>) -> Self {
        self.services = Some(services);
        self
    }

    #[allow(dead_code)] // Platform extensions can read the services they were dispatched with.
    pub(crate) fn services(&self) -> Option<&Arc<StateMachineServices>> {
        self.services.as_ref()
    }

    pub(crate) fn with_tool_snapshot(mut self, tool_snapshot: Arc<ToolSnapshot>) -> Self {
        self.tool_snapshot = Some(tool_snapshot);
        self
    }

    #[allow(dead_code)] // Read only by the removed extension-manager platform extension.
    pub(crate) fn tool_snapshot(&self) -> Option<&Arc<ToolSnapshot>> {
        self.tool_snapshot.as_ref()
    }

    pub fn working_dir_str(&self) -> Option<&str> {
        self.working_dir.as_ref().and_then(|p| p.to_str())
    }

    pub(crate) fn with_notification_emitter(
        mut self,
        notification_emitter: ToolCallNotificationEmitter,
    ) -> Self {
        self.notification_emitter = Some(notification_emitter);
        self
    }

    pub(crate) fn notification_emitter(&self) -> Option<&ToolCallNotificationEmitter> {
        self.notification_emitter.as_ref()
    }
}

impl From<&ToolCallContext> for crate::agents::extension_manager::CallRequest {
    fn from(ctx: &ToolCallContext) -> Self {
        Self {
            tool_call_id: ctx.tool_call_request_id.clone(),
            notification_emitter: ctx.notification_emitter().cloned(),
            container: ctx.container().cloned(),
        }
    }
}

use crate::agents::tool_snapshot::ToolSnapshot;
use crate::agents::StateMachineServices;

pub const DECLINED_RESPONSE: &str = "The user has declined to run this tool. \
    DO NOT attempt to call this tool again. \
    If there are no alternative methods to proceed, clearly explain the situation and STOP.";
