use oi_kit_providers::thinking::ThinkingEffortSupport;
use rmcp::model::{CallToolResult, ContentBlock, JsonObject, Tool};
use serde_json::json;

use std::collections::HashSet;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

use crate::agents::extension::ExtensionConfig;
use crate::agents::platform_extensions::{is_hidden_extension, PLATFORM_EXTENSIONS};
use crate::agents::services::StateMachineServices;
use crate::agents::tool_snapshot::ToolSnapshot;
use crate::config::extensions::{
    get_all_extensions_with_config, get_available_extensions, get_extension_by_name_with_config,
    get_raw_extension_with_config, is_extension_available, name_to_key,
};
use crate::config::is_legacy_removed_config;
use crate::config::Config;
use crate::session::extension_data::EnabledExtensionsState;
use crate::session::{Session, SessionType};

pub(crate) const SET_THINKING_EFFORT_TOOL_NAME: &str = "set_thinking_effort";
pub(crate) const MANAGE_EXTENSIONS_AND_SKILLS_TOOL_NAME: &str = "manage_extensions_and_skills";
const MAX_ITEM_SUMMARY_CHARS: usize = 160;
/// Reserved for the future native send_message tool so extension tools cannot claim the name.
pub(crate) const RESERVED_SEND_MESSAGE_TOOL_NAME: &str = "send_message";

pub(crate) fn is_native_tool_name(name: &str) -> bool {
    is_dispatchable_native_tool_name(name) || name == RESERVED_SEND_MESSAGE_TOOL_NAME
}

pub(crate) fn is_dispatchable_native_tool_name(name: &str) -> bool {
    name == SET_THINKING_EFFORT_TOOL_NAME || name == MANAGE_EXTENSIONS_AND_SKILLS_TOOL_NAME
}

/// Read-only management keeps the auto-allow of the read-only tools it replaced
/// (search_available_extensions, list_resources, read_resource); enabling and
/// disabling extensions still needs approval.
fn requested_manage_action<'a>(
    tool_name: &str,
    arguments: Option<&'a JsonObject>,
) -> Option<&'a str> {
    if tool_name != MANAGE_EXTENSIONS_AND_SKILLS_TOOL_NAME {
        return None;
    }
    Some(
        arguments
            .and_then(|args| args.get("action"))
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|action| !action.is_empty())
            .unwrap_or("list"),
    )
}

pub(crate) fn is_read_only_manage_request(tool_name: &str, arguments: Option<&JsonObject>) -> bool {
    matches!(
        requested_manage_action(tool_name, arguments),
        Some("list" | "inspect" | "list_resources" | "read_resource")
    )
}

/// Legacy `extensionmanager` tool names that a manage request replaces. Stored user
/// permissions on these names still apply to the native tool.
pub(crate) fn legacy_manage_tool_names(
    tool_name: &str,
    arguments: Option<&JsonObject>,
) -> &'static [&'static str] {
    match requested_manage_action(tool_name, arguments) {
        Some("list" | "inspect") => &[
            "extensionmanager__search_available_extensions",
            "search_available_extensions",
        ],
        Some("list_resources") => &["extensionmanager__list_resources", "list_resources"],
        Some("read_resource") => &["extensionmanager__read_resource", "read_resource"],
        Some("enable" | "disable") => &["extensionmanager__manage_extensions", "manage_extensions"],
        _ => &[],
    }
}

pub(crate) fn changes_extension_selection(tool_name: &str, arguments: Option<&JsonObject>) -> bool {
    matches!(
        requested_manage_action(tool_name, arguments),
        Some("enable" | "disable")
    )
}

pub(crate) fn tools(session: &Session) -> Vec<Tool> {
    tools_for_session_type(session.session_type)
}

fn tools_for_session_type(session_type: SessionType) -> Vec<Tool> {
    if session_type == SessionType::SubAgent {
        Vec::new()
    } else {
        vec![
            set_thinking_effort_tool(),
            manage_extensions_and_skills_tool(),
        ]
    }
}

fn set_thinking_effort_tool() -> Tool {
    let schema = json!({"type":"object","properties":{"effort":{"type":"string","enum":["low","medium","high","max"],"description":"Thinking effort level for this session."}},"required":["effort"],"additionalProperties":false});
    Tool::new(
        SET_THINKING_EFFORT_TOOL_NAME,
        "Change the thinking effort for this session. The choice persists for all future turns until you or the user changes it.",
        schema.as_object().expect("schema is an object").clone(),
    )
}

fn manage_extensions_and_skills_tool() -> Tool {
    let schema = json!({"type":"object","properties":{"action":{"type":"string","enum":["list","inspect","enable","disable","list_resources","read_resource"],"description":"Action to perform. Defaults to list. Use list_resources or read_resource for extension MCP resources."},"name":{"type":"string","description":"Extension name for inspect, enable, or disable."},"extension_name":{"type":"string","description":"Extension that owns the resource. Required for read_resource; optional filter for list_resources."},"uri":{"type":"string","description":"Resource URI for read_resource. Required for read_resource."}},"additionalProperties":false});
    Tool::new(
        MANAGE_EXTENSIONS_AND_SKILLS_TOOL_NAME,
        "Manage extensions: list unloaded extensions with one-sentence descriptions, inspect one extension, enable/disable an extension for this session, or list/read extension MCP resources. Enabling and disabling only change this session's extension selection; other sessions and the config stay unchanged.",
        schema.as_object().expect("schema is an object").clone(),
    )
}

fn tool_error(message: impl Into<String>) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(message.into())])
}

pub(crate) async fn call(
    services: Arc<StateMachineServices>,
    session: &Session,
    snapshot: Option<Arc<ToolSnapshot>>,
    name: &str,
    arguments: Option<JsonObject>,
    cancel: CancellationToken,
) -> CallToolResult {
    match name {
        SET_THINKING_EFFORT_TOOL_NAME => {
            if session.session_type == SessionType::SubAgent {
                return tool_error("set_thinking_effort is only available in the main session.");
            }
            let effort = arguments
                .as_ref()
                .and_then(|args| args.get("effort"))
                .and_then(|value| value.as_str())
                .map(str::trim)
                .filter(|effort| !effort.is_empty());
            let Some(effort) = effort else {
                return tool_error("Missing required argument: effort.");
            };
            let effort = match effort {
                "low" | "medium" | "high" | "max" => effort,
                _ => return tool_error("`effort` must be low, medium, high, or max."),
            };
            let provider = match services.providers.provider_for(session).await {
                Ok(provider) => provider,
                Err(error) => return tool_error(error.to_string()),
            };
            let model_config = match crate::agents::provider_manager::model_config_for(session) {
                Ok(config) => config,
                Err(error) => return tool_error(error.to_string()),
            };
            if let Err(error) = validate_requested_effort_support(
                provider.get_name(),
                &model_config,
                &provider.thinking_effort_support(),
                effort,
            ) {
                return tool_error(error);
            }
            match services.update_thinking_effort(&session.id, effort).await {
                Ok(()) => CallToolResult::success(vec![ContentBlock::text(format!(
                    "Thinking effort set to '{effort}' for this session."
                ))]),
                Err(error) => tool_error(format!("Failed to set thinking effort: {error}")),
            }
        }
        MANAGE_EXTENSIONS_AND_SKILLS_TOOL_NAME => {
            if session.session_type == SessionType::SubAgent {
                return tool_error(
                    "manage_extensions_and_skills is only available in the main session.",
                );
            }
            manage_items(&services, session, snapshot, arguments, cancel).await
        }
        _ => tool_error(format!("Unknown tool: {name}")),
    }
}

pub(crate) fn validate_requested_effort_support(
    provider_name: &str,
    model_config: &oi_kit_providers::model::ModelConfig,
    support: &ThinkingEffortSupport,
    effort: &str,
) -> Result<(), String> {
    let unsupported = || format!("Thinking effort '{effort}' is not supported by this provider");
    match support {
        ThinkingEffortSupport::Options(capability) => {
            crate::acp::map_effort_value(capability, effort)
                .map(|_| ())
                .ok_or_else(unsupported)
        }
        ThinkingEffortSupport::Unsupported => Err(unsupported()),
        ThinkingEffortSupport::Unspecified => {
            if unspecified_supports_thinking_effort(provider_name, model_config) {
                Ok(())
            } else {
                Err(unsupported())
            }
        }
    }
}

fn unspecified_supports_thinking_effort(
    provider_name: &str,
    model_config: &oi_kit_providers::model::ModelConfig,
) -> bool {
    if let Some(reasoning) = model_config.reasoning {
        return reasoning;
    }
    if model_config.is_reasoning_model()
        || model_config.thinking_effort_levels(provider_name).is_some()
    {
        return true;
    }
    match oi_kit_providers::canonical::maybe_get_canonical_model(
        provider_name,
        &model_config.model_name,
    ) {
        Some(canonical) => match canonical.reasoning {
            Some(reasoning) => reasoning,
            None => {
                canonical.reasoning_toggle
                    || canonical.thinking_mode.is_some()
                    || canonical
                        .reasoning_efforts
                        .as_ref()
                        .is_some_and(|efforts| !efforts.is_empty())
            }
        },
        None => true,
    }
}

fn full_extension_description(extension: &ExtensionConfig) -> String {
    match extension {
        ExtensionConfig::Builtin {
            description,
            display_name,
            ..
        } if description.trim().is_empty() => display_name
            .clone()
            .unwrap_or_else(|| "Built-in extension.".to_string()),
        ExtensionConfig::Builtin { description, .. }
        | ExtensionConfig::Platform { description, .. }
            if !description.trim().is_empty() =>
        {
            description.clone()
        }
        ExtensionConfig::Builtin { name, .. } | ExtensionConfig::Platform { name, .. } => {
            PLATFORM_EXTENSIONS
                .get(name_to_key(name).as_str())
                .map(|definition| definition.description.to_string())
                .unwrap_or_default()
        }
        ExtensionConfig::External(
            oi_kit_agent::extension::ExtensionConfig::StreamableHttp { description, .. }
            | oi_kit_agent::extension::ExtensionConfig::Stdio { description, .. },
        ) => description.clone(),
    }
}

fn one_sentence_summary(description: &str) -> String {
    let normalized = description.split_whitespace().collect::<Vec<_>>().join(" ");
    let sentence = normalized
        .split_inclusive(['.', '!', '?'])
        .next()
        .unwrap_or("")
        .trim();
    if sentence.chars().count() <= MAX_ITEM_SUMMARY_CHARS {
        return sentence.to_string();
    }
    let mut truncated: String = sentence.chars().take(MAX_ITEM_SUMMARY_CHARS - 3).collect();
    truncated.push_str("...");
    truncated
}

fn is_hidden_platform_extension(extension: &ExtensionConfig) -> bool {
    matches!(
        extension,
        ExtensionConfig::Platform { .. } | ExtensionConfig::Builtin { .. }
    ) && is_hidden_extension(&extension.name())
}

fn is_manageable_extension(extension: &ExtensionConfig) -> bool {
    let registered = match extension {
        ExtensionConfig::Builtin { name, .. } => {
            let key = name_to_key(name);
            crate::builtin_extension::get_builtin_extension(&key).is_some()
                || PLATFORM_EXTENSIONS.contains_key(key.as_str())
        }
        _ => true,
    };
    is_extension_available(extension)
        && !is_hidden_platform_extension(extension)
        && !is_legacy_removed_config(extension)
        && registered
}

fn find_known_extension(config: &Config, name: &str) -> Option<ExtensionConfig> {
    let key = name_to_key(name);
    get_all_extensions_with_config(config)
        .into_iter()
        .map(|entry| entry.config)
        .chain(get_available_extensions())
        .find(|extension| {
            (extension.name() == name || extension.key() == key)
                && is_manageable_extension(extension)
        })
}

fn raw_session_extension(session: &Session, name: &str) -> Option<ExtensionConfig> {
    let key = name_to_key(name);
    let matches = |extension: &ExtensionConfig| extension.key() == key;
    let recipe = session.recipe.as_ref();
    let recipe = recipe.and_then(|recipe| recipe.extensions.as_deref());
    recipe
        .and_then(|extensions| extensions.iter().find(|extension| matches(extension)))
        .cloned()
        .or_else(|| {
            let state = EnabledExtensionsState::from_extension_data(&session.extension_data)?;
            let selected = state.extensions;
            selected.into_iter().find(|extension| matches(extension))
        })
}

fn resolve_extension(
    config: &Config,
    session: &Session,
    name: &str,
) -> Result<ExtensionConfig, String> {
    let raw_session = raw_session_extension(session, name);
    if let Some(extension) = raw_session.clone().filter(is_manageable_extension) {
        return Ok(extension);
    }
    if let Some(extension) = find_known_extension(config, name) {
        return Ok(extension);
    }
    let rejected = raw_session
        .or_else(|| get_extension_by_name_with_config(config, name))
        .or_else(|| get_raw_extension_with_config(config, name));
    let reason = match &rejected {
        None => "was not found",
        Some(extension) if is_legacy_removed_config(extension) => "was removed from Goose",
        Some(extension) if is_hidden_platform_extension(extension) => {
            "is internal to Goose and cannot be managed"
        }
        Some(_) => "is not available in this build",
    };
    Err(format!("Extension '{name}' {reason}."))
}

async fn loaded_extension_keys(
    services: &StateMachineServices,
    session: &Session,
    snapshot: &ToolSnapshot,
) -> HashSet<String> {
    match services
        .extension_manager
        .get_extension_configs(&session.id)
        .await
    {
        Ok(configs) => configs
            .into_iter()
            .filter(|config| !services.is_extension_disabled(config))
            .map(|config| config.key())
            .collect(),
        Err(_) => snapshot.enabled_names().into_iter().collect(),
    }
}

async fn list_unloaded_extensions(
    services: &StateMachineServices,
    session: &Session,
    snapshot: &ToolSnapshot,
    config: &Config,
) -> Result<String, String> {
    let loaded = loaded_extension_keys(services, session, snapshot).await;
    let mut seen = HashSet::new();
    let mut items: Vec<_> = session
        .recipe
        .iter()
        .flat_map(|recipe| recipe.extensions.iter().flatten().cloned())
        .chain(
            get_all_extensions_with_config(config)
                .into_iter()
                .map(|entry| entry.config),
        )
        .chain(get_available_extensions())
        .filter_map(|extension| {
            if !is_manageable_extension(&extension) || services.is_extension_disabled(&extension) {
                return None;
            }
            let key = extension.key();
            if loaded.contains(&key) || !seen.insert(key) {
                return None;
            }
            let description = full_extension_description(&extension);
            let summary = match description.trim() {
                "" => "No description.".to_string(),
                text => one_sentence_summary(text),
            };
            Some(format!("- {} - {summary}", extension.name()))
        })
        .collect();
    items.sort();
    if items.is_empty() {
        return Ok("All extensions are already enabled.".to_string());
    }
    Ok(format!(
        "Unloaded extensions ({}):\n{}",
        items.len(),
        items.join("\n")
    ))
}

async fn inspect_extension(
    services: &StateMachineServices,
    session: &Session,
    snapshot: &ToolSnapshot,
    config: &Config,
    name: &str,
) -> Result<String, String> {
    let extension = resolve_extension(config, session, name)?;
    let loaded = loaded_extension_keys(services, session, snapshot)
        .await
        .contains(&extension.key());
    let description = full_extension_description(&extension);
    let status = if loaded { "enabled" } else { "not enabled" };
    let description = match description.trim() {
        "" => "No description.",
        text => text,
    };
    Ok(format!(
        "Name: {}\nStatus: {status} for this session\nDescription: {description}",
        extension.name()
    ))
}

async fn enable_extension_item(
    services: &StateMachineServices,
    session: &Session,
    snapshot: &ToolSnapshot,
    config: &Config,
    name: &str,
) -> Result<String, String> {
    let extension = resolve_extension(config, session, name)?;
    let ext_name = extension.name().to_string();
    if loaded_extension_keys(services, session, snapshot)
        .await
        .contains(&extension.key())
    {
        return Ok(format!(
            "The extension '{ext_name}' is already enabled for this session."
        ));
    }
    services
        .enable_extension(&session.id, extension)
        .await
        .map_err(|error| format!("Failed to enable extension '{ext_name}': {error}"))?;
    Ok(format!(
        "The extension '{ext_name}' is now enabled for this session."
    ))
}

async fn disable_extension_item(
    services: &StateMachineServices,
    session: &Session,
    config: &Config,
    name: &str,
) -> Result<String, String> {
    let resolved = resolve_extension(config, session, name)?;
    let key = resolved.key();
    let ext_name = resolved.name().to_string();
    let removed = services
        .extension_manager
        .disable(&session.id, &key)
        .await
        .map_err(|error| format!("Failed to disable extension '{name}': {error}"))?;
    if removed {
        Ok(format!(
            "The extension '{ext_name}' is now disabled for this session."
        ))
    } else {
        Ok(format!(
            "The extension '{ext_name}' is not enabled for this session."
        ))
    }
}

fn resource_params(arguments: Option<JsonObject>) -> serde_json::Value {
    let mut params = arguments.unwrap_or_default();
    params.remove("action");
    serde_json::Value::Object(params)
}

async fn list_resources_action(
    snapshot: &ToolSnapshot,
    arguments: Option<JsonObject>,
    cancel: CancellationToken,
) -> CallToolResult {
    let params = resource_params(arguments);
    match snapshot.list_resources(params, cancel).await {
        Ok(content) => CallToolResult::success(content),
        Err(error) => tool_error(format!("Failed to list resources: {}", error.message)),
    }
}

async fn read_resource_action(
    snapshot: &ToolSnapshot,
    arguments: Option<JsonObject>,
    cancel: CancellationToken,
) -> CallToolResult {
    let params = resource_params(arguments);
    for required in ["uri", "extension_name"] {
        let present = params
            .get(required)
            .and_then(|value| value.as_str())
            .is_some_and(|value| !value.trim().is_empty());
        if !present {
            return tool_error(format!(
                "Missing required argument: {required}. read_resource needs both uri and extension_name."
            ));
        }
    }
    match snapshot.read_resource_tool(params, cancel).await {
        Ok(content) => CallToolResult::success(content),
        Err(error) => tool_error(format!("Failed to read resource: {}", error.message)),
    }
}

async fn manage_items_with_snapshot(
    services: &StateMachineServices,
    session: &Session,
    snapshot: &ToolSnapshot,
    arguments: Option<JsonObject>,
    config: &Config,
    cancel: CancellationToken,
) -> CallToolResult {
    let action =
        requested_manage_action(MANAGE_EXTENSIONS_AND_SKILLS_TOOL_NAME, arguments.as_ref())
            .unwrap_or("list");
    let name = arguments
        .as_ref()
        .and_then(|args| args.get("name"))
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|name| !name.is_empty());
    let result = match action {
        "list" => list_unloaded_extensions(services, session, snapshot, config).await,
        "list_resources" => return list_resources_action(snapshot, arguments, cancel).await,
        "read_resource" => return read_resource_action(snapshot, arguments, cancel).await,
        "inspect" | "enable" | "disable" => {
            let Some(name) = name else {
                return tool_error("Missing required argument: name.");
            };
            match action {
                "inspect" => inspect_extension(services, session, snapshot, config, name).await,
                "enable" => enable_extension_item(services, session, snapshot, config, name).await,
                _ => disable_extension_item(services, session, config, name).await,
            }
        }
        other => {
            return tool_error(format!(
                "Invalid action '{other}'. Use list, inspect, enable, disable, list_resources, or read_resource."
            ));
        }
    };
    match result {
        Ok(message) => CallToolResult::success(vec![ContentBlock::text(message)]),
        Err(error) => tool_error(error),
    }
}

async fn manage_items(
    services: &StateMachineServices,
    session: &Session,
    snapshot: Option<Arc<ToolSnapshot>>,
    arguments: Option<JsonObject>,
    cancel: CancellationToken,
) -> CallToolResult {
    let snapshot = match snapshot {
        Some(snapshot) => snapshot,
        None => match services.current_tools(&session.id).await {
            Ok(snapshot) => Arc::new(snapshot),
            Err(error) => return tool_error(format!("Failed to load session tools: {error}")),
        },
    };
    manage_items_with_snapshot(
        services,
        session,
        &snapshot,
        arguments,
        Config::global(),
        cancel,
    )
    .await
}

#[cfg(test)]
async fn manage_items_with_config(
    services: &StateMachineServices,
    session: &Session,
    arguments: Option<JsonObject>,
    config: &Config,
) -> CallToolResult {
    match services.current_tools(&session.id).await {
        Ok(snapshot) => {
            manage_items_with_snapshot(
                services,
                session,
                &snapshot,
                arguments,
                config,
                CancellationToken::default(),
            )
            .await
        }
        Err(error) => tool_error(format!("Failed to load session tools: {error}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::GooseMode;
    use serde_json::json;
    use std::sync::Arc;

    const TODO_CONFIG: &str = "extensions:\n  todo:\n    type: platform\n    name: todo\n    description: Enable a todo list for goose so it can keep track of what it is doing\n    display_name: Todo\n    enabled: false\n";
    const TODO_DESCRIPTION: &str =
        "Enable a todo list for goose so it can keep track of what it is doing";

    macro_rules! manage {
        ($s:expr, $session:expr, $config:expr, $($arg:tt)*) => {
            run_manage(&$s, &$session, &$config, json!($($arg)*)).await
        };
    }

    async fn test_setup(
        content: &str,
    ) -> (
        tempfile::TempDir,
        Arc<StateMachineServices>,
        Session,
        Config,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let services = StateMachineServices::for_tool_tests(dir.path().to_path_buf());
        let session = services
            .platform_context()
            .session_manager
            .create_session(
                dir.path().to_path_buf(),
                "test".to_string(),
                SessionType::User,
                GooseMode::default(),
            )
            .await
            .unwrap();
        let config = config_in(dir.path(), content).2;
        (dir, services, session, config)
    }

    fn config_in(
        dir: &std::path::Path,
        content: &str,
    ) -> (std::path::PathBuf, std::path::PathBuf, Config) {
        let config_file = dir.join("config.yaml");
        let secrets_file = dir.join("secrets.yaml");
        std::fs::write(&config_file, content).unwrap();
        let config = Config::new_with_file_secrets(&config_file, &secrets_file).unwrap();
        (config_file, secrets_file, config)
    }

    async fn run_manage(
        services: &StateMachineServices,
        session: &Session,
        config: &Config,
        arguments: serde_json::Value,
    ) -> (bool, String) {
        let result =
            manage_items_with_config(services, session, arguments.as_object().cloned(), config)
                .await;
        let text = result
            .content
            .first()
            .and_then(|content| content.as_text())
            .map(|text| text.text.clone())
            .unwrap_or_default();
        (result.is_error == Some(false), text)
    }

    #[tokio::test]
    async fn manage_read_resource_requires_uri_and_extension_name() {
        let (_dir, services, session, config) = test_setup(TODO_CONFIG).await;
        let cases = [
            (
                json!({"action": "read_resource", "uri": "ui://demo"}),
                "extension_name",
            ),
            (
                json!({"action": "read_resource", "extension_name": "todo"}),
                "uri",
            ),
        ];
        for (arguments, missing) in cases {
            let (ok, text) = run_manage(&services, &session, &config, arguments).await;
            let expected = format!("Missing required argument: {missing}");
            assert!(!ok && text.contains(&expected), "{text}");
        }
        let schema = manage_extensions_and_skills_tool().input_schema;
        let described = schema["properties"]["extension_name"]["description"].as_str();
        assert!(described
            .unwrap_or_default()
            .contains("Required for read_resource"));
    }

    #[tokio::test]
    async fn manage_rejects_builtin_extension_that_is_not_registered() {
        let (dir, services, session, _) = test_setup(TODO_CONFIG).await;
        let (_, _, config) = config_in(
            dir.path(),
            "extensions:\n  ghost:\n    type: builtin\n    name: ghost\n    enabled: false\n",
        );
        let (ok, text) = manage!(services, session, config, {});
        assert!(ok && !text.contains("ghost"), "{text}");
        let (ok, text) = manage!(services, session, config, {"action": "inspect", "name": "ghost"});
        assert!(
            !ok && text.contains("is not available in this build"),
            "{text}"
        );
        let (ok, text) = manage!(services, session, config, {"action": "enable", "name": "ghost"});
        assert!(
            !ok && text.contains("is not available in this build"),
            "{text}"
        );
    }

    async fn manage_with_snapshot(
        services: &StateMachineServices,
        session: &Session,
        snapshot: &ToolSnapshot,
        config: &Config,
        arguments: serde_json::Value,
    ) -> (bool, String) {
        let result = manage_items_with_snapshot(
            services,
            session,
            snapshot,
            arguments.as_object().cloned(),
            config,
            CancellationToken::default(),
        )
        .await;
        let text = result
            .content
            .first()
            .and_then(|content| content.as_text())
            .map(|text| text.text.clone())
            .unwrap_or_default();
        (!result.is_error.unwrap_or(false), text)
    }

    #[tokio::test]
    async fn manage_keeps_builtin_configured_platform_extension_restrictions() {
        let (dir, services, session, _) = test_setup(TODO_CONFIG).await;
        let (_, _, config) = config_in(
            dir.path(),
            "extensions:\n  todo:\n    type: builtin\n    name: todo\n    description: Custom todo\n    enabled: false\n    available_tools:\n      - nothing\n",
        );
        let (ok, text) = manage!(services, session, config, {"action": "enable", "name": "todo"});
        assert!(ok && text.contains("enabled for this session"), "{text}");
        let snapshot = services.current_tools(&session.id).await.unwrap();
        let names: Vec<String> = snapshot
            .platform_tools()
            .await
            .iter()
            .map(|tool| tool.name.to_string())
            .collect();
        assert!(
            !names.iter().any(|name| name.starts_with("todo__")),
            "{names:?}"
        );
    }

    #[tokio::test]
    async fn manage_loaded_state_uses_live_selection_when_snapshot_is_stale() {
        let (_dir, services, session, config) = test_setup(TODO_CONFIG).await;
        let stale = services.current_tools(&session.id).await.unwrap();
        let (ok, text) = manage!(services, session, config, {"action": "enable", "name": "todo"});
        assert!(ok && text.contains("enabled for this session"), "{text}");
        let inspect = json!({"action": "inspect", "name": "todo"});
        let (ok, text) = manage_with_snapshot(&services, &session, &stale, &config, inspect).await;
        assert!(
            ok && text.contains("Status: enabled for this session"),
            "{text}"
        );
        let list = json!({"action": "list"});
        let (ok, text) = manage_with_snapshot(&services, &session, &stale, &config, list).await;
        assert!(ok && !text.contains("- todo -"), "{text}");
        let enable_again = json!({"action": "enable", "name": "todo"});
        let (ok, text) =
            manage_with_snapshot(&services, &session, &stale, &config, enable_again).await;
        assert!(ok && text.contains("already enabled"), "{text}");
    }
}
