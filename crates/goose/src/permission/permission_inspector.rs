use crate::agents::platform_extensions::native_tools::{
    is_mutating_request, is_read_only_native_request, legacy_manage_tool_names,
    legacy_send_message_restrictive_names, permission_storage_key,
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
        let key = permission_storage_key(&tool_call.name, tool_call.arguments.as_ref());
        permission_manager.update_smart_approve_permission(&key, PermissionLevel::AskBefore);
    }
}

/// Decision derived from stored user permissions. Every call shares one precedence:
/// stored levels on the combined tool name (plus the action-scoped key for
/// enable/disable and for `send_message` sends) and on the legacy `extensionmanager`
/// names the manage tool replaces are combined, and the most restrictive level wins:
/// NeverAllow > AskBefore > AlwaysAllow. `AlwaysAllow` stored on the bare combined
/// name only counts for read-only actions: the approval UI has saved it under the
/// tool name for every action (including a no-argument `send_message` listing), so it
/// must not authorize enable/disable or a send. Legacy `agent_messages__*` keys are
/// ambiguous with an external MCP server named `agent_messages`, so they can only
/// restrict `send_message` (NeverAllow / AskBefore); `AlwaysAllow` on them is ignored.
fn stored_permission_action(
    permission_manager: &PermissionManager,
    tool_name: &str,
    arguments: Option<&JsonObject>,
) -> Option<InspectionAction> {
    let mutating = is_mutating_request(tool_name, arguments);
    let mut levels: Vec<PermissionLevel> = Vec::new();
    if mutating {
        let scoped_key = permission_storage_key(tool_name, arguments);
        levels.extend(permission_manager.get_user_permission(&scoped_key));
    }
    levels.extend(
        permission_manager
            .get_user_permission(tool_name)
            .filter(|level| !mutating || !matches!(level, PermissionLevel::AlwaysAllow)),
    );
    levels.extend(
        legacy_manage_tool_names(tool_name, arguments)
            .iter()
            .filter_map(|name| permission_manager.get_user_permission(name)),
    );
    levels.extend(
        legacy_send_message_restrictive_names(tool_name, arguments)
            .iter()
            .filter_map(|name| permission_manager.get_user_permission(name))
            .filter(|level| !matches!(level, PermissionLevel::AlwaysAllow)),
    );
    if levels.contains(&PermissionLevel::NeverAllow) {
        Some(InspectionAction::Deny)
    } else if levels.contains(&PermissionLevel::AskBefore) {
        Some(InspectionAction::RequireApproval(None))
    } else if levels.contains(&PermissionLevel::AlwaysAllow) {
        Some(InspectionAction::Allow)
    } else {
        None
    }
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

    /// SmartApprove auto-allow: read-only annotation or native read-only request, never mutating.
    fn smart_approve_read_only(&self, tool_name: &str, arguments: Option<&JsonObject>) -> bool {
        !is_mutating_request(tool_name, arguments)
            && (self.is_readonly_annotated_tool(tool_name)
                || is_read_only_native_request(tool_name, arguments))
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
                if let Some(action) =
                    stored_permission_action(&self.permission_manager, tool_name, arguments)
                {
                    action
                } else if goose_mode == GooseMode::SmartApprove
                    && self.smart_approve_read_only(tool_name, arguments)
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
                        if let Some(action) = stored_permission_action(
                            permission_manager,
                            tool_name,
                            tool_call.arguments.as_ref(),
                        ) {
                            action
                        // Check for a read-only annotation in SmartApprove mode
                        } else if goose_mode == GooseMode::SmartApprove
                            && self.smart_approve_read_only(tool_name, tool_call.arguments.as_ref())
                        {
                            InspectionAction::Allow
                        // Special case for extension management
                        } else if tool_name == MANAGE_EXTENSIONS_TOOL_NAME_COMPLETE {
                            InspectionAction::RequireApproval(Some(
                                "Extension management requires approval for security".to_string(),
                            ))
                        } else if goose_mode == GooseMode::SmartApprove
                            && !is_mutating_request(tool_name, tool_call.arguments.as_ref())
                            && matches!(
                                permission_manager.get_smart_approve_permission(
                                    &permission_storage_key(
                                        tool_name,
                                        tool_call.arguments.as_ref()
                                    )
                                ),
                                None | Some(PermissionLevel::AlwaysAllow)
                            )
                        {
                            llm_detect_candidates.push(request);
                            continue;
                        // Default: require approval for unknown tools
                        } else {
                            InspectionAction::RequireApproval(None)
                        }
                    }
                };

                let reason = match &action {
                    InspectionAction::Allow => {
                        if goose_mode == GooseMode::Auto {
                            "Auto mode - all tools approved".to_string()
                        } else if self
                            .smart_approve_read_only(tool_name, tool_call.arguments.as_ref())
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
    use crate::conversation::message::MessageContent;
    use crate::providers::base::{
        stream_from_single_message, MessageStream, Provider, ProviderUsage, Usage,
    };
    use crate::session::SessionType;
    use goose_test_support::TEST_SESSION_ID;
    use oi_kit_providers::errors::ProviderError;
    use oi_kit_providers::model::ModelConfig;
    use rmcp::model::CallToolRequestParams;
    use rmcp::object;
    use std::sync::atomic::{AtomicUsize, Ordering};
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

    fn manage_inspector_with(stored: &[(&str, PermissionLevel)]) -> PermissionInspector {
        let pm = Arc::new(PermissionManager::new(tempfile::tempdir().unwrap().keep()));
        for (key, level) in stored {
            pm.update_user_permission(key, level.clone());
        }
        let sessions = Arc::new(crate::session::SessionManager::new(
            tempfile::tempdir().unwrap().keep(),
        ));
        PermissionInspector::new(pm, Default::default(), sessions)
    }

    fn manage_security_approval() -> InspectionAction {
        InspectionAction::RequireApproval(Some(
            "Extension management requires approval for security".to_string(),
        ))
    }

    #[test]
    fn legacy_manage_never_allow_beats_combined_always_allow_for_read_only_actions() {
        let cases = [
            (
                "extensionmanager__search_available_extensions",
                object!({"action": "list"}),
            ),
            (
                "extensionmanager__list_resources",
                object!({"action": "list_resources", "extension_name": "todo"}),
            ),
            (
                "extensionmanager__read_resource",
                object!({"action": "read_resource", "uri": "ui://x", "extension_name": "todo"}),
            ),
        ];
        for (legacy, args) in cases {
            let inspector = manage_inspector_with(&[
                (
                    MANAGE_EXTENSIONS_TOOL_NAME_COMPLETE,
                    PermissionLevel::AlwaysAllow,
                ),
                (legacy, PermissionLevel::NeverAllow),
            ]);
            for mode in [GooseMode::Approve, GooseMode::SmartApprove] {
                assert_eq!(
                    inspector.action_for_tool(
                        MANAGE_EXTENSIONS_TOOL_NAME_COMPLETE,
                        Some(&args),
                        mode
                    ),
                    InspectionAction::Deny,
                    "legacy {legacy} in {mode:?}"
                );
            }
            let ask = manage_inspector_with(&[
                (
                    MANAGE_EXTENSIONS_TOOL_NAME_COMPLETE,
                    PermissionLevel::AskBefore,
                ),
                (legacy, PermissionLevel::AlwaysAllow),
            ]);
            assert_eq!(
                ask.action_for_tool(
                    MANAGE_EXTENSIONS_TOOL_NAME_COMPLETE,
                    Some(&args),
                    GooseMode::Approve
                ),
                InspectionAction::RequireApproval(None),
                "combined AskBefore for {legacy}"
            );
        }
    }

    #[tokio::test]
    async fn action_scoped_enable_always_allow_only_authorizes_enable() {
        let inspector = manage_inspector_with(&[(
            "manage_extensions_and_skills:enable",
            PermissionLevel::AlwaysAllow,
        )]);
        let enable = object!({"action": "enable", "name": "todo"});
        let disable = object!({"action": "disable", "name": "todo"});
        let list = object!({"action": "list"});
        for mode in [GooseMode::Approve, GooseMode::SmartApprove] {
            assert_eq!(
                inspector.action_for_tool(
                    MANAGE_EXTENSIONS_TOOL_NAME_COMPLETE,
                    Some(&enable),
                    mode
                ),
                InspectionAction::Allow,
                "enable in {mode:?}"
            );
            assert_eq!(
                inspector.action_for_tool(
                    MANAGE_EXTENSIONS_TOOL_NAME_COMPLETE,
                    Some(&disable),
                    mode
                ),
                manage_security_approval(),
                "disable in {mode:?}"
            );
        }
        assert_eq!(
            inspector.action_for_tool(
                MANAGE_EXTENSIONS_TOOL_NAME_COMPLETE,
                Some(&list),
                GooseMode::Approve
            ),
            manage_security_approval()
        );
        assert_eq!(
            inspector.action_for_tool(
                MANAGE_EXTENSIONS_TOOL_NAME_COMPLETE,
                Some(&list),
                GooseMode::SmartApprove
            ),
            InspectionAction::Allow
        );
    }

    #[test]
    fn scoped_manage_permissions_combine_most_restrictive_with_legacy() {
        let enable = object!({"action": "enable", "name": "todo"});
        let scoped_never = manage_inspector_with(&[
            (
                "manage_extensions_and_skills:enable",
                PermissionLevel::NeverAllow,
            ),
            (
                MANAGE_EXTENSIONS_TOOL_NAME_COMPLETE,
                PermissionLevel::AlwaysAllow,
            ),
            (
                "extensionmanager__manage_extensions",
                PermissionLevel::AlwaysAllow,
            ),
        ]);
        assert_eq!(
            scoped_never.action_for_tool(
                MANAGE_EXTENSIONS_TOOL_NAME_COMPLETE,
                Some(&enable),
                GooseMode::Approve
            ),
            InspectionAction::Deny
        );
        assert_eq!(
            scoped_never.action_for_tool(
                MANAGE_EXTENSIONS_TOOL_NAME_COMPLETE,
                Some(&object!({"action": "list"})),
                GooseMode::SmartApprove
            ),
            InspectionAction::Allow
        );
        let scoped_ask = manage_inspector_with(&[
            (
                "manage_extensions_and_skills:enable",
                PermissionLevel::AskBefore,
            ),
            (
                "extensionmanager__manage_extensions",
                PermissionLevel::AlwaysAllow,
            ),
        ]);
        assert_eq!(
            scoped_ask.action_for_tool(
                MANAGE_EXTENSIONS_TOOL_NAME_COMPLETE,
                Some(&enable),
                GooseMode::Approve
            ),
            InspectionAction::RequireApproval(None)
        );
        let scoped_allow_legacy_never = manage_inspector_with(&[
            (
                "manage_extensions_and_skills:enable",
                PermissionLevel::AlwaysAllow,
            ),
            (
                "extensionmanager__manage_extensions",
                PermissionLevel::NeverAllow,
            ),
        ]);
        assert_eq!(
            scoped_allow_legacy_never.action_for_tool(
                MANAGE_EXTENSIONS_TOOL_NAME_COMPLETE,
                Some(&enable),
                GooseMode::Approve
            ),
            InspectionAction::Deny
        );
    }

    #[tokio::test]
    async fn manage_extension_read_only_actions_skip_smart_approve_prompt() {
        let pm = Arc::new(PermissionManager::new(tempfile::tempdir().unwrap().keep()));
        let sessions = Arc::new(crate::session::SessionManager::new(
            tempfile::tempdir().unwrap().keep(),
        ));
        let inspector = PermissionInspector::new(pm, Default::default(), sessions);
        let approval = InspectionAction::RequireApproval(Some(
            "Extension management requires approval for security".to_string(),
        ));
        for (action, expected) in [
            ("list", InspectionAction::Allow),
            ("read_resource", InspectionAction::Allow),
            ("enable", approval.clone()),
            ("disable", approval),
        ] {
            let args = object!({"action": action});
            assert_eq!(
                inspector.action_for_tool(
                    MANAGE_EXTENSIONS_TOOL_NAME_COMPLETE,
                    Some(&args),
                    GooseMode::SmartApprove,
                ),
                expected,
                "action_for_tool for {action}"
            );
            let req = ToolRequest {
                id: "req".into(),
                tool_call: Ok(
                    CallToolRequestParams::new(MANAGE_EXTENSIONS_TOOL_NAME_COMPLETE)
                        .with_arguments(args),
                ),
                metadata: None,
                tool_meta: None,
            };
            let results = inspector
                .inspect(
                    goose_test_support::TEST_SESSION_ID,
                    &[req],
                    &[],
                    GooseMode::SmartApprove,
                )
                .await
                .unwrap();
            assert_eq!(results[0].action, expected, "{action}");
        }
    }

    #[test]
    fn legacy_manage_permissions_apply_to_the_matching_action_only() {
        let pm = Arc::new(PermissionManager::new(tempfile::tempdir().unwrap().keep()));
        pm.update_user_permission(
            "extensionmanager__search_available_extensions",
            PermissionLevel::AskBefore,
        );
        pm.update_user_permission(
            "extensionmanager__manage_extensions",
            PermissionLevel::AlwaysAllow,
        );
        let inspector = PermissionInspector::new(
            Arc::clone(&pm),
            Default::default(),
            Arc::new(crate::session::SessionManager::new(
                tempfile::tempdir().unwrap().keep(),
            )),
        );
        let list = object!({"action": "list"});
        let enable = object!({"action": "enable", "name": "todo"});
        let read = object!({"action": "read_resource", "uri": "ui://x", "extension_name": "todo"});
        let action = |args: &JsonObject| {
            inspector.action_for_tool(
                MANAGE_EXTENSIONS_TOOL_NAME_COMPLETE,
                Some(args),
                GooseMode::SmartApprove,
            )
        };
        assert_eq!(action(&list), InspectionAction::RequireApproval(None));
        assert_eq!(action(&enable), InspectionAction::Allow);
        assert_eq!(action(&read), InspectionAction::Allow);
    }

    #[tokio::test]
    async fn legacy_manage_permission_denies_read_resource_in_smart_approve_and_approve() {
        let pm = Arc::new(PermissionManager::new(tempfile::tempdir().unwrap().keep()));
        pm.update_user_permission(
            "extensionmanager__read_resource",
            PermissionLevel::NeverAllow,
        );
        let sessions = Arc::new(crate::session::SessionManager::new(
            tempfile::tempdir().unwrap().keep(),
        ));
        let inspector = PermissionInspector::new(Arc::clone(&pm), Default::default(), sessions);
        let args = object!({"action": "read_resource", "uri": "ui://x", "extension_name": "todo"});
        for (label, mode) in [
            ("smart_approve", GooseMode::SmartApprove),
            ("approve", GooseMode::Approve),
        ] {
            assert_eq!(
                inspector.action_for_tool(MANAGE_EXTENSIONS_TOOL_NAME_COMPLETE, Some(&args), mode),
                InspectionAction::Deny,
                "action_for_tool {label}"
            );
            let req = ToolRequest {
                id: "req".into(),
                tool_call: Ok(
                    CallToolRequestParams::new(MANAGE_EXTENSIONS_TOOL_NAME_COMPLETE)
                        .with_arguments(args.clone()),
                ),
                metadata: None,
                tool_meta: None,
            };
            let results = inspector
                .inspect(goose_test_support::TEST_SESSION_ID, &[req], &[], mode)
                .await
                .unwrap();
            assert_eq!(results[0].action, InspectionAction::Deny, "inspect {label}");
        }
    }

    fn stored_send_action(
        stored: &[(&str, PermissionLevel)],
        arguments: &JsonObject,
        mode: GooseMode,
    ) -> InspectionAction {
        manage_inspector_with(stored).action_for_tool("send_message", Some(arguments), mode)
    }

    #[test]
    fn always_allow_on_a_listing_does_not_authorize_a_send() {
        let send = object!({"to": "Planner", "message": "hello"});
        let list = object!({});
        let listing_allow = [("send_message", PermissionLevel::AlwaysAllow)];
        for mode in [GooseMode::Approve, GooseMode::SmartApprove] {
            assert_eq!(
                stored_send_action(&listing_allow, &list, mode),
                InspectionAction::Allow
            );
            assert_eq!(
                stored_send_action(&listing_allow, &send, mode),
                InspectionAction::RequireApproval(None)
            );
        }
        let send_allow = [("send_message:send", PermissionLevel::AlwaysAllow)];
        assert_eq!(
            stored_send_action(&send_allow, &send, GooseMode::Approve),
            InspectionAction::Allow
        );
        assert_eq!(
            stored_send_action(&send_allow, &list, GooseMode::Approve),
            InspectionAction::RequireApproval(None)
        );
        let never = [
            ("send_message:send", PermissionLevel::AlwaysAllow),
            ("send_message", PermissionLevel::NeverAllow),
        ];
        assert_eq!(
            stored_send_action(&never, &send, GooseMode::Approve),
            InspectionAction::Deny
        );
        let ask = [
            ("send_message:send", PermissionLevel::AlwaysAllow),
            ("send_message", PermissionLevel::AskBefore),
        ];
        assert_eq!(
            stored_send_action(&ask, &send, GooseMode::Approve),
            InspectionAction::RequireApproval(None)
        );
    }

    #[test]
    fn legacy_agent_messages_permissions_only_restrict_send_message() {
        let send = object!({"to": "Planner", "message": "hello"});
        let list = object!({});
        let never_send = [("agent_messages__send_message", PermissionLevel::NeverAllow)];
        for mode in [GooseMode::Approve, GooseMode::SmartApprove] {
            assert_eq!(
                stored_send_action(&never_send, &send, mode),
                InspectionAction::Deny
            );
            assert_eq!(
                stored_send_action(&never_send, &list, mode),
                InspectionAction::Deny
            );
        }
        let never_list = [("agent_messages__list_chats", PermissionLevel::NeverAllow)];
        assert_eq!(
            stored_send_action(&never_list, &list, GooseMode::Approve),
            InspectionAction::Deny
        );
        assert_eq!(
            stored_send_action(&never_list, &send, GooseMode::Approve),
            InspectionAction::RequireApproval(None)
        );
        let always_send = [("agent_messages__send_message", PermissionLevel::AlwaysAllow)];
        assert_eq!(
            stored_send_action(&always_send, &send, GooseMode::Approve),
            InspectionAction::RequireApproval(None)
        );
        let always_list = [("agent_messages__list_chats", PermissionLevel::AlwaysAllow)];
        assert_eq!(
            stored_send_action(&always_list, &list, GooseMode::Approve),
            InspectionAction::RequireApproval(None)
        );
        let allow_ask_legacy = [
            ("send_message:send", PermissionLevel::AlwaysAllow),
            ("agent_messages__send_message", PermissionLevel::AskBefore),
        ];
        assert_eq!(
            stored_send_action(&allow_ask_legacy, &send, GooseMode::Approve),
            InspectionAction::RequireApproval(None)
        );
    }

    static STUB_CALLS: AtomicUsize = AtomicUsize::new(0);

    struct ReadOnlyStubProvider;

    #[async_trait]
    impl Provider for ReadOnlyStubProvider {
        fn get_name(&self) -> &str {
            "read-only-stub"
        }
        async fn stream(
            &self,
            _: &ModelConfig,
            _: &str,
            _: &[Message],
            _: &[Tool],
        ) -> Result<MessageStream, ProviderError> {
            STUB_CALLS.fetch_add(1, Ordering::SeqCst);
            let call = CallToolRequestParams::new("platform__tool_by_tool_permission")
                .with_arguments(object!({"read_only_request_ids": ["req"]}));
            let content = MessageContent::tool_request("stub", Ok(call));
            let message = Message::new(rmcp::model::Role::Assistant, 0, vec![content]);
            let usage = ProviderUsage::new("stub".into(), Usage::default());
            Ok(stream_from_single_message(message, usage))
        }
    }

    async fn inspector_with_stub() -> PermissionInspector {
        let dir = tempfile::tempdir().unwrap().keep();
        let sessions = Arc::new(crate::session::SessionManager::new(dir.clone()));
        let created = sessions.create_session_with_id(
            TEST_SESSION_ID,
            dir.clone(),
            "stub".into(),
            SessionType::User,
            GooseMode::SmartApprove,
        );
        created.await.unwrap();
        let model = ModelConfig::new("stub-model");
        let updated = sessions.update_model_config_and_extension_data(
            TEST_SESSION_ID,
            Some("read-only-stub"),
            &model,
            |_| {},
        );
        updated.await.unwrap();
        let providers = Arc::new(ProviderManager::default());
        providers
            .set_provider(TEST_SESSION_ID, Arc::new(ReadOnlyStubProvider))
            .await;
        let pm = Arc::new(PermissionManager::new(dir));
        PermissionInspector::new(pm, providers, sessions)
    }

    fn call(tool: &'static str, arguments: JsonObject) -> ToolRequest {
        ToolRequest {
            id: "req".into(),
            tool_call: Ok(CallToolRequestParams::new(tool).with_arguments(arguments)),
            metadata: None,
            tool_meta: None,
        }
    }

    async fn check(insp: &PermissionInspector, req: ToolRequest) -> InspectionAction {
        insp.inspect(TEST_SESSION_ID, &[req], &[], GooseMode::SmartApprove)
            .await
            .unwrap()
            .remove(0)
            .action
    }

    #[tokio::test]
    async fn smart_approve_judge_excludes_sends_and_allows_listings() {
        let insp = inspector_with_stub().await;
        let send = call("send_message", object!({"to": "Planner", "message": "hi"}));
        let listing = call("send_message", object!({}));
        let manage_args = object!({"action": "enable"});
        let manage = call(MANAGE_EXTENSIONS_TOOL_NAME_COMPLETE, manage_args);
        let blocked = InspectionAction::RequireApproval(Some(
            "Extension management requires approval for security".to_string(),
        ));
        let approval = InspectionAction::RequireApproval(None);
        let allowed = InspectionAction::Allow;
        assert_eq!(check(&insp, manage).await, blocked);
        assert_eq!(check(&insp, send.clone()).await, approval);
        assert_eq!(check(&insp, listing.clone()).await, allowed);
        assert_eq!(STUB_CALLS.load(Ordering::SeqCst), 0);

        cache_non_readonly_decision(&insp.permission_manager, &send, false);
        let pm = &insp.permission_manager;
        let stored = pm.get_smart_approve_permission("send_message:send");
        assert_eq!(stored, Some(PermissionLevel::AskBefore));
        assert_eq!(pm.get_smart_approve_permission("send_message"), None);
        assert_eq!(check(&insp, listing).await, allowed);
    }
}
