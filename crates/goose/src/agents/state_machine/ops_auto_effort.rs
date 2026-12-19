use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use oi_kit_providers::conversation::{effective_role, Conversation, EffectiveRole};
use oi_kit_providers::decision::{
    DecisionAnswer, DecisionProvider, DecisionQuestion, DecisionRequest,
};
use oi_kit_providers::thinking::ThinkingEffort;
use serde::{Deserialize, Serialize};

use super::{
    applied, last_effective_role, messages_since_kickoff, not_applicable, ConversationEffect,
    Emitter, GooseEffect, Operation, OperationResult, CLIENT_LOG,
};
use crate::session::extension_data::{ExtensionData, ExtensionState};
use crate::session::Session;

const DECISION: &str = "decision";
const OPERATION: &str = "auto_effort";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub(crate) struct AgentThinkingEffort {
    pub effort: ThinkingEffort,
}

impl ExtensionState for AgentThinkingEffort {
    const EXTENSION_NAME: &'static str = "agent_thinking_effort";
    const VERSION: &'static str = "v0";
}

fn clear_state<S: ExtensionState>(data: &mut ExtensionData) -> bool {
    let key = format!("{}.{}", S::EXTENSION_NAME, S::VERSION);
    data.extension_states.remove(&key).is_some()
}

pub(super) fn manual_thinking_effort(session: &Session) -> Option<ThinkingEffort> {
    AgentThinkingEffort::from_extension_data(&session.extension_data)
        .map(|selected| selected.effort)
}

pub(crate) fn has_manual_thinking_effort(session: &Session) -> bool {
    manual_thinking_effort(session).is_some()
        || AgentRawThinkingEffort::from_extension_data(&session.extension_data).is_some()
        || crate::agents::provider_manager::model_config_for(session)
            .is_ok_and(|config| config.request_param::<String>("thinking_effort").is_some())
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub(crate) struct AgentRawThinkingEffort {
    pub value: String,
}

impl ExtensionState for AgentRawThinkingEffort {
    const EXTENSION_NAME: &'static str = "agent_thinking_effort_raw";
    const VERSION: &'static str = "v0";
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub(crate) struct AgentTurnThinkingEffort {
    pub effort: ThinkingEffort,
    pub kickoff_message_id: String,
}

impl ExtensionState for AgentTurnThinkingEffort {
    const EXTENSION_NAME: &'static str = "agent_turn_thinking_effort";
    const VERSION: &'static str = "v0";
}

pub(crate) fn clear_manual_thinking_effort(data: &mut ExtensionData) {
    clear_state::<AgentThinkingEffort>(data);
    clear_state::<AgentRawThinkingEffort>(data);
    clear_state::<AgentTurnThinkingEffort>(data);
}

pub(crate) fn turn_thinking_effort(session: &Session) -> Option<ThinkingEffort> {
    let kickoff_id = messages_since_kickoff(session.conversation.as_ref()?)
        .ok()?
        .first()?
        .id
        .clone()?;
    AgentTurnThinkingEffort::from_extension_data(&session.extension_data)
        .filter(|selected| selected.kickoff_message_id == kickoff_id)
        .map(|selected| selected.effort)
}

pub(crate) fn store_raw_thinking_effort(
    extension_data: &mut ExtensionData,
    effort: &str,
) -> Result<()> {
    clear_state::<AgentThinkingEffort>(extension_data);
    clear_state::<AgentTurnThinkingEffort>(extension_data);
    AgentRawThinkingEffort {
        value: effort.to_string(),
    }
    .to_extension_data(extension_data)
}

pub(crate) fn store_manual_thinking_effort(
    extension_data: &mut ExtensionData,
    effort: &str,
) -> Result<()> {
    clear_state::<AgentTurnThinkingEffort>(extension_data);
    match effort.parse::<ThinkingEffort>() {
        Ok(selected) => {
            AgentThinkingEffort { effort: selected }.to_extension_data(extension_data)?;
            clear_state::<AgentRawThinkingEffort>(extension_data);
            Ok(())
        }
        Err(_) => store_raw_thinking_effort(extension_data, effort),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct EffortDecision {
    effort: Option<ThinkingEffort>,
    model: Option<String>,
    confidence: Option<f64>,
    probabilities: HashMap<String, f64>,
}

impl EffortDecision {
    fn fallback() -> Self {
        Self {
            effort: None,
            model: None,
            confidence: None,
            probabilities: HashMap::new(),
        }
    }
}

pub struct AutoEffortOperation {
    provider: Arc<dyn DecisionProvider>,
    model: String,
    efforts: Vec<ThinkingEffort>,
}

impl AutoEffortOperation {
    pub(crate) fn new(
        provider: Arc<dyn DecisionProvider>,
        model: String,
        efforts: Vec<ThinkingEffort>,
    ) -> Self {
        Self {
            provider,
            model,
            efforts,
        }
    }

    async fn classify(&self, request: &str) -> Result<EffortDecision> {
        let criteria = self
            .efforts
            .iter()
            .map(|effort| {
                let description = match effort {
                    ThinkingEffort::Off => {
                        "No reasoning is needed, such as a greeting or a direct factual response."
                    }
                    ThinkingEffort::Low => {
                        "A small amount of reasoning is enough for a simple, well-scoped task."
                    }
                    ThinkingEffort::Medium => {
                        "The task needs several reasoning steps or ordinary coding work."
                    }
                    ThinkingEffort::High => {
                        "The task is complex, ambiguous, or needs careful planning and verification."
                    }
                    ThinkingEffort::Max => {
                        "The task is exceptionally difficult or high stakes and benefits from the deepest available reasoning."
                    }
                };
                (effort.to_string(), description.to_string())
            })
            .collect();
        let mut response = self
            .provider
            .create_decision(&DecisionRequest {
                model: self.model.clone(),
                state: request.into(),
                questions: HashMap::from([(
                    "effort".to_string(),
                    DecisionQuestion::Choice {
                        instructions:
                            "Choose the least thinking effort that can reliably handle this request."
                                .to_string(),
                        criteria,
                    },
                )]),
            })
            .await?;
        let answer = response
            .answers
            .remove("effort")
            .ok_or_else(|| anyhow!("decision provider returned no effort answer"))?;
        let DecisionAnswer::Choice {
            choice,
            confidence,
            probabilities,
        } = answer
        else {
            return Err(anyhow!(
                "decision provider returned a non-choice effort answer"
            ));
        };
        let effort = choice.parse().map_err(anyhow::Error::msg)?;
        if !self.efforts.contains(&effort) {
            return Err(anyhow!(
                "decision provider returned unavailable effort '{effort}'"
            ));
        }

        Ok(EffortDecision {
            effort: Some(effort),
            model: Some(response.model),
            confidence: Some(confidence),
            probabilities,
        })
    }
}

fn classification_request(messages: &[crate::conversation::message::Message]) -> String {
    let kickoff = &messages[0];
    let kickoff_text = kickoff.as_concat_text();
    if crate::agents::execute_commands::parse_slash_command(&kickoff_text)
        .is_some_and(|command| matches!(command.command, "doctor" | "prompt"))
    {
        return kickoff_text;
    }

    messages
        .iter()
        .rev()
        .filter(|message| message.is_agent_visible())
        .find_map(|message| {
            let message = message.agent_visible_content();
            matches!(effective_role(&message), EffectiveRole::User)
                .then(|| message.as_concat_text())
        })
        .unwrap_or_default()
}

pub(super) fn current_turn_effort(conversation: &Conversation) -> Option<ThinkingEffort> {
    let kickoff = messages_since_kickoff(conversation).ok()?.first()?;
    let decision = kickoff.metadata.operation_note(OPERATION, DECISION)?;
    serde_json::from_value::<EffortDecision>(decision.clone())
        .ok()?
        .effort
}

#[async_trait]
impl Operation<Session, GooseEffect> for AutoEffortOperation {
    fn name(&self) -> &'static str {
        OPERATION
    }

    async fn run(
        &self,
        session: &Session,
        conversation: &Conversation,
        emit: &Emitter,
    ) -> Result<OperationResult<GooseEffect>> {
        let messages = messages_since_kickoff(conversation)?;
        let kickoff = &messages[0];
        if has_manual_thinking_effort(session)
            || turn_thinking_effort(session).is_some()
            || self.message_meta(kickoff, DECISION).is_some()
            || !matches!(
                last_effective_role(messages)?,
                EffectiveRole::User | EffectiveRole::Tool
            )
        {
            return not_applicable();
        }

        let request = classification_request(messages);
        if request.trim().is_empty() {
            return not_applicable();
        }

        let decision = tokio::select! {
            _ = emit.cancelled() => return not_applicable(),
            result = self.classify(&request) => match result {
                Ok(decision) => decision,
                Err(error) => {
                    tracing::warn!(%error, "Automatic effort selection failed; using configured effort");
                    EffortDecision::fallback()
                }
            }
        };
        let Some(message_id) = kickoff.id.clone() else {
            return not_applicable();
        };

        let mut effects = Vec::new();
        let client_log = decision.effort.map(|effort| format!("thinking {effort}"));
        effects.push(
            ConversationEffect::SetMessageOperationNote {
                message_id: message_id.clone(),
                operation: self.name().to_string(),
                key: DECISION.to_string(),
                value: serde_json::to_value(decision)?,
            }
            .into(),
        );
        if let Some(client_log) = client_log {
            effects.push(
                ConversationEffect::SetMessageOperationNote {
                    message_id,
                    operation: self.name().to_string(),
                    key: CLIENT_LOG.to_string(),
                    value: client_log.into(),
                }
                .into(),
            );
        }

        applied(effects)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use super::super::{Emitter, Operation, OperationResult};
    use super::{
        classification_request, AgentRawThinkingEffort, AgentThinkingEffort, AutoEffortOperation,
        DECISION, OPERATION,
    };
    use crate::config::GooseMode;
    use crate::conversation::message::Message;
    use crate::session::extension_data::{ExtensionData, ExtensionState};
    use crate::session::{Session, SessionManager, SessionType};
    use oi_kit_agent::machine::MachineSession;
    use oi_kit_providers::decision::{DecisionProvider, DecisionRequest, DecisionResponse};
    use oi_kit_providers::errors::ProviderError;
    use oi_kit_providers::model::ModelConfig;
    use oi_kit_providers::thinking::ThinkingEffort;

    async fn auto_session(
        extension: impl FnOnce(&mut ExtensionData),
        model_config: Option<ModelConfig>,
        kickoff: Message,
    ) -> (tempfile::TempDir, Session) {
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path().to_path_buf();
        let manager = SessionManager::new(path.clone());
        let created = manager
            .create_session(path, "Effort".into(), SessionType::User, GooseMode::Auto)
            .await
            .unwrap();
        manager.add_message(&created.id, &kickoff).await.unwrap();
        let mut data = manager
            .get_session(&created.id, true)
            .await
            .unwrap()
            .extension_data;
        extension(&mut data);
        let mut update = manager.update(&created.id).extension_data(data);
        if let Some(config) = model_config {
            update = update.model_config(config);
        }
        update.apply().await.unwrap();
        let session = manager.get_session(&created.id, true).await.unwrap();
        (temp_dir, session)
    }

    type AutoEffortRun = (
        OperationResult<crate::agents::state_machine::GooseEffect>,
        usize,
    );

    async fn run_auto_effort(session: &Session) -> AutoEffortRun {
        let provider = Arc::new(CountingDecisionProvider::default());
        let operation = AutoEffortOperation::new(
            provider.clone(),
            "model".to_string(),
            vec![ThinkingEffort::Low],
        );
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let emit = Emitter::new(tx, tokio_util::sync::CancellationToken::new());
        let result = operation
            .run(session, session.conversation.as_ref().unwrap(), &emit)
            .await
            .unwrap();
        (result, provider.calls.load(Ordering::SeqCst))
    }

    #[test]
    fn doctor_classifies_the_typed_command_instead_of_diagnostics() {
        let messages = vec![
            Message::user()
                .with_text("/doctor")
                .with_visibility(true, false),
            Message::user()
                .with_text("system info and private logs")
                .with_visibility(false, true),
        ];

        assert_eq!(classification_request(&messages), "/doctor");
    }

    #[test]
    fn prompt_classifies_the_typed_command_instead_of_extension_content() {
        let messages = vec![
            Message::user()
                .with_text("/prompt private-context topic=rust")
                .with_visibility(true, false),
            Message::user()
                .with_text("extension content containing a credential")
                .with_visibility(false, true),
        ];

        assert_eq!(
            classification_request(&messages),
            "/prompt private-context topic=rust"
        );
    }

    #[tokio::test]
    async fn agent_selected_effort_overrides_an_auto_decision() {
        let mut kickoff = Message::user().with_text("hard problem").with_id("kickoff");
        kickoff.metadata.set_operation_note(
            OPERATION,
            DECISION,
            serde_json::json!({
                "effort": "low",
                "model": "classifier",
                "confidence": 0.9,
                "probabilities": {"low": 0.9}
            }),
        );
        let (_dir, session) = auto_session(
            |data| {
                let marker = AgentThinkingEffort {
                    effort: ThinkingEffort::Max,
                };
                marker.to_extension_data(data).unwrap()
            },
            None,
            kickoff,
        )
        .await;
        assert_eq!(
            super::current_turn_effort(session.conversation.as_ref().unwrap()),
            Some(ThinkingEffort::Low)
        );
        assert_eq!(session.thinking_effort(), Some(ThinkingEffort::Max));
    }

    async fn manual_effort_session(
        marker: Option<&str>,
        configured: Option<&str>,
    ) -> (tempfile::TempDir, Session) {
        let model_config = configured.map(|effort| {
            ModelConfig::new("model").with_merged_request_params(HashMap::from([(
                "thinking_effort".into(),
                effort.into(),
            )]))
        });
        auto_session(
            |data| {
                if let Some(value) = marker {
                    AgentRawThinkingEffort {
                        value: value.into(),
                    }
                    .to_extension_data(data)
                    .unwrap();
                }
            },
            model_config,
            Message::user().with_text("hard problem"),
        )
        .await
    }

    #[tokio::test]
    async fn raw_and_configured_effort_skip_auto_classification() {
        for (marker, configured) in [(Some("xhigh"), Some("xhigh")), (None, Some("max"))] {
            let (_dir, session) = manual_effort_session(marker, configured).await;
            let (result, calls) = run_auto_effort(&session).await;
            assert!(matches!(result, OperationResult::NotApplicable));
            assert_eq!(calls, 0);
            assert_eq!(session.thinking_effort(), Some(ThinkingEffort::Max));
        }
    }

    #[derive(Default)]
    struct CountingDecisionProvider {
        calls: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl DecisionProvider for CountingDecisionProvider {
        async fn create_decision(
            &self,
            _: &DecisionRequest,
        ) -> Result<DecisionResponse, ProviderError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(serde_json::from_value(serde_json::json!({"model": "test", "usage": {}})).unwrap())
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn configured_global_effort_skips_auto_classification_without_session_config() {
        let _env = env_lock::lock_env([
            ("GOOSE_PROVIDER", Some("openai")),
            ("GOOSE_MODEL", Some("o3")),
            ("GOOSE_THINKING_EFFORT", Some("high")),
        ]);
        let (_dir, session) =
            auto_session(|_| {}, None, Message::user().with_text("hard problem")).await;
        let (result, calls) = run_auto_effort(&session).await;
        assert!(matches!(result, OperationResult::NotApplicable));
        assert_eq!(calls, 0);
        assert!(super::has_manual_thinking_effort(&session));
    }
}
