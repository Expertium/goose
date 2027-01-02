use std::collections::HashSet;

use anyhow::Result;
use async_trait::async_trait;
use oi_kit_agent::tool_approval::{ApprovalDecision, ToolApproval};

use crate::agents::platform_extensions::native_tools::permission_storage_key;
use crate::agents::tool_execution::DECLINED_RESPONSE;
use crate::config::permission::PermissionLevel;
use crate::conversation::message::ToolRequest;
use crate::conversation::Conversation;
use crate::permission::Permission;
use crate::session::Session;
use crate::tool_inspection::{
    get_security_finding_id_from_results, InspectionAction, ToolInspectionManager,
};

pub struct GooseToolApproval<'a> {
    tool_inspection_manager: &'a ToolInspectionManager,
}

impl<'a> GooseToolApproval<'a> {
    pub fn new(tool_inspection_manager: &'a ToolInspectionManager) -> Self {
        Self {
            tool_inspection_manager,
        }
    }
}

#[async_trait]
impl ToolApproval<Session> for GooseToolApproval<'_> {
    async fn check(
        &self,
        session: &Session,
        conversation: &Conversation,
        requests: &[&ToolRequest],
    ) -> Result<Vec<ApprovalDecision>> {
        let to_inspect: Vec<ToolRequest> =
            requests.iter().map(|request| (*request).clone()).collect();
        if to_inspect.is_empty() {
            return Ok(requests.iter().map(|_| ApprovalDecision::Allow).collect());
        }

        let inspection_results = self
            .tool_inspection_manager
            .inspect_tools(
                &session.id,
                &to_inspect,
                conversation.messages(),
                session.goose_mode,
            )
            .await?;
        let Some(check) = self
            .tool_inspection_manager
            .process_inspection_results_with_permission_inspector(&to_inspect, &inspection_results)
        else {
            return Ok(requests.iter().map(|_| ApprovalDecision::Allow).collect());
        };
        let denied: HashSet<&str> = check
            .denied
            .iter()
            .map(|request| request.id.as_str())
            .collect();
        let needs_approval: HashSet<&str> = check
            .needs_approval
            .iter()
            .map(|request| request.id.as_str())
            .collect();

        Ok(requests
            .iter()
            .map(|request| {
                if denied.contains(request.id.as_str()) {
                    return ApprovalDecision::Deny {
                        reason: DECLINED_RESPONSE.to_string(),
                    };
                }
                if !needs_approval.contains(request.id.as_str()) {
                    return ApprovalDecision::Allow;
                }
                let prompt = inspection_results
                    .iter()
                    .find(|result| result.tool_request_id == request.id)
                    .and_then(|result| match &result.action {
                        InspectionAction::RequireApproval(Some(message)) => Some(message.clone()),
                        _ => None,
                    });
                if let Some(finding_id) =
                    get_security_finding_id_from_results(&request.id, &inspection_results)
                {
                    tracing::info!(
                        monotonic_counter.goose.prompt_injection_user_decisions = 1,
                        security.event_type = "approval_request",
                        security.finding_id = %finding_id,
                        tool.request_id = %request.id,
                        "security finding: approval requested"
                    );
                }
                ApprovalDecision::Ask { prompt }
            })
            .collect())
    }

    async fn on_confirmation(
        &self,
        _session: &Session,
        request: &ToolRequest,
        permission: &Permission,
    ) -> Result<()> {
        let level = match permission {
            Permission::AlwaysAllow => PermissionLevel::AlwaysAllow,
            Permission::AlwaysDeny => PermissionLevel::NeverAllow,
            _ => return Ok(()),
        };
        let Ok(tool_call) = &request.tool_call else {
            return Ok(());
        };
        let storage_key = permission_storage_key(&tool_call.name, tool_call.arguments.as_ref());
        self.tool_inspection_manager
            .update_permission_manager(&storage_key, level)
            .await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PermissionManager;
    use crate::permission::permission_inspector::PermissionInspector;
    use rmcp::model::CallToolRequestParams;
    use rmcp::object;
    use std::sync::Arc;

    fn manager_with_permissions() -> (ToolInspectionManager, Arc<PermissionManager>) {
        let pm = Arc::new(PermissionManager::new(tempfile::tempdir().unwrap().keep()));
        let sessions = Arc::new(crate::session::SessionManager::new(
            tempfile::tempdir().unwrap().keep(),
        ));
        let mut manager = ToolInspectionManager::new();
        manager.add_inspector(Box::new(PermissionInspector::new(
            Arc::clone(&pm),
            Default::default(),
            sessions,
        )));
        (manager, pm)
    }

    fn manage_request(action: &str) -> ToolRequest {
        ToolRequest {
            id: "req".into(),
            tool_call: Ok(CallToolRequestParams::new("manage_extensions_and_skills")
                .with_arguments(object!({"action": action, "name": "todo"}))),
            metadata: None,
            tool_meta: None,
        }
    }

    #[tokio::test]
    async fn on_confirmation_stores_mutating_manage_permissions_per_action() {
        let (manager, pm) = manager_with_permissions();
        let approval = GooseToolApproval::new(&manager);
        for action in ["enable", "disable"] {
            approval
                .on_confirmation(
                    &Session::default(),
                    &manage_request(action),
                    &Permission::AlwaysAllow,
                )
                .await
                .unwrap();
        }
        assert_eq!(
            pm.get_user_permission("manage_extensions_and_skills:enable"),
            Some(PermissionLevel::AlwaysAllow)
        );
        assert_eq!(
            pm.get_user_permission("manage_extensions_and_skills:disable"),
            Some(PermissionLevel::AlwaysAllow)
        );
        assert_eq!(pm.get_user_permission("manage_extensions_and_skills"), None);

        approval
            .on_confirmation(
                &Session::default(),
                &manage_request("list"),
                &Permission::AlwaysAllow,
            )
            .await
            .unwrap();
        assert_eq!(
            pm.get_user_permission("manage_extensions_and_skills"),
            Some(PermissionLevel::AlwaysAllow)
        );
    }

    fn send_message_request(arguments: serde_json::Value) -> ToolRequest {
        ToolRequest {
            id: "send".into(),
            tool_call: Ok(CallToolRequestParams::new("send_message")
                .with_arguments(arguments.as_object().cloned().unwrap())),
            metadata: None,
            tool_meta: None,
        }
    }

    #[tokio::test]
    async fn on_confirmation_scopes_send_message_sends_away_from_listings() {
        let (manager, pm) = manager_with_permissions();
        let approval = GooseToolApproval::new(&manager);
        let send = send_message_request(serde_json::json!({"to": "Planner", "message": "hi"}));
        approval
            .on_confirmation(&Session::default(), &send, &Permission::AlwaysAllow)
            .await
            .unwrap();
        assert_eq!(
            pm.get_user_permission("send_message:send"),
            Some(PermissionLevel::AlwaysAllow)
        );
        assert_eq!(pm.get_user_permission("send_message"), None);
        let list = send_message_request(serde_json::json!({}));
        approval
            .on_confirmation(&Session::default(), &list, &Permission::AlwaysAllow)
            .await
            .unwrap();
        assert_eq!(
            pm.get_user_permission("send_message"),
            Some(PermissionLevel::AlwaysAllow)
        );
    }
}
