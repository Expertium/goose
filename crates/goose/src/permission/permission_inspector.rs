use crate::agents::platform_extensions::native_tools::{
    changes_extension_selection, is_read_only_manage_request, legacy_manage_tool_names,
    MANAGE_EXTENSIONS_AND_SKILLS_TOOL_NAME as MANAGE_EXTENSIONS_TOOL_NAME_COMPLETE,
};
use crate::agents::provider_manager::ProviderManager;
use crate::config::permission::PermissionLevel;
use crate::config::{GooseMode, PermissionManager};
use crate::conversation::message::{Message, ToolRequest};
use crate::permission::permission_judge::{detect_read_only_requests, PermissionCheckResult};
use crate::tool_inspection::{InspectionAction, InspectionResult, ToolInspector};
use anyhow::Result;
use async_trait::async_trait;
use rmcp::model::{JsonObject, Tool};
use std::collections::HashSet;
use std::sync::{Arc, RwLock};

/// Permission Inspector that handles tool permission checking
pub struct PermissionInspector {
    pub permission_manager: Arc<PermissionManager>,
    providers: Arc<ProviderManager>,
    session_manager: Arc<crate::session::SessionManager>,
    readonly_tools: RwLock<HashSet<String>>,
}

fn cache_non_readonly_decision(
    permission_manager: &PermissionManager,
    candidate: &ToolRequest,
    is_readonly: bool,
) {
    if is_readonly {
        return;
    }
    if let Ok(tool_call) = &candidate.tool_call {
        permission_manager
            .update_smart_approve_permission(&tool_call.name, PermissionLevel::AskBefore);
    }
}

/// User permissions stored against the legacy `extensionmanager` tools that the
/// requested manage action replaces. The most restrictive stored level wins.
fn legacy_manage_permission(
    permission_manager: &PermissionManager,
    tool_name: &str,
    arguments: Option<&JsonObject>,
) -> Option<InspectionAction> {
    let mut allowed = false;
    let mut ask = false;
    for name in legacy_manage_tool_names(tool_name, arguments) {
        match permission_manager.get_user_permission(name) {
            Some(PermissionLevel::NeverAllow) => return Some(InspectionAction::Deny),
            Some(PermissionLevel::AskBefore) => ask = true,
            Some(PermissionLevel::AlwaysAllow) => allowed = true,
            None => {}
        }
    }
    if ask {
        Some(InspectionAction::RequireApproval(None))
    } else if allowed {
        Some(InspectionAction::Allow)
    } else {
        None
    }
}

/// Decision for a `manage_extensions_and_skills` call that changes the session's enabled
/// extensions. Stored permissions on the combined tool and on the legacy `extensionmanager`
/// names are combined with the most restrictive level winning. `AlwaysAllow` stored on the
/// combined name is ignored: the approval UI saves it under the tool name for every action,
/// including read-only ones, so it must not authorize enable/disable.
fn mutating_manage_action(
    permission_manager: &PermissionManager,
    tool_name: &str,
    arguments: Option<&JsonObject>,
) -> InspectionAction {
    let combined = permission_manager.get_user_permission(tool_name);
    let legacy: Vec<PermissionLevel> = legacy_manage_tool_names(tool_name, arguments)
        .iter()
        .filter_map(|name| permission_manager.get_user_permission(name))
        .collect();
    let denied = |want: &PermissionLevel| {
        combined.as_ref() == Some(want) || legacy.iter().any(|level| level == want)
    };
    if denied(&PermissionLevel::NeverAllow) {
        return InspectionAction::Deny;
    }
    if denied(&PermissionLevel::AskBefore) {
        return InspectionAction::RequireApproval(None);
    }
    if legacy.contains(&PermissionLevel::AlwaysAllow) {
        return InspectionAction::Allow;
    }
    InspectionAction::RequireApproval(Some(
        "Extension management requires approval for security".to_string(),
    ))
}

impl PermissionInspector {
    pub fn new(
        permission_manager: Arc<PermissionManager>,
        providers: Arc<ProviderManager>,
        session_manager: Arc<crate::session::SessionManager>,
    ) -> Self {
        Self {
            permission_manager,
            providers,
            session_manager,
            readonly_tools: RwLock::new(HashSet::new()),
        }
    }

    // readonly_tools is per-agent to avoid concurrent session clobbering; write-annotated
    // tools are cached globally via PermissionManager.
    pub fn apply_tool_annotations(&self, tools: &[Tool]) {
        let mut readonly_annotated = HashSet::new();
        for tool in tools {
            let Some(anns) = &tool.annotations else {
                continue;
            };
            if anns.read_only_hint == Some(true) {
                readonly_annotated.insert(tool.name.to_string());
            }
        }
        *self.readonly_tools.write().unwrap() = readonly_annotated;
        self.permission_manager.apply_tool_annotations(tools);
    }

    pub fn is_readonly_annotated_tool(&self, tool_name: &str) -> bool {
        self.readonly_tools.read().unwrap().contains(tool_name)
    }

    pub fn action_for_tool(
        &self,
        tool_name: &str,
        arguments: Option<&JsonObject>,
        goose_mode: GooseMode,
    ) -> InspectionAction {
        match goose_mode {
            GooseMode::Auto => InspectionAction::Allow,
            GooseMode::Approve | GooseMode::SmartApprove => {
                if changes_extension_selection(tool_name, arguments) {
                    return mutating_manage_action(&self.permission_manager, tool_name, arguments);
                }
                if let Some(level) = self.permission_manager.get_user_permission(tool_name) {
                    match level {
                        PermissionLevel::AlwaysAllow => InspectionAction::Allow,
                        PermissionLevel::NeverAllow => InspectionAction::Deny,
                        PermissionLevel::AskBefore => InspectionAction::RequireApproval(None),
                    }
                } else if let Some(action) =
                    legacy_manage_permission(&self.permission_manager, tool_name, arguments)
                {
                    action
                } else if goose_mode == GooseMode::SmartApprove
                    && (self.is_readonly_annotated_tool(tool_name)
                        || is_read_only_manage_request(tool_name, arguments))
                {
                    InspectionAction::Allow
                } else if tool_name == MANAGE_EXTENSIONS_TOOL_NAME_COMPLETE {
                    InspectionAction::RequireApproval(Some(
                        "Extension management requires approval for security".to_string(),
                    ))
                } else {
                    InspectionAction::RequireApproval(None)
                }
            }
        }
    }

    /// Process inspection results into permission decisions
    /// This method takes all inspection results and converts them into a PermissionCheckResult
    /// that can be used by the agent to determine which tools to approve, deny, or ask for approval
    pub fn process_inspection_results(
        &self,
        remaining_requests: &[ToolRequest],
        inspection_results: &[InspectionResult],
    ) -> PermissionCheckResult {
        use crate::tool_inspection::apply_inspection_results_to_permissions;

        // Start with permission inspector's decisions as the baseline
        let mut permission_check_result = PermissionCheckResult {
            approved: vec![],
            needs_approval: vec![],
            denied: vec![],
        };

        // Apply permission inspector results first (baseline behavior)
        let permission_results: Vec<_> = inspection_results
            .iter()
            .filter(|result| result.inspector_name == "permission")
            .collect();

        for request in remaining_requests {
            // Find the permission decision for this request
            if let Some(permission_result) = permission_results
                .iter()
                .find(|result| result.tool_request_id == request.id)
            {
                match permission_result.action {
                    InspectionAction::Allow => {
                        permission_check_result.approved.push(request.clone());
                    }
                    InspectionAction::Deny => {
                        permission_check_result.denied.push(request.clone());
                    }
                    InspectionAction::RequireApproval(_) => {
                        permission_check_result.needs_approval.push(request.clone());
                    }
                }
            } else {
                // If no permission result found, default to needs approval for safety
                permission_check_result.needs_approval.push(request.clone());
            }
        }

        // Apply security and other inspector results as overrides
        let non_permission_results: Vec<_> = inspection_results
            .iter()
            .filter(|result| result.inspector_name != "permission")
            .cloned()
            .collect();

        if !non_permission_results.is_empty() {
            permission_check_result = apply_inspection_results_to_permissions(
                permission_check_result,
                &non_permission_results,
            );
        }

        permission_check_result
    }
}

#[async_trait]
impl ToolInspector for PermissionInspector {
    fn name(&self) -> &'static str {
        "permission"
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    async fn inspect(
        &self,
        session_id: &str,
        tool_requests: &[ToolRequest],
        _messages: &[Message],
        goose_mode: GooseMode,
    ) -> Result<Vec<InspectionResult>> {
        let mut results = Vec::new();
        let permission_manager = &self.permission_manager;
        let mut llm_detect_candidates: Vec<&ToolRequest> = Vec::new();

        for request in tool_requests {
            if let Ok(tool_call) = &request.tool_call {
                let tool_name = &tool_call.name;

                let action = match goose_mode {
                    GooseMode::Auto => InspectionAction::Allow,
                    GooseMode::Approve | GooseMode::SmartApprove => {
                        // Mutating extension management never reuses AlwaysAllow stored on
                        // the combined tool name (it may come from a read-only action).
                        if changes_extension_selection(tool_name, tool_call.arguments.as_ref()) {
                            mutating_manage_action(
                                permission_manager,
                                tool_name,
                                tool_call.arguments.as_ref(),
                            )
                        // 1. Check user-defined permission first
                        } else if let Some(level) =
                            permission_manager.get_user_permission(tool_name)
                        {
                            match level {
                                PermissionLevel::AlwaysAllow => InspectionAction::Allow,
                                PermissionLevel::NeverAllow => InspectionAction::Deny,
                                PermissionLevel::AskBefore => {
                                    InspectionAction::RequireApproval(None)
                                }
                            }
                        } else if let Some(action) = legacy_manage_permission(
                            permission_manager,
                            tool_name,
                            tool_call.arguments.as_ref(),
                        ) {
                            action
                        // 2. Check for a read-only annotation in SmartApprove mode
                        } else if goose_mode == GooseMode::SmartApprove
                            && (self.is_readonly_annotated_tool(tool_name)
                                || is_read_only_manage_request(
                                    tool_name,
                                    tool_call.arguments.as_ref(),
                                ))
                        {
                            InspectionAction::Allow
                        // 3. Special case for extension management
                        } else if tool_name == MANAGE_EXTENSIONS_TOOL_NAME_COMPLETE {
                            InspectionAction::RequireApproval(Some(
                                "Extension management requires approval for security".to_string(),
                            ))
                        // 4. Defer to LLM detection (SmartApprove, uncached or legacy cached allow)
                        } else if goose_mode == GooseMode::SmartApprove
                            && matches!(
                                permission_manager.get_smart_approve_permission(tool_name),
                                None | Some(PermissionLevel::AlwaysAllow)
                            )
                        {
                            llm_detect_candidates.push(request);
                            continue;
                        // 5. Default: require approval for unknown tools
                        } else {
                            InspectionAction::RequireApproval(None)
                        }
                    }
                };

                let reason = match &action {
                    InspectionAction::Allow => {
                        if goose_mode == GooseMode::Auto {
                            "Auto mode - all tools approved".to_string()
                        } else if self.is_readonly_annotated_tool(tool_name)
                            || is_read_only_manage_request(tool_name, tool_call.arguments.as_ref())
                        {
                            "Tool annotated as read-only".to_string()
                        } else {
                            "User permission allows this tool".to_string()
                        }
                    }
                    InspectionAction::Deny => "User permission denies this tool".to_string(),
                    InspectionAction::RequireApproval(_) => {
                        if tool_name == MANAGE_EXTENSIONS_TOOL_NAME_COMPLETE {
                            "Extension management requires user approval".to_string()
                        } else {
                            "Tool requires user approval".to_string()
                        }
                    }
                };

                results.push(InspectionResult {
                    tool_request_id: request.id.clone(),
                    action,
                    reason,
                    confidence: 1.0, // Permission decisions are definitive
                    inspector_name: self.name().to_string(),
                    finding_id: None,
                });
            }
        }

        // LLM-based read-only detection for deferred SmartApprove candidates
        if !llm_detect_candidates.is_empty() {
            let provider = match self.session_manager.get_session(session_id, false).await {
                Ok(session) => self.providers.provider_for(&session).await.ok(),
                Err(_) => None,
            };
            let detected_request_ids: HashSet<String> = match provider {
                Some(provider) => detect_read_only_requests(
                    provider,
                    &self.session_manager,
                    session_id,
                    llm_detect_candidates.to_vec(),
                )
                .await
                .into_iter()
                .collect(),
                None => Default::default(),
            };

            for candidate in &llm_detect_candidates {
                let is_readonly = detected_request_ids.contains(&candidate.id);

                cache_non_readonly_decision(permission_manager, candidate, is_readonly);

                results.push(InspectionResult {
                    tool_request_id: candidate.id.clone(),
                    action: if is_readonly {
                        InspectionAction::Allow
                    } else {
                        InspectionAction::RequireApproval(None)
                    },
                    reason: if is_readonly {
                        "LLM detected as read-only".to_string()
                    } else {
                        "Tool requires user approval".to_string()
                    },
                    confidence: 1.0, // Permission decisions are definitive
                    inspector_name: self.name().to_string(),
                    finding_id: None,
                });
            }
        }

        Ok(results)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::model::CallToolRequestParams;
    use rmcp::object;
    use std::sync::Arc;
    use test_case::test_case;

    async fn inspect_tool(
        mode: GooseMode,
        smart_approved: bool,
        user_permission: Option<PermissionLevel>,
        smart_approve_cache: Option<PermissionLevel>,
    ) -> (InspectionAction, Option<PermissionLevel>) {
        let pm = Arc::new(PermissionManager::new(tempfile::tempdir().unwrap().keep()));
        if let Some(level) = user_permission {
            pm.update_user_permission("tool", level);
        }
        if let Some(level) = smart_approve_cache {
            pm.update_smart_approve_permission("tool", level);
        }
        let session_manager = Arc::new(crate::session::SessionManager::new(
            tempfile::tempdir().unwrap().keep(),
        ));
        let inspector =
            PermissionInspector::new(Arc::clone(&pm), Default::default(), session_manager);
        if smart_approved {
            *inspector.readonly_tools.write().unwrap() = ["tool".to_string()].into_iter().collect();
        }
        let req = ToolRequest {
            id: "req".into(),
            tool_call: Ok(CallToolRequestParams::new("tool").with_arguments(object!({}))),
            metadata: None,
            tool_meta: None,
        };
        let mut results = inspector
            .inspect(goose_test_support::TEST_SESSION_ID, &[req], &[], mode)
            .await
            .unwrap();

        (
            results.remove(0).action,
            pm.get_smart_approve_permission("tool"),
        )
    }

    #[test_case(GooseMode::Auto, false, None, InspectionAction::Allow; "auto_allows")]
    #[test_case(GooseMode::SmartApprove, true, None, InspectionAction::Allow; "smart_approve_annotation_allows")]
    #[test_case(GooseMode::SmartApprove, false, Some(PermissionLevel::AlwaysAllow), InspectionAction::RequireApproval(None); "smart_approve_ignores_legacy_cached_allow")]
    #[test_case(GooseMode::SmartApprove, false, Some(PermissionLevel::AskBefore), InspectionAction::RequireApproval(None); "smart_approve_cached_ask")]
    #[test_case(GooseMode::SmartApprove, false, None, InspectionAction::RequireApproval(None); "smart_approve_unknown_defers")]
    #[test_case(GooseMode::Approve, false, None, InspectionAction::RequireApproval(None); "approve_requires_approval")]
    #[test_case(GooseMode::Approve, false, Some(PermissionLevel::AlwaysAllow), InspectionAction::RequireApproval(None); "approve_ignores_cache")]
    #[test_case(GooseMode::Approve, true, None, InspectionAction::RequireApproval(None); "approve_ignores_annotation")]
    #[tokio::test]
    async fn test_inspect_action(
        mode: GooseMode,
        smart_approved: bool,
        cache: Option<PermissionLevel>,
        expected: InspectionAction,
    ) {
        let (action, _) = inspect_tool(mode, smart_approved, None, cache).await;
        assert_eq!(action, expected);
    }

    #[test_case(PermissionLevel::AlwaysAllow, InspectionAction::Allow; "explicit_allow")]
    #[test_case(PermissionLevel::AskBefore, InspectionAction::RequireApproval(None); "explicit_ask")]
    #[test_case(PermissionLevel::NeverAllow, InspectionAction::Deny; "explicit_deny")]
    #[tokio::test]
    async fn smart_approve_preserves_user_permission_over_legacy_cache(
        user_permission: PermissionLevel,
        expected: InspectionAction,
    ) {
        let (action, cache) = inspect_tool(
            GooseMode::SmartApprove,
            false,
            Some(user_permission),
            Some(PermissionLevel::AlwaysAllow),
        )
        .await;

        assert_eq!(action, expected);
        assert_eq!(cache, Some(PermissionLevel::AlwaysAllow));
    }

    #[tokio::test]
    async fn smart_approve_rejudges_legacy_cached_allow() {
        let (action, cache) = inspect_tool(
            GooseMode::SmartApprove,
            false,
            None,
            Some(PermissionLevel::AlwaysAllow),
        )
        .await;

        assert_eq!(action, InspectionAction::RequireApproval(None));
        assert_eq!(cache, Some(PermissionLevel::AskBefore));
    }

    #[test]
    fn action_for_tool_respects_mode_and_user_permissions() {
        let pm = Arc::new(PermissionManager::new(tempfile::tempdir().unwrap().keep()));
        let session_manager = Arc::new(crate::session::SessionManager::new(
            tempfile::tempdir().unwrap().keep(),
        ));
        let inspector =
            PermissionInspector::new(Arc::clone(&pm), Default::default(), session_manager);

        assert_eq!(
            inspector.action_for_tool("tree", None, GooseMode::Auto),
            InspectionAction::Allow
        );
        assert_eq!(
            inspector.action_for_tool("tree", None, GooseMode::Approve),
            InspectionAction::RequireApproval(None)
        );

        pm.update_user_permission("tree", PermissionLevel::NeverAllow);
        assert_eq!(
            inspector.action_for_tool("tree", None, GooseMode::Approve),
            InspectionAction::Deny
        );

        pm.update_user_permission("tree", PermissionLevel::AlwaysAllow);
        assert_eq!(
            inspector.action_for_tool("tree", None, GooseMode::Approve),
            InspectionAction::Allow
        );
    }

    #[test]
    fn smart_approve_only_caches_negative_name_wide_decisions() {
        let pm = PermissionManager::new(tempfile::tempdir().unwrap().keep());
        let req = ToolRequest {
            id: "read-request".into(),
            tool_call: Ok(
                CallToolRequestParams::new("multipurpose").with_arguments(object!({
                    "command": "view status",
                })),
            ),
            metadata: None,
            tool_meta: None,
        };

        cache_non_readonly_decision(&pm, &req, true);
        assert_eq!(pm.get_smart_approve_permission("multipurpose"), None);

        cache_non_readonly_decision(&pm, &req, false);
        assert_eq!(
            pm.get_smart_approve_permission("multipurpose"),
            Some(PermissionLevel::AskBefore)
        );
    }

    #[tokio::test]
    async fn always_allow_on_manage_tool_does_not_authorize_mutations() {
        let pm = Arc::new(PermissionManager::new(tempfile::tempdir().unwrap().keep()));
        pm.update_user_permission(
            MANAGE_EXTENSIONS_TOOL_NAME_COMPLETE,
            PermissionLevel::AlwaysAllow,
        );
        let sessions = Arc::new(crate::session::SessionManager::new(
            tempfile::tempdir().unwrap().keep(),
        ));
        let inspector = PermissionInspector::new(Arc::clone(&pm), Default::default(), sessions);
        let expected = InspectionAction::RequireApproval(Some(
            "Extension management requires approval for security".to_string(),
        ));
        let enable = object!({"action": "enable", "name": "external"});
        for (label, mode) in [
            ("smart_approve", GooseMode::SmartApprove),
            ("approve", GooseMode::Approve),
        ] {
            assert_eq!(
                inspector.action_for_tool(
                    MANAGE_EXTENSIONS_TOOL_NAME_COMPLETE,
                    Some(&enable),
                    mode
                ),
                expected,
                "action_for_tool {label}"
            );
            let req = ToolRequest {
                id: "req".into(),
                tool_call: Ok(
                    CallToolRequestParams::new(MANAGE_EXTENSIONS_TOOL_NAME_COMPLETE)
                        .with_arguments(enable.clone()),
                ),
                metadata: None,
                tool_meta: None,
            };
            let results = inspector
                .inspect(goose_test_support::TEST_SESSION_ID, &[req], &[], mode)
                .await
                .unwrap();
            assert_eq!(results[0].action, expected, "inspect {label}");
        }
        let list = object!({"action": "list"});
        assert_eq!(
            inspector.action_for_tool(
                MANAGE_EXTENSIONS_TOOL_NAME_COMPLETE,
                Some(&list),
                GooseMode::Approve
            ),
            InspectionAction::Allow
        );
    }

    #[test]
    fn legacy_manage_permissions_win_over_combined_always_allow() {
        let make = |legacy: PermissionLevel| {
            let pm = Arc::new(PermissionManager::new(tempfile::tempdir().unwrap().keep()));
            pm.update_user_permission(
                MANAGE_EXTENSIONS_TOOL_NAME_COMPLETE,
                PermissionLevel::AlwaysAllow,
            );
            pm.update_user_permission("extensionmanager__manage_extensions", legacy);
            let sessions = Arc::new(crate::session::SessionManager::new(
                tempfile::tempdir().unwrap().keep(),
            ));
            (
                PermissionInspector::new(pm, Default::default(), sessions),
                object!({"action": "enable", "name": "external"}),
            )
        };
        let (denied, enable) = make(PermissionLevel::NeverAllow);
        assert_eq!(
            denied.action_for_tool(
                MANAGE_EXTENSIONS_TOOL_NAME_COMPLETE,
                Some(&enable),
                GooseMode::Approve
            ),
            InspectionAction::Deny
        );
        let (allowed, enable) = make(PermissionLevel::AlwaysAllow);
        assert_eq!(
            allowed.action_for_tool(
                MANAGE_EXTENSIONS_TOOL_NAME_COMPLETE,
                Some(&enable),
                GooseMode::Approve
            ),
            InspectionAction::Allow
        );
    }

    async fn assert_mutating_manage_decision(
        combined: PermissionLevel,
        expected: InspectionAction,
    ) {
        let pm = Arc::new(PermissionManager::new(tempfile::tempdir().unwrap().keep()));
        pm.update_user_permission(
            "extensionmanager__manage_extensions",
            PermissionLevel::AlwaysAllow,
        );
        pm.update_user_permission(MANAGE_EXTENSIONS_TOOL_NAME_COMPLETE, combined);
        let sessions = Arc::new(crate::session::SessionManager::new(
            tempfile::tempdir().unwrap().keep(),
        ));
        let inspector = PermissionInspector::new(Arc::clone(&pm), Default::default(), sessions);
        let enable = object!({"action": "enable", "name": "external"});
        for mode in [GooseMode::Approve, GooseMode::SmartApprove] {
            assert_eq!(
                inspector.action_for_tool(
                    MANAGE_EXTENSIONS_TOOL_NAME_COMPLETE,
                    Some(&enable),
                    mode
                ),
                expected
            );
            let req = ToolRequest {
                id: "req".into(),
                tool_call: Ok(
                    CallToolRequestParams::new(MANAGE_EXTENSIONS_TOOL_NAME_COMPLETE)
                        .with_arguments(enable.clone()),
                ),
                metadata: None,
                tool_meta: None,
            };
            let results = inspector
                .inspect(goose_test_support::TEST_SESSION_ID, &[req], &[], mode)
                .await
                .unwrap();
            assert_eq!(results[0].action, expected);
        }
    }

    #[tokio::test]
    async fn combined_never_allow_overrides_legacy_always_allow() {
        assert_mutating_manage_decision(PermissionLevel::NeverAllow, InspectionAction::Deny).await;
    }

    #[tokio::test]
    async fn combined_ask_before_overrides_legacy_always_allow() {
        assert_mutating_manage_decision(
            PermissionLevel::AskBefore,
            InspectionAction::RequireApproval(None),
        )
        .await;
    }
}
