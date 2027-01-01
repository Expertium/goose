mod registry;
pub(crate) use registry::is_platform;
pub use registry::PlatformExtensions;
pub mod agent_messages;
#[cfg(feature = "tree-sitter")]
pub mod analyze;
#[cfg(feature = "platform-apps")]
pub mod apps;
pub mod developer;
pub mod ext_manager;
pub(crate) mod native_tools;
#[cfg(feature = "scheduler")]
pub mod scheduler;
pub mod summarize;
pub mod summon;
pub mod todo;

use std::collections::HashMap;

use crate::agents::ExtensionConfig as Ext;
use crate::config::extensions::{get_extension_by_name, name_to_key};
use crate::config::Config;

mod client;
pub use client::PlatformExtension;
use once_cell::sync::Lazy;

pub use ext_manager::MANAGE_EXTENSIONS_TOOL_NAME_COMPLETE;

// These are used by integration tests in crates/goose/tests/
#[allow(unused_imports)]
pub use ext_manager::MANAGE_EXTENSIONS_TOOL_NAME;
#[allow(unused_imports)]
pub use ext_manager::SEARCH_AVAILABLE_EXTENSIONS_TOOL_NAME;

pub static PLATFORM_EXTENSIONS: Lazy<HashMap<&'static str, PlatformExtensionDef>> = Lazy::new(
    || {
        let mut map = HashMap::new();

        map.insert(
            agent_messages::EXTENSION_NAME,
            PlatformExtensionDef {
                name: agent_messages::EXTENSION_NAME,
                display_name: "Agent Messages",
                description: "Send messages to agents in other chats and wake idle chats",
                default_enabled: true,
                unprefixed_tools: false,
                hidden: false,
                client_factory: |ctx| {
                    Some(Box::new(
                        agent_messages::AgentMessagesClient::new(ctx).unwrap(),
                    ))
                },
            },
        );

        #[cfg(feature = "tree-sitter")]
        map.insert(
            analyze::EXTENSION_NAME,
            PlatformExtensionDef {
                name: analyze::EXTENSION_NAME,
                display_name: "Analyze",
                description:
                    "Analyze code structure with tree-sitter: directory overviews, file details, symbol call graphs",
                default_enabled: true,
                unprefixed_tools: true,
                hidden: false,
                client_factory: |ctx| Some(Box::new(analyze::AnalyzeClient::new(ctx).unwrap())),
            },
        );

        map.insert(
            todo::EXTENSION_NAME,
            PlatformExtensionDef {
                name: todo::EXTENSION_NAME,
                display_name: "Todo",
                description:
                    "Enable a todo list for goose so it can keep track of what it is doing",
                default_enabled: false,
                unprefixed_tools: false,
                hidden: false,
                client_factory: |ctx| Some(Box::new(todo::TodoClient::new(ctx).unwrap())),
            },
        );

        #[cfg(feature = "platform-apps")]
        map.insert(
            apps::EXTENSION_NAME,
            PlatformExtensionDef {
                name: apps::EXTENSION_NAME,
                display_name: "Apps",
                description:
                    "Create and manage custom Goose apps through chat. Apps are HTML/CSS/JavaScript and run in sandboxed windows.",
                default_enabled: true,
                unprefixed_tools: false,
                hidden: false,
                client_factory: |ctx| Some(Box::new(apps::AppsManagerClient::new(ctx).unwrap())),
            },
        );

        map.insert(
            "extensionmanager",
            PlatformExtensionDef {
                name: ext_manager::EXTENSION_NAME,
                display_name: "Extension Manager",
                description:
                    "Enable extension management tools for discovering, enabling, and disabling extensions",
                default_enabled: true,
                unprefixed_tools: false,
                hidden: false,
                client_factory: |ctx| Some(Box::new(ext_manager::ExtensionManagerClient::new(ctx).unwrap())),
            },
        );

        #[cfg(feature = "scheduler")]
        map.insert(
            scheduler::EXTENSION_NAME,
            PlatformExtensionDef {
                name: scheduler::EXTENSION_NAME,
                display_name: "Scheduler",
                description: "Create and manage scheduled recipe execution",
                default_enabled: true,
                unprefixed_tools: false,
                hidden: true,
                client_factory: |ctx| {
                    scheduler::SchedulerClient::new(ctx).map(|client| Box::new(client) as _)
                },
            },
        );

        map.insert(
            summon::EXTENSION_NAME,
            PlatformExtensionDef {
                name: summon::EXTENSION_NAME,
                display_name: "Summon",
                description: "Load knowledge and delegate tasks to subagents",
                default_enabled: true,
                unprefixed_tools: true,
                hidden: false,
                client_factory: |ctx| Some(Box::new(summon::SummonClient::new(ctx).unwrap())),
            },
        );

        map.insert(
            summarize::EXTENSION_NAME,
            PlatformExtensionDef {
                name: summarize::EXTENSION_NAME,
                display_name: "Summarize",
                description: "Load files/directories and get an LLM summary in a single call",
                default_enabled: false,
                unprefixed_tools: false,
                hidden: false,
                client_factory: |ctx| Some(Box::new(summarize::SummarizeClient::new(ctx).unwrap())),
            },
        );

        map
    },
);

#[derive(Clone)]
pub struct PlatformExtensionContext {
    pub providers: std::sync::Arc<crate::agents::provider_manager::ProviderManager>,
    pub session_manager: std::sync::Arc<crate::session::SessionManager>,
    pub scheduler: Option<std::sync::Arc<dyn crate::scheduler_trait::SchedulerTrait>>,
}

impl PlatformExtensionContext {
    pub async fn provider_for_session(
        &self,
        session_id: &str,
    ) -> Result<std::sync::Arc<dyn crate::providers::base::Provider>, String> {
        let session = self
            .session_manager
            .get_session(session_id, false)
            .await
            .map_err(|e| e.to_string())?;
        self.providers
            .provider_for(&session)
            .await
            .map_err(|e| e.to_string())
    }

    pub async fn model_config_for_session(
        &self,
        session_id: &str,
    ) -> Result<oi_kit_providers::model::ModelConfig, String> {
        if let Ok(session) = self.session_manager.get_session(session_id, false).await {
            if let Some(model_config) = session.model_config {
                return Ok(model_config);
            }
        }

        let config = crate::config::Config::global();
        let provider_name = config
            .get_goose_provider()
            .map_err(|_| "Could not resolve model config: missing provider".to_string())?;
        let model_name = config
            .get_goose_model()
            .map_err(|_| "Could not resolve model config: missing model".to_string())?;
        crate::model_config::model_config_from_user_config(&provider_name, &model_name)
            .map_err(|e| format!("Could not resolve model config: {e}"))
    }

    pub fn result_with_platform_notification(
        &self,
        mut result: rmcp::model::CallToolResult,
        extension_name: impl Into<String>,
        event_type: impl Into<String>,
        mut additional_params: serde_json::Map<String, serde_json::Value>,
    ) -> rmcp::model::CallToolResult {
        additional_params.insert("extension".to_string(), extension_name.into().into());
        additional_params.insert("event_type".to_string(), event_type.into().into());

        let meta_value = serde_json::json!({
            "platform_notification": {
                "method": "platform_event",
                "params": additional_params
            }
        });

        if let Some(ref mut meta) = result.meta {
            if let Some(obj) = meta_value.as_object() {
                for (k, v) in obj {
                    meta.0.insert(k.clone(), v.clone());
                }
            }
        } else {
            result.meta = Some(rmcp::model::MetaObject(
                meta_value.as_object().unwrap().clone(),
            ));
        }

        result
    }
}

/// Definition for a platform extension that runs in-process with direct agent access.
#[derive(Debug, Clone)]
pub struct PlatformExtensionDef {
    pub name: &'static str,
    pub display_name: &'static str,
    pub description: &'static str,
    pub default_enabled: bool,
    /// If true, tools are exposed without extension prefix for intuitive first-class use.
    pub unprefixed_tools: bool,
    /// If true, the extension is not shown in the UI or discoverable via search_available_extensions.
    pub hidden: bool,
    pub client_factory: fn(PlatformExtensionContext) -> Option<Box<dyn PlatformExtension>>,
}

/// Extensions removed from the platform registry. Legacy configs for them are
/// ignored instead of being treated as MCP extensions that cannot start.
pub(crate) const LEGACY_REMOVED_EXTENSIONS: [&str; 4] =
    ["code_execution", "developer", "chatrecall", "tom"];

pub(crate) fn is_legacy_removed_extension(name: &str) -> bool {
    let key = crate::config::extensions::name_to_key(name);
    LEGACY_REMOVED_EXTENSIONS.contains(&key.as_str())
}

/// Returns true if the named extension's tools are exposed unprefixed in code execution mode.
pub(crate) fn is_native_tool_name(name: &str) -> bool {
    developer::is_native_tool_name(name) || native_tools::is_native_tool_name(name)
}

pub fn is_unprefixed_extension(name: &str) -> bool {
    is_unprefixed_with(name, get_extension_by_name(name).as_ref())
}
/// Removed extensions whose tools were unprefixed while they existed; the other
/// removed names (chatrecall, tom) always had prefixed tools.
const LEGACY_UNPREFIXED_EXTENSIONS: [&str; 2] = ["code_execution", "developer"];

pub(crate) fn is_unprefixed_with(name: &str, configured: Option<&Ext>) -> bool {
    let key = name_to_key(name);
    if let Some(def) = PLATFORM_EXTENSIONS.get(key.as_str()) {
        return def.unprefixed_tools;
    }
    LEGACY_UNPREFIXED_EXTENSIONS.contains(&key.as_str())
        && !matches!(configured, Some(Ext::External { .. }))
}

/// Settings the removed `tom` extension was the only reader of.
pub(crate) const REMOVED_TOM_SETTINGS: [&str; 2] =
    ["GOOSE_MOIM_MESSAGE_TEXT", "GOOSE_MOIM_MESSAGE_FILE"];

/// One warning for each removed `tom` setting that is still set: the value is
/// ignored now, so the user has to learn that the instruction no longer applies.
pub(crate) fn removed_tom_setting_warnings(lookup: impl Fn(&str) -> Option<String>) -> Vec<String> {
    REMOVED_TOM_SETTINGS
        .iter()
        .filter(|key| lookup(key).is_some_and(|value| !value.trim().is_empty()))
        .map(|key| {
            format!(
                "{key} is set but ignored: the tom extension that read it was removed. \
                 Put persistent instructions in a .goosehints file or a recipe instead."
            )
        })
        .collect()
}

/// Logs entries for removed extensions in any config layer (read-only layers are
/// pruned silently by the read migration) when the backend starts.
pub(crate) fn warn_removed_extension_config(config: &Config) {
    for name in crate::config::extensions::removed_extensions_in_config_layers(config) {
        tracing::warn!("{}", crate::config::removed_extension_warning(&name));
    }
}

/// Logs the removed `tom` settings when the backend starts.
pub(crate) fn warn_removed_tom_settings() {
    let lookup = |key: &str| Config::global().get_param::<String>(key).ok();
    for warning in removed_tom_setting_warnings(lookup) {
        tracing::warn!("{warning}");
    }
}

pub fn is_hidden_extension(name: &str) -> bool {
    PLATFORM_EXTENSIONS
        .get(crate::config::extensions::name_to_key(name).as_str())
        .is_some_and(|def| def.hidden)
}

#[cfg(test)]
mod removed_extension_tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tracing::Subscriber;
    use tracing_subscriber::layer::SubscriberExt;

    #[derive(Clone, Default)]
    struct CapturedLogs(Arc<Mutex<Vec<String>>>);

    impl<S: Subscriber> tracing_subscriber::Layer<S> for CapturedLogs {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            struct Message(String);
            impl tracing::field::Visit for Message {
                fn record_debug(&mut self, _: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                    self.0 = format!("{value:?}").trim_matches('"').to_string();
                }
                fn record_str(&mut self, _: &tracing::field::Field, value: &str) {
                    self.0 = value.to_string();
                }
            }
            let mut message = Message(String::new());
            event.record(&mut message);
            self.0
                .lock()
                .unwrap()
                .push(format!("{:?} {}", event.metadata().level(), message.0));
        }
    }

    fn capture(run: impl FnOnce()) -> Vec<String> {
        let logs = CapturedLogs::default();
        let subscriber = tracing_subscriber::registry().with(logs.clone());
        tracing::subscriber::with_default(subscriber, run);
        let result = logs.0.lock().unwrap().clone();
        result
    }

    #[test]
    fn removed_tom_settings_are_reported_when_set() {
        let lookup = |key: &str| match key {
            "GOOSE_MOIM_MESSAGE_TEXT" => Some("always answer in French".to_string()),
            "GOOSE_MOIM_MESSAGE_FILE" => Some("   ".to_string()),
            _ => None,
        };
        let warnings = removed_tom_setting_warnings(lookup);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("GOOSE_MOIM_MESSAGE_TEXT"));
        assert!(warnings[0].contains(".goosehints"));
        assert!(removed_tom_setting_warnings(|_| None).is_empty());
    }

    #[test]
    fn starting_the_backend_warns_when_moim_settings_are_still_set() {
        let _guard = env_lock::lock_env([
            ("GOOSE_MOIM_MESSAGE_TEXT", Some("always answer in French")),
            ("GOOSE_MOIM_MESSAGE_FILE", Some("/tmp/moim.md")),
        ]);
        let logs = capture(warn_removed_tom_settings);
        let warnings: Vec<_> = logs
            .iter()
            .filter(|log| log.contains("GOOSE_MOIM_MESSAGE"))
            .collect();
        assert_eq!(warnings.len(), 2, "{logs:?}");
        assert!(
            warnings.iter().all(|log| log.contains("Level(Warn)")),
            "{logs:?}"
        );
    }

    #[test]
    fn startup_warns_about_removed_extension_in_a_lower_config_layer() {
        let dir = tempfile::tempdir().unwrap();
        let lower = dir.path().join("system.yaml");
        let writable = dir.path().join("config.yaml");
        std::fs::write(
            &lower,
            "extensions:\n  tom:\n    type: builtin\n    name: tom\n    enabled: false\n",
        )
        .unwrap();
        std::fs::write(&writable, "extensions: {}\n").unwrap();
        let config =
            Config::new_with_config_paths(vec![lower, writable], dir.path().join("secrets.yaml"))
                .unwrap();
        let logs = capture(|| warn_removed_extension_config(&config));
        assert!(
            logs.iter()
                .any(|log| log.contains("tom") && log.contains("GOOSE_MOIM")),
            "{logs:?}"
        );
    }

    #[test]
    fn removed_tom_extension_stays_prefixed() {
        assert!(!is_unprefixed_with("tom", None));
        assert!(!is_unprefixed_with("chatrecall", None));
        assert!(is_unprefixed_with("developer", None));
        assert!(is_unprefixed_with("code_execution", None));
        let external_tom = Ext::External(oi_kit_agent::extension::ExtensionConfig::Stdio {
            name: "tom".to_string(),
            description: String::new(),
            cmd: "echo".to_string(),
            args: vec![],
            envs: Default::default(),
            env_keys: vec![],
            timeout: None,
            cwd: None,
            bundled: None,
            available_tools: vec![],
        });
        assert!(!is_unprefixed_with("tom", Some(&external_tom)));
    }
}
