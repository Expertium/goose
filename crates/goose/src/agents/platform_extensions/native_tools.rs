use oi_kit_providers::thinking::ThinkingEffortSupport;
use rmcp::model::{CallToolResult, ContentBlock, JsonObject, Tool};
use serde_json::json;

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

use super::agent_messages;
use crate::agents::extension::ExtensionConfig;
use crate::agents::platform_extensions::{is_hidden_extension, PLATFORM_EXTENSIONS};
use crate::agents::services::StateMachineServices;
use crate::agents::tool_snapshot::ToolSnapshot;
use crate::config::extensions::{
    get_all_extensions_with_config, get_available_extensions, get_extension_by_name_with_config,
    get_raw_extension_with_config, is_extension_available, name_to_key,
};
use crate::config::is_legacy_removed_config;
use crate::config::skills::persist_skill_enabled;
use crate::config::Config;
use crate::session::extension_data::{EnabledExtensionsState, EnabledSkill, EnabledSkillsState};
use crate::session::{Session, SessionType};
use crate::skills::{load_supporting_file, skills_for_session_with_config};
use goose_acp_types::custom_requests::SourceEntry;

pub(crate) const SET_THINKING_EFFORT_TOOL_NAME: &str = "set_thinking_effort";
pub(crate) const MANAGE_EXTENSIONS_AND_SKILLS_TOOL_NAME: &str = "manage_extensions_and_skills";
const MAX_ITEM_SUMMARY_CHARS: usize = 160;

pub(crate) fn is_native_tool_name(name: &str) -> bool {
    is_dispatchable_native_tool_name(name)
}

pub(crate) fn is_dispatchable_native_tool_name(name: &str) -> bool {
    name == SET_THINKING_EFFORT_TOOL_NAME
        || name == MANAGE_EXTENSIONS_AND_SKILLS_TOOL_NAME
        || name == agent_messages::SEND_MESSAGE_TOOL_NAME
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

/// Native read-only calls: read-only management actions or the no-argument `send_message` listing.
pub(crate) fn is_read_only_native_request(tool_name: &str, arguments: Option<&JsonObject>) -> bool {
    is_read_only_manage_request(tool_name, arguments)
        || (tool_name == agent_messages::SEND_MESSAGE_TOOL_NAME
            && is_send_message_listing(arguments))
}

fn send_message_argument<'a>(arguments: Option<&'a JsonObject>, key: &str) -> &'a str {
    arguments
        .and_then(|args| args.get(key))
        .and_then(|value| value.as_str())
        .unwrap_or_default()
        .trim()
}

/// True when a send_message call is the no-argument chat listing mode.
fn is_send_message_listing(arguments: Option<&JsonObject>) -> bool {
    send_message_argument(arguments, "to").is_empty()
        && send_message_argument(arguments, "message").is_empty()
}

/// True when the call changes state: manage enable/disable or sending a message.
pub(crate) fn is_mutating_request(tool_name: &str, arguments: Option<&JsonObject>) -> bool {
    changes_extension_selection(tool_name, arguments)
        || (tool_name == agent_messages::SEND_MESSAGE_TOOL_NAME
            && !is_send_message_listing(arguments))
}

/// Legacy tool names that the native manage tool replaces. Stored user permissions on
/// these names still apply to `manage_extensions_and_skills`.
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

/// Legacy `agent_messages` permission keys for `send_message`. An external MCP server
/// may own the `agent_messages__*` namespace, so these keys must only ever RESTRICT
/// the native tool (NeverAllow / AskBefore); `AlwaysAllow` on them is never treated as
/// authorization. `list_chats` only applies to the no-argument listing mode.
pub(crate) fn legacy_send_message_restrictive_names(
    tool_name: &str,
    arguments: Option<&JsonObject>,
) -> &'static [&'static str] {
    if tool_name != agent_messages::SEND_MESSAGE_TOOL_NAME {
        return &[];
    }
    if is_send_message_listing(arguments) {
        &["agent_messages__send_message", "agent_messages__list_chats"]
    } else {
        &["agent_messages__send_message"]
    }
}

pub(crate) fn changes_extension_selection(tool_name: &str, arguments: Option<&JsonObject>) -> bool {
    matches!(
        requested_manage_action(tool_name, arguments),
        Some("enable" | "disable")
    )
}

/// Permission key the approval UI stores a chosen level under. Mutating calls get an
/// action-scoped key (`manage_extensions_and_skills:enable` / `:disable`, or
/// `send_message:send`) so an AlwaysAllow given for one action (including a
/// no-argument listing) does not authorize the mutating action; listing and
/// everything else keep the bare tool name.
pub(crate) fn permission_storage_key(tool_name: &str, arguments: Option<&JsonObject>) -> String {
    if tool_name == agent_messages::SEND_MESSAGE_TOOL_NAME && !is_send_message_listing(arguments) {
        return format!("{tool_name}:send");
    }
    match requested_manage_action(tool_name, arguments) {
        Some(action @ ("enable" | "disable")) => format!("{tool_name}:{action}"),
        _ => tool_name.to_string(),
    }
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
            agent_messages::send_message_tool(),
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
    let schema = json!({"type":"object","properties":{"action":{"type":"string","enum":["list","inspect","enable","disable","list_resources","read_resource"],"description":"Action to perform. Defaults to list. Use list_resources or read_resource for extension MCP resources."},"name":{"type":"string","description":"Extension or skill name for inspect, enable, or disable. inspect also accepts 'skill/file' for a skill supporting file."},"extension_name":{"type":"string","description":"Extension that owns the resource. Required for read_resource; optional filter for list_resources."},"uri":{"type":"string","description":"Resource URI for read_resource. Required for read_resource."}},"additionalProperties":false});
    Tool::new(
        MANAGE_EXTENSIONS_AND_SKILLS_TOOL_NAME,
        "Manage extensions and skills: list unloaded extensions and skills with one-sentence descriptions, inspect one extension or skill (a skill returns its SKILL.md instructions), enable/disable one for this session, or list/read extension MCP resources. Extension enable/disable only changes this session's selection (config stays unchanged); skill enable/disable updates this session; global/builtin skills also persist to the enabled_skills config list, project-scoped skills stay session-only.",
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
        agent_messages::SEND_MESSAGE_TOOL_NAME => {
            if session.session_type == SessionType::SubAgent {
                return tool_error("send_message is only available in the main session.");
            }
            agent_messages::call(services, session, arguments).await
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
        ExtensionConfig::Builtin { description, .. }
        | ExtensionConfig::Platform { description, .. }
            if !description.trim().is_empty() =>
        {
            description.clone()
        }
        ExtensionConfig::Builtin {
            name, display_name, ..
        } => PLATFORM_EXTENSIONS
            .get(name_to_key(name).as_str())
            .map(|definition| definition.description.to_string())
            .filter(|description| !description.trim().is_empty())
            .or_else(|| {
                display_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|display_name| !display_name.is_empty())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| "Built-in extension.".to_string()),
        ExtensionConfig::Platform { name, .. } => PLATFORM_EXTENSIONS
            .get(name_to_key(name).as_str())
            .map(|definition| definition.description.to_string())
            .unwrap_or_default(),
        ExtensionConfig::External(
            oi_kit_agent::extension::ExtensionConfig::StreamableHttp { description, .. }
            | oi_kit_agent::extension::ExtensionConfig::Stdio { description, .. },
        ) => description.clone(),
    }
}

fn one_sentence_summary(description: &str) -> String {
    let normalized = description.split_whitespace().collect::<Vec<_>>().join(" ");
    let sentence = match sentence_boundary_end(&normalized) {
        Some(end) => normalized.split_at(end).0.trim(),
        None => normalized.trim(),
    };
    if sentence.chars().count() <= MAX_ITEM_SUMMARY_CHARS {
        return sentence.to_string();
    }
    let mut truncated: String = sentence.chars().take(MAX_ITEM_SUMMARY_CHARS - 3).collect();
    truncated.push_str("...");
    truncated
}

/// End of the first sentence in `text`: `.`, `!` or `?` followed by whitespace or the
/// end of the text, skipping `.` that ends an abbreviation (`e.g.`, `i.e.`, `U.S.`,
/// `Dr.`, single-letter initials).
fn sentence_boundary_end(text: &str) -> Option<usize> {
    let mut chars = text.char_indices().peekable();
    while let Some((index, ch)) = chars.next() {
        if !matches!(ch, '.' | '!' | '?') {
            continue;
        }
        let end = index + ch.len_utf8();
        if !chars.peek().is_none_or(|(_, next)| next.is_whitespace()) {
            continue;
        }
        if ch == '.' && ends_with_abbreviation(text, index) {
            continue;
        }
        return Some(end);
    }
    None
}

fn ends_with_abbreviation(text: &str, punctuation_index: usize) -> bool {
    let prefix: String = text
        .char_indices()
        .take_while(|(index, _)| *index < punctuation_index)
        .map(|(_, ch)| ch)
        .collect();
    let token = prefix
        .rsplit(|ch: char| ch.is_whitespace() || matches!(ch, '(' | '[' | '"' | '\''))
        .next()
        .unwrap_or_default()
        .trim_end_matches(|ch: char| !ch.is_ascii_alphanumeric() && ch != '.');
    token.contains('.')
        || token.len() == 1 && token.chars().all(|ch| ch.is_ascii_alphabetic())
        || matches!(
            token.to_ascii_lowercase().as_str(),
            "etc"
                | "vs"
                | "mr"
                | "mrs"
                | "ms"
                | "dr"
                | "st"
                | "no"
                | "fig"
                | "approx"
                | "prof"
                | "jr"
                | "sr"
                | "inc"
                | "ltd"
        )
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

async fn unloaded_extension_lines(
    services: &StateMachineServices,
    session: &Session,
    snapshot: &ToolSnapshot,
    config: &Config,
) -> Vec<String> {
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
    items
}

fn skill_summary(skill: &SourceEntry) -> String {
    match skill.description.trim() {
        "" => "No description.".to_string(),
        text => one_sentence_summary(text),
    }
}

fn find_skill<'a>(skills: &'a [SourceEntry], name: &str) -> Option<&'a SourceEntry> {
    skills
        .iter()
        .find(|skill| skill.name.eq_ignore_ascii_case(name.trim()))
}

fn skill_identity(skill: &SourceEntry) -> EnabledSkill {
    if skill.global {
        EnabledSkill::global(&skill.name)
    } else {
        let path = Path::new(&skill.path)
            .canonicalize()
            .unwrap_or_else(|_| Path::new(&skill.path).to_path_buf());
        EnabledSkill::project(&skill.name, path.to_string_lossy())
    }
}

fn is_skill_enabled(skill: &SourceEntry, enabled: &[EnabledSkill]) -> bool {
    let identity = skill_identity(skill);
    enabled.iter().any(|entry| entry.matches(&identity))
}

async fn enabled_skills(
    services: &StateMachineServices,
    session: &Session,
    config: &Config,
) -> Vec<EnabledSkill> {
    let latest = services
        .platform_context()
        .session_manager
        .get_session(&session.id, false)
        .await
        .ok();
    let extension_data = latest
        .as_ref()
        .map(|session| &session.extension_data)
        .unwrap_or(&session.extension_data);
    EnabledSkillsState::skills_or_default(Some(extension_data), config)
}

fn unloaded_skill_lines(skills: &[SourceEntry], enabled: &[EnabledSkill]) -> Vec<String> {
    let mut items: Vec<_> = skills
        .iter()
        .filter(|skill| !is_skill_enabled(skill, enabled))
        .map(|skill| format!("- {} - {}", skill.name, skill_summary(skill)))
        .collect();
    items.sort();
    items
}

fn unloaded_section(label: &str, items: &[String]) -> Option<String> {
    (!items.is_empty())
        .then(|| format!("Unloaded {label} ({}):\n{}", items.len(), items.join("\n")))
}

async fn list_unloaded_items(
    services: &StateMachineServices,
    session: &Session,
    snapshot: &ToolSnapshot,
    config: &Config,
) -> Result<String, String> {
    let extensions = unloaded_extension_lines(services, session, snapshot, config).await;
    let skills = skills_for_session_with_config(&session.working_dir, config).unwrap_or_default();
    let enabled = enabled_skills(services, session, config).await;
    let unloaded_skills = unloaded_skill_lines(&skills, &enabled);
    let sections: Vec<_> = [
        unloaded_section("extensions", &extensions),
        unloaded_section("skills", &unloaded_skills),
    ]
    .into_iter()
    .flatten()
    .collect();
    if sections.is_empty() {
        return Ok("All extensions and skills are already enabled.".to_string());
    }
    Ok(sections.join("\n\n"))
}

pub(crate) async fn skills_prompt_parts(
    services: &StateMachineServices,
    session: &Session,
    snapshot: &ToolSnapshot,
    config: &Config,
) -> Vec<(String, String)> {
    let skills = skills_for_session_with_config(&session.working_dir, config).unwrap_or_default();
    let enabled = enabled_skills(services, session, config).await;
    let mut parts = Vec::new();
    let mut loaded: Vec<_> = skills
        .iter()
        .filter(|skill| is_skill_enabled(skill, &enabled))
        .collect();
    loaded.sort_by(|left, right| left.name.cmp(&right.name));
    if !loaded.is_empty() {
        let mut text = String::from(
            "# Skills\n\nThe following skills are loaded for this session. Follow their instructions when they apply:\n",
        );
        for skill in loaded {
            text.push_str(&format!("\n## {}\n\n", skill.name));
            let content = skill.content.trim();
            if content.is_empty() {
                text.push_str(&skill_summary(skill));
            } else {
                text.push_str(content);
            }
            text.push('\n');
            if !skill.supporting_files.is_empty() {
                let directory = Path::new(&skill.path)
                    .canonicalize()
                    .unwrap_or_else(|_| Path::new(&skill.path).to_path_buf());
                text.push_str(&format!("\nSkill directory: {}\n", directory.display()));
            }
        }
        parts.push(("skills".to_string(), text));
    }
    let unloaded_extensions = unloaded_extension_lines(services, session, snapshot, config).await;
    let unloaded_skills = unloaded_skill_lines(&skills, &enabled);
    let sections: Vec<_> = [
        unloaded_section("extensions", &unloaded_extensions),
        unloaded_section("skills", &unloaded_skills),
    ]
    .into_iter()
    .flatten()
    .collect();
    if session.session_type != SessionType::SubAgent && !sections.is_empty() {
        let header = "# Unloaded extensions and skills\n\nThese are installed but not loaded. Use the manage_extensions_and_skills tool to inspect or enable one.";
        let body: String = sections.iter().map(|s| format!("\n\n{s}")).collect();
        parts.push(("unloaded_items".to_string(), format!("{header}{body}")));
    }
    parts
}

fn skill_not_found(skills: &[SourceEntry], name: &str) -> String {
    let mut available: Vec<&str> = skills.iter().map(|skill| skill.name.as_str()).collect();
    available.sort_unstable();
    if available.is_empty() {
        format!("Skill '{name}' was not found.")
    } else {
        format!(
            "Skill '{name}' was not found. Available skills: {}.",
            available.join(", ")
        )
    }
}

fn skill_status(enabled: &[EnabledSkill], skill: &SourceEntry) -> &'static str {
    if is_skill_enabled(skill, enabled) {
        "enabled"
    } else {
        "not enabled"
    }
}

fn skill_supporting_files(skill: &SourceEntry) -> Vec<String> {
    let base = Path::new(&skill.path)
        .canonicalize()
        .unwrap_or_else(|_| Path::new(&skill.path).to_path_buf());
    let mut files: Vec<String> = skill
        .supporting_files
        .iter()
        .map(|file| {
            let path = Path::new(file);
            let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
            canonical
                .strip_prefix(&base)
                .map(|relative| relative.to_string_lossy().replace('\\', "/"))
                .unwrap_or_else(|_| file.to_string())
        })
        .collect();
    files.sort();
    files
}

async fn inspect_skill_item(
    services: &StateMachineServices,
    session: &Session,
    config: &Config,
    name: &str,
) -> Result<String, String> {
    let (skill_name, supporting) = match name.split_once('/') {
        Some((skill, file)) if !file.trim().is_empty() => (skill.trim(), Some(file.trim())),
        _ => (name, None),
    };
    let skills = skills_for_session_with_config(&session.working_dir, config)
        .map_err(|error| format!("Failed to load skills: {error}"))?;
    let skill =
        find_skill(&skills, skill_name).ok_or_else(|| skill_not_found(&skills, skill_name))?;
    if let Some(relative) = supporting {
        let directory = Path::new(&skill.path)
            .canonicalize()
            .map_err(|error| format!("Skill '{}' has no accessible files: {error}", skill.name))?;
        let display = format!("{}/{}", skill.name, relative);
        return load_supporting_file(&directory, Path::new(relative), &display)
            .map_err(|error| format!("Failed to load '{display}': {error}"));
    }
    let enabled = enabled_skills(services, session, config).await;
    let description = match skill.description.trim() {
        "" => "No description.",
        text => text,
    };
    let content = skill.content.trim();
    let mut text = format!(
        "Name: {}\nKind: skill\nStatus: {} for this session\nDescription: {description}\nInstructions:\n{content}",
        skill.name,
        skill_status(&enabled, skill)
    );
    let files = skill_supporting_files(skill);
    if !files.is_empty() {
        text.push_str("\nSupporting files:\n");
        for file in files {
            text.push_str(&format!(
                "- {file} (inspect name \"{}/{file}\")\n",
                skill.name
            ));
        }
    }
    Ok(text)
}

async fn enable_skill_item(
    services: &StateMachineServices,
    session: &Session,
    config: &Config,
    name: &str,
) -> Result<String, String> {
    let skills = skills_for_session_with_config(&session.working_dir, config)
        .map_err(|error| format!("Failed to load skills: {error}"))?;
    let skill = find_skill(&skills, name).ok_or_else(|| skill_not_found(&skills, name))?;
    let identity = skill_identity(skill);
    let fallback = EnabledSkillsState::skills_or_default(None, config);
    let already_enabled = services
        .platform_context()
        .session_manager
        .update_enabled_skills(&session.id, fallback, |enabled| {
            if enabled.iter().any(|entry| entry.matches(&identity)) {
                true
            } else {
                enabled.push(identity.clone());
                false
            }
        })
        .await
        .map_err(|error| format!("Failed to enable skill '{}': {error}", skill.name))?;
    if already_enabled {
        return Ok(format!(
            "The skill '{}' is already enabled for this session.",
            skill.name
        ));
    }
    if identity.path.is_none() {
        persist_skill_enabled(config, &skill.name, true).map_err(|error| {
            format!(
                "Skill '{}' enabled for this session but failed to save enabled_skills config: {error}",
                skill.name
            )
        })?;
    }
    Ok(format!(
        "The skill '{}' is now enabled for this session.",
        skill.name
    ))
}

async fn disable_skill_item(
    services: &StateMachineServices,
    session: &Session,
    config: &Config,
    name: &str,
) -> Result<String, String> {
    let skills = skills_for_session_with_config(&session.working_dir, config)
        .map_err(|error| format!("Failed to load skills: {error}"))?;
    let skill = find_skill(&skills, name).ok_or_else(|| skill_not_found(&skills, name))?;
    let identity = skill_identity(skill);
    let fallback = EnabledSkillsState::skills_or_default(None, config);
    let was_enabled = services
        .platform_context()
        .session_manager
        .update_enabled_skills(&session.id, fallback, |enabled| {
            let before = enabled.len();
            enabled.retain(|entry| !entry.matches(&identity));
            before != enabled.len()
        })
        .await
        .map_err(|error| format!("Failed to disable skill '{}': {error}", skill.name))?;
    if !was_enabled {
        return Ok(format!(
            "The skill '{}' is not enabled for this session.",
            skill.name
        ));
    }
    if identity.path.is_none() {
        persist_skill_enabled(config, &skill.name, false).map_err(|error| {
            format!(
                "Skill '{}' disabled for this session but failed to save enabled_skills config: {error}",
                skill.name
            )
        })?;
    }
    Ok(format!(
        "The skill '{}' is now disabled for this session.",
        skill.name
    ))
}

async fn inspect_managed_item(
    services: &StateMachineServices,
    session: &Session,
    snapshot: &ToolSnapshot,
    config: &Config,
    name: &str,
) -> Result<String, String> {
    let extension_error = match resolve_extension(config, session, name) {
        Ok(_) => return inspect_extension(services, session, snapshot, config, name).await,
        Err(error) => error,
    };
    let skills = skills_for_session_with_config(&session.working_dir, config).unwrap_or_default();
    let skill_name = name
        .split_once('/')
        .map(|(skill, _)| skill.trim())
        .unwrap_or(name);
    if find_skill(&skills, skill_name).is_some() {
        return inspect_skill_item(services, session, config, name).await;
    }
    Err(format!(
        "{extension_error} {}",
        skill_not_found(&skills, skill_name)
    ))
}

async fn enable_managed_item(
    services: &StateMachineServices,
    session: &Session,
    snapshot: &ToolSnapshot,
    config: &Config,
    name: &str,
) -> Result<String, String> {
    let extension_error = match resolve_extension(config, session, name) {
        Ok(_) => return enable_extension_item(services, session, snapshot, config, name).await,
        Err(error) => error,
    };
    let skills = skills_for_session_with_config(&session.working_dir, config).unwrap_or_default();
    if find_skill(&skills, name).is_some() {
        return enable_skill_item(services, session, config, name).await;
    }
    Err(format!(
        "{extension_error} {}",
        skill_not_found(&skills, name)
    ))
}

async fn disable_managed_item(
    services: &StateMachineServices,
    session: &Session,
    config: &Config,
    name: &str,
) -> Result<String, String> {
    let extension_error = match resolve_extension(config, session, name) {
        Ok(_) => return disable_extension_item(services, session, config, name).await,
        Err(error) => error,
    };
    let skills = skills_for_session_with_config(&session.working_dir, config).unwrap_or_default();
    if find_skill(&skills, name).is_some() {
        return disable_skill_item(services, session, config, name).await;
    }
    Err(format!(
        "{extension_error} {}",
        skill_not_found(&skills, name)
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
        "list" => list_unloaded_items(services, session, snapshot, config).await,
        "list_resources" => return list_resources_action(snapshot, arguments, cancel).await,
        "read_resource" => return read_resource_action(snapshot, arguments, cancel).await,
        "inspect" | "enable" | "disable" => {
            let Some(name) = name else {
                return tool_error("Missing required argument: name.");
            };
            match action {
                "inspect" => inspect_managed_item(services, session, snapshot, config, name).await,
                "enable" => enable_managed_item(services, session, snapshot, config, name).await,
                _ => disable_managed_item(services, session, config, name).await,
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
mod tests {
    use super::*;
    use crate::agents::extension_manager::tests::{builtin_config, ResourceClient};
    use crate::config::GooseMode;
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

    async fn call_manage(
        services: &Arc<StateMachineServices>,
        session: &Session,
        snapshot: Option<Arc<ToolSnapshot>>,
        arguments: serde_json::Value,
    ) -> (bool, String) {
        let result = call(
            services.clone(),
            session,
            snapshot,
            MANAGE_EXTENSIONS_AND_SKILLS_TOOL_NAME,
            arguments.as_object().cloned(),
            CancellationToken::default(),
        )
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
    async fn manage_lists_and_reads_resources_from_the_calling_snapshot() {
        let (_dir, services, session, _config) = test_setup("extensions:\n").await;
        let info = rmcp::model::InitializeResult::new(
            rmcp::model::ServerCapabilities::builder()
                .enable_resources()
                .build(),
        );
        services
            .extension_manager
            .add_test_client(
                &session.id,
                builtin_config("resources", vec![]),
                Arc::new(ResourceClient { label: "old" }),
                Some(info),
            )
            .await;
        let snapshot = Arc::new(services.current_tools(&session.id).await.unwrap());
        services
            .extension_manager
            .disable(&session.id, "resources")
            .await
            .unwrap();
        let (ok, text) = call_manage(
            &services,
            &session,
            Some(snapshot.clone()),
            serde_json::json!({"action": "list_resources", "extension_name": "resources"}),
        )
        .await;
        assert!(ok && text.contains("old resource"), "{text}");
        let (ok, text) = call_manage(
            &services,
            &session,
            Some(snapshot),
            serde_json::json!({"action": "read_resource", "extension_name": "resources", "uri": "resource://snapshot"}),
        )
        .await;
        assert!(ok && text.ends_with("\n\nold"), "{text}");
        let (ok, text) = call_manage(
            &services,
            &session,
            None,
            serde_json::json!({"action": "list_resources", "extension_name": "resources"}),
        )
        .await;
        assert!(!ok && text.contains("Failed to list resources"), "{text}");
    }

    #[tokio::test]
    async fn manage_recipe_definition_wins_over_config_and_is_session_scoped() {
        let (dir, services, mut session, config) = test_setup(TODO_CONFIG).await;
        let recipe: crate::recipe::Recipe = serde_yaml::from_str(
            "title: Test\ndescription: Test\ninstructions: test\nextensions:\n  - type: stdio\n    name: todo\n    description: Recipe todo\n    cmd: goose-test-no-such-mcp\n    args: []\n",
        )
        .unwrap();
        let recipe_todo = recipe.extensions.as_ref().unwrap()[0].clone();
        session.recipe = Some(recipe);
        let (ok, text) = manage!(services, session, config, {"action": "inspect", "name": "todo"});
        assert!(ok && text.contains("Description: Recipe todo"), "{text}");
        assert!(
            text.contains("Status: not enabled for this session"),
            "{text}"
        );

        let sessions = services.platform_context().session_manager;
        sessions
            .update_enabled_extensions(&session.id, |extensions| extensions.push(recipe_todo))
            .await
            .unwrap();
        let mut session = sessions.get_session(&session.id, false).await.unwrap();
        session.recipe = Some(
            serde_yaml::from_str(
                "title: Test\ndescription: Test\ninstructions: test\nextensions:\n  - type: stdio\n    name: todo\n    description: Recipe todo\n    cmd: goose-test-no-such-mcp\n    args: []\n",
            )
            .unwrap(),
        );
        let (ok, text) = manage!(services, session, config, {"action": "enable", "name": "todo"});
        assert!(
            ok && text.contains("already enabled for this session"),
            "{text}"
        );
        let (ok, text) = manage!(services, session, config, {"action": "disable", "name": "todo"});
        assert!(ok && text.contains("disabled for this session"), "{text}");
        assert!(!session_has(&services, &session.id, "todo").await);
        let (ok, text) = manage!(services, session, config, {"action": "inspect", "name": "todo"});
        assert!(ok && text.contains("Description: Recipe todo"), "{text}");
        assert!(std::fs::read_to_string(dir.path().join("config.yaml")).unwrap() == TODO_CONFIG);
    }

    #[tokio::test]
    async fn manage_rejects_unavailable_recipe_extension() {
        let (_dir, services, mut session, config) = test_setup("extensions:\n").await;
        session.recipe = Some(
            serde_yaml::from_str(
                "title: Test\ndescription: Test\ninstructions: test\nextensions:\n  - type: platform\n    name: ghost\n    description: Ghost extension\n",
            )
            .unwrap(),
        );
        let (ok, text) = manage!(services, session, config, {"action": "inspect", "name": "ghost"});
        assert!(
            !ok && text.contains("not available in this build"),
            "{text}"
        );
        let (ok, text) = manage!(services, session, config, {});
        assert!(ok && !text.contains("ghost"), "{text}");
    }

    #[tokio::test]
    async fn manage_resolves_available_builtins_without_config_entries() {
        fn spawn_builtin(read: tokio::io::DuplexStream, write: tokio::io::DuplexStream) {
            use rmcp::ServiceExt;
            tokio::spawn(async move {
                let running = goose_test_support::mcp::McpFixtureServer::new()
                    .serve((read, write))
                    .await
                    .unwrap();
                let _ = running.waiting().await;
            });
        }
        // Unique name: other tests register process-global builtins (for example
        // config::extensions tests register "memory") and the registry is shared
        // across the whole test binary.
        const BUILTIN_NAME: &str = "manage_test_available_builtin";
        crate::builtin_extension::register_builtin_extension(BUILTIN_NAME, spawn_builtin);
        let (_dir, services, session, config) = test_setup("extensions:\n").await;
        let (ok, text) = manage!(services, session, config, {});
        assert!(
            ok && text.contains("- manage_test_available_builtin -"),
            "{text}"
        );
        let (ok, text) = manage!(
            services,
            session,
            config,
            {"action": "inspect", "name": BUILTIN_NAME}
        );
        assert!(
            ok && text.contains("Status: not enabled for this session"),
            "{text}"
        );
        let (ok, text) = manage!(
            services,
            session,
            config,
            {"action": "enable", "name": BUILTIN_NAME}
        );
        assert!(
            ok && text.contains("is now enabled for this session"),
            "{text}"
        );
        crate::builtin_extension::unregister_builtin_extension(BUILTIN_NAME);
    }

    #[tokio::test]
    async fn manage_reports_removed_extension_that_only_exists_in_config() {
        let (dir, services, session, _) = test_setup(TODO_CONFIG).await;
        let (_, _, config) = config_in(
            dir.path(),
            "extensions:\n  developer:\n    type: builtin\n    name: developer\n    enabled: false\n",
        );
        let (ok, text) =
            manage!(services, session, config, {"action": "inspect", "name": "developer"});
        assert!(!ok && text.contains("was removed from Goose"), "{text}");
    }

    async fn session_has(services: &StateMachineServices, session_id: &str, key: &str) -> bool {
        services
            .extension_manager
            .list_extensions(session_id)
            .await
            .unwrap()
            .contains(&key.to_string())
    }

    async fn session_tools_include(
        services: &StateMachineServices,
        session_id: &str,
        needle: &str,
    ) -> bool {
        let snapshot = services.current_tools(session_id).await.unwrap();
        snapshot
            .platform_tools()
            .await
            .iter()
            .any(|tool| tool.name.contains(needle))
    }

    #[tokio::test]
    async fn manage_extensions_lifecycle_updates_session_only() {
        let (dir, services, session, config) = test_setup(TODO_CONFIG).await;
        let config_path = dir.path().join("config.yaml");
        let (ok, text) = manage!(services, session, config, {});
        assert!(ok && text.contains("- todo - Enable a todo list"), "{text}");
        assert!(!text.contains("extensionmanager"));

        let (ok, text) = manage!(services, session, config, {"action": "inspect", "name": "todo"});
        assert!(
            ok && text.contains("Status: not enabled for this session"),
            "{text}"
        );
        assert!(text.contains(TODO_DESCRIPTION), "{text}");

        let (ok, text) = manage!(services, session, config, {"action": "enable", "name": "todo"});
        assert!(ok && text.contains("enabled for this session"), "{text}");
        assert!(session_has(&services, &session.id, "todo").await);
        assert!(session_tools_include(&services, &session.id, "todo").await);

        let (ok, text) = manage!(services, session, config, {"action": "enable", "name": "todo"});
        assert!(ok && text.contains("already enabled"), "{text}");

        let (ok, text) = manage!(services, session, config, {"action": "disable", "name": "todo"});
        assert!(ok && text.contains("disabled for this session"), "{text}");
        assert!(!session_has(&services, &session.id, "todo").await);
        assert!(!session_tools_include(&services, &session.id, "todo").await);

        let (ok, text) = manage!(services, session, config, {});
        assert!(ok && text.contains("- todo - Enable a todo list"), "{text}");
        let (ok, text) = manage!(services, session, config, {"action": "inspect"});
        assert!(!ok && text.contains("Missing required argument"), "{text}");
        let (ok, text) = manage!(services, session, config, {"action": "bogus"});
        assert!(!ok && text.contains("Invalid action"), "{text}");
        let (ok, text) =
            manage!(services, session, config, {"action": "enable", "name": "no_such"});
        assert!(!ok && text.contains("not found"), "{text}");
        assert!(std::fs::read_to_string(&config_path).unwrap() == TODO_CONFIG);
    }

    #[tokio::test]
    async fn manage_filters_only_builtin_and_platform_legacy_or_hidden_entries() {
        let external = "  {name}:\n    type: stdio\n    name: {name}\n    description: External {name} server\n    cmd: echo\n    args: []\n    enabled: false\n";
        let mut yaml = String::from("extensions:\n");
        for name in ["developer", "extensionmanager", "scheduler"] {
            yaml.push_str(&external.replace("{name}", name));
        }
        yaml.push_str("  todo_ext:\n    type: stdio\n    name: todo\n    cmd: echo\n    args: []\n    enabled: false\n");
        let (dir, services, mut session, config) = test_setup(&yaml).await;
        session.recipe = Some(
            serde_yaml::from_str(
                "title: Test\ndescription: Test\ninstructions: test\nextensions:\n  - type: platform\n    name: developer\n    description: Legacy developer\n  - type: platform\n    name: scheduler\n    description: Legacy scheduler\n",
            )
            .unwrap(),
        );
        services
            .extension_manager
            .disable(&session.id, "scheduler")
            .await
            .unwrap();
        let external_todo = get_all_extensions_with_config(&config)
            .into_iter()
            .find(|entry| entry.config.name() == "todo")
            .expect("external todo config");
        assert!(matches!(external_todo.config, ExtensionConfig::External(_)));
        assert!(full_extension_description(&external_todo.config).is_empty());
        let (ok, text) = manage!(services, session, config, {});
        assert!(ok, "{text}");
        for name in ["developer", "extensionmanager", "scheduler"] {
            let description = format!("- {name} - External {name} server");
            assert!(text.contains(&description), "{text}");
            let (ok, inspect) =
                manage!(services, session, config, {"action": "inspect", "name": name});
            assert!(
                ok && inspect.contains(&format!("External {name} server")),
                "{inspect}"
            );
            assert!(find_known_extension(&config, name).is_some(), "{name}");
        }

        let (_, _, config) = config_in(
            dir.path(),
            "extensions:\n  extensionmanager:\n    type: platform\n    name: extensionmanager\n    enabled: false\n  scheduler:\n    type: platform\n    name: scheduler\n    enabled: false\n",
        );
        let (ok, text) = manage!(services, session, config, {});
        assert!(ok && !text.contains("extensionmanager") && !text.contains("- scheduler -"));
        let (ok, text) = manage!(
            services, session, config, {"action": "inspect", "name": "extensionmanager"}
        );
        assert!(!ok && text.contains("was removed from Goose"), "{text}");
        let (ok, text) =
            manage!(services, session, config, {"action": "inspect", "name": "developer"});
        assert!(!ok && text.contains("was removed from Goose"), "{text}");
    }

    #[cfg(feature = "scheduler")]
    #[tokio::test]
    async fn manage_rejects_hidden_scheduler_whether_platform_or_builtin() {
        let (dir, services, session, _) = test_setup(TODO_CONFIG).await;
        for kind in ["platform", "builtin"] {
            let (_, _, config) = config_in(
                dir.path(),
                &format!(
                    "extensions:\n  scheduler:\n    type: {kind}\n    name: scheduler\n    enabled: false\n"
                ),
            );
            let (ok, text) = manage!(services, session, config, {});
            assert!(ok && !text.contains("- scheduler -"), "{text}");
            for action in ["inspect", "enable"] {
                let (ok, text) =
                    manage!(services, session, config, {"action": action, "name": "scheduler"});
                assert!(
                    !ok && text.contains("internal to Goose"),
                    "{action}: {text}"
                );
            }
        }
    }

    #[tokio::test]
    async fn manage_uses_effective_selection_when_config_disables_extension() {
        let (dir, _services, session, config) = test_setup(TODO_CONFIG).await;
        let services = StateMachineServices::for_tool_tests_with_disabled(
            dir.path().to_path_buf(),
            Arc::new(["todo".to_string()].into_iter().collect()),
        );
        let todo = get_all_extensions_with_config(&config)
            .into_iter()
            .find(|entry| entry.config.key() == "todo")
            .unwrap()
            .config;
        services
            .extension_manager
            .select(&session.id, todo)
            .await
            .unwrap();
        assert!(session_has(&services, &session.id, "todo").await);
        let (ok, text) = manage!(services, session, config, {"action": "inspect", "name": "todo"});
        assert!(
            ok && text.contains("Status: not enabled for this session"),
            "{text}"
        );
        let (ok, text) = manage!(services, session, config, {});
        assert!(ok && !text.contains("- todo -"), "{text}");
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

    #[test]
    fn permission_storage_key_scopes_mutations_and_sends() {
        let key = |args: serde_json::Value| {
            permission_storage_key(MANAGE_EXTENSIONS_AND_SKILLS_TOOL_NAME, args.as_object())
        };
        assert_eq!(
            key(json!({"action": "enable", "name": "todo"})),
            "manage_extensions_and_skills:enable"
        );
        assert_eq!(
            key(json!({"action": "disable", "name": "todo"})),
            "manage_extensions_and_skills:disable"
        );
        assert_eq!(
            key(json!({"action": "list"})),
            "manage_extensions_and_skills"
        );
        assert_eq!(key(json!({})), "manage_extensions_and_skills");
        assert_eq!(
            permission_storage_key("set_thinking_effort", None),
            "set_thinking_effort"
        );
        let send_key =
            |args: serde_json::Value| permission_storage_key("send_message", args.as_object());
        assert_eq!(
            send_key(json!({"to": "Planner", "message": "hi"})),
            "send_message:send"
        );
        assert_eq!(send_key(json!({})), "send_message");
        assert_eq!(permission_storage_key("send_message", None), "send_message");
    }

    #[test]
    fn one_sentence_summary_keeps_abbreviations_and_decimals() {
        assert_eq!(
            one_sentence_summary("Search the web (e.g. Google) and cite sources."),
            "Search the web (e.g. Google) and cite sources."
        );
        assert_eq!(
            one_sentence_summary("Runs at 1.5x speed"),
            "Runs at 1.5x speed"
        );
        assert_eq!(
            one_sentence_summary("First sentence. Second sentence."),
            "First sentence."
        );
        assert_eq!(
            one_sentence_summary("  Two   spaces!\nNext one."),
            "Two spaces!"
        );
        let long = "word ".repeat(60);
        let summary = one_sentence_summary(&long);
        assert_eq!(summary.chars().count(), 160);
        assert!(summary.ends_with("..."));
    }

    fn has_tool(tools: &[Tool], name: &str) -> bool {
        tools.iter().any(|tool| tool.name.as_ref() == name)
    }

    #[test]
    fn set_thinking_effort_is_main_session_only() {
        let main = tools_for_session_type(SessionType::User);
        assert!(has_tool(&main, SET_THINKING_EFFORT_TOOL_NAME));
        assert!(has_tool(&main, MANAGE_EXTENSIONS_AND_SKILLS_TOOL_NAME));

        let subagent = tools_for_session_type(SessionType::SubAgent);
        assert!(subagent.is_empty());
        assert!(!has_tool(&subagent, SET_THINKING_EFFORT_TOOL_NAME));
        assert!(!has_tool(&subagent, MANAGE_EXTENSIONS_AND_SKILLS_TOOL_NAME));
    }

    #[test]
    fn send_message_name_is_native_and_dispatchable() {
        assert!(is_native_tool_name(agent_messages::SEND_MESSAGE_TOOL_NAME));
        assert!(is_dispatchable_native_tool_name(
            agent_messages::SEND_MESSAGE_TOOL_NAME
        ));
        assert!(is_dispatchable_native_tool_name(
            SET_THINKING_EFFORT_TOOL_NAME
        ));
        assert!(!crate::agents::platform_extensions::is_native_tool_name(
            "agent_messages__send_message"
        ));
    }

    #[test]
    fn thinking_effort_validation_checks_support_and_max_mapping() {
        use oi_kit_providers::thinking::{ThinkingEffortCapability, ThinkingEffortOption};

        let model = oi_kit_providers::model::ModelConfig::new("test-model");
        assert!(validate_requested_effort_support(
            "p",
            &model,
            &ThinkingEffortSupport::Unsupported,
            "medium"
        )
        .unwrap_err()
        .contains("not supported by this provider"));
        let capability = ThinkingEffortCapability {
            option_id: "effort".into(),
            values: vec![ThinkingEffortOption {
                value: "xhigh".into(),
                label: "xhigh".into(),
            }],
            current: None,
        };
        assert!(validate_requested_effort_support(
            "p",
            &model,
            &ThinkingEffortSupport::Options(capability),
            "max"
        )
        .is_ok());
    }

    #[test]
    fn empty_builtin_description_is_never_the_extension_name() {
        let todo: ExtensionConfig = serde_yaml::from_str("type: builtin\nname: todo\n").unwrap();
        assert_eq!(
            full_extension_description(&todo),
            PLATFORM_EXTENSIONS
                .get(name_to_key("todo").as_str())
                .unwrap()
                .description
                .to_string()
        );
        let ghost: ExtensionConfig = serde_yaml::from_str("type: builtin\nname: ghost\n").unwrap();
        assert_eq!(full_extension_description(&ghost), "Built-in extension.");
        assert_ne!(full_extension_description(&ghost), "ghost");
        let named_ghost: ExtensionConfig =
            serde_yaml::from_str("type: builtin\nname: ghost\ndisplay_name: Ghost\n").unwrap();
        assert_eq!(full_extension_description(&named_ghost), "Ghost");
        let blank_ghost: ExtensionConfig =
            serde_yaml::from_str("type: builtin\nname: ghost\ndisplay_name: \"  \"\n").unwrap();
        assert_eq!(
            full_extension_description(&blank_ghost),
            "Built-in extension."
        );
    }

    fn call_text(result: &CallToolResult) -> String {
        result
            .content
            .iter()
            .filter_map(|content| content.as_text().map(|text| text.text.clone()))
            .collect::<Vec<_>>()
            .join("\n")
    }

    async fn send_message_call(
        services: &Arc<StateMachineServices>,
        session: &Session,
        arguments: Option<serde_json::Value>,
    ) -> (bool, String) {
        let arguments = arguments.and_then(|value| value.as_object().cloned());
        let result = call(
            Arc::clone(services),
            session,
            None,
            agent_messages::SEND_MESSAGE_TOOL_NAME,
            arguments,
            CancellationToken::default(),
        )
        .await;
        (!result.is_error.unwrap_or(false), call_text(&result))
    }

    #[tokio::test]
    async fn send_message_is_always_advertised_in_main_sessions() {
        let (_dir, _services, session, _) = test_setup(TODO_CONFIG).await;
        let names: Vec<String> = tools(&session)
            .into_iter()
            .map(|tool| tool.name.to_string())
            .collect();
        assert!(names.iter().any(|name| name == "send_message"), "{names:?}");
        assert!(tools_for_session_type(SessionType::SubAgent).is_empty());
        assert!(is_native_tool_name("send_message"));
        assert!(is_dispatchable_native_tool_name("send_message"));
        assert!(!PLATFORM_EXTENSIONS.contains_key("agent_messages"));
    }

    #[tokio::test]
    async fn send_message_lists_chats_and_validates_arguments() {
        let (dir, services, session, _) = test_setup(TODO_CONFIG).await;
        let recipient = services
            .platform_context()
            .session_manager
            .create_session(
                dir.path().to_path_buf(),
                "Recipient Chat".to_string(),
                SessionType::User,
                GooseMode::default(),
            )
            .await
            .unwrap();
        let (ok, text) = send_message_call(&services, &session, None).await;
        assert!(
            ok && text.contains("\"Recipient Chat\"") && text.contains(&recipient.id),
            "{text}"
        );
        assert!(text.contains("(this chat)"), "{text}");
        let (ok, text) = send_message_call(&services, &session, Some(json!({}))).await;
        assert!(ok && text.contains("Recipient Chat"), "{text}");
        let missing_text = json!({"to": recipient.id.clone()});
        let (ok, text) = send_message_call(&services, &session, Some(missing_text)).await;
        assert!(
            !ok && text.contains("Message text must not be empty."),
            "{text}"
        );
        let (ok, text) =
            send_message_call(&services, &session, Some(json!({"message": "hi"}))).await;
        assert!(
            !ok && text.contains("Recipient chat must not be empty."),
            "{text}"
        );
        let self_target = json!({"to": session.id.clone(), "message": "hi"});
        let (ok, text) = send_message_call(&services, &session, Some(self_target)).await;
        assert!(
            !ok && text.contains("cannot send a message to the current chat"),
            "{text}"
        );
    }

    #[test]
    fn legacy_manage_tool_names_cover_manage_actions() {
        let enable = json!({"action": "enable", "name": "todo"});
        assert_eq!(
            legacy_manage_tool_names(MANAGE_EXTENSIONS_AND_SKILLS_TOOL_NAME, enable.as_object()),
            &["extensionmanager__manage_extensions", "manage_extensions"]
        );
        assert!(legacy_manage_tool_names("set_thinking_effort", None).is_empty());
    }

    fn install_test_skill(dir: &std::path::Path, name: &str, body: &str) {
        let skill_dir = dir.join(".agents/skills").join(name);
        std::fs::create_dir_all(&skill_dir).unwrap();
        let content = format!("---\nname: {name}\ndescription: Review helper.\n---\n{body}\n");
        std::fs::write(skill_dir.join("SKILL.md"), content).unwrap();
    }

    async fn loaded_skills_prompt(
        services: &StateMachineServices,
        session: &Session,
        config: &Config,
    ) -> String {
        let snapshot = services.current_tools(&session.id).await.unwrap();
        let parts = skills_prompt_parts(services, session, &snapshot, config).await;
        let found = parts.iter().find(|(key, _)| key == "skills");
        found.map(|(_, text)| text.clone()).unwrap_or_default()
    }

    #[tokio::test]
    async fn project_skill_identity_ignores_config_names_and_other_repos() {
        let (dir, services, session, config) =
            test_setup("enabled_skills:\n  - test-review\nextensions:\n").await;
        let config_file = dir.path().join("config.yaml");
        let before = std::fs::read_to_string(&config_file).unwrap();
        assert!(before.contains("test-review"));
        install_test_skill(dir.path(), "test-review", "BODY_TOKEN");
        let loaded = loaded_skills_prompt(&services, &session, &config).await;
        assert!(!loaded.contains("BODY_TOKEN"), "{loaded}");
        let (ok, text) =
            manage!(services, session, config, {"action": "enable", "name": "test-review"});
        assert!(ok && text.contains("now enabled"), "{text}");
        assert_eq!(std::fs::read_to_string(&config_file).unwrap(), before);
        let loaded = loaded_skills_prompt(&services, &session, &config).await;
        assert!(loaded.contains("BODY_TOKEN"), "{loaded}");
        let other_repo = tempfile::tempdir().unwrap();
        install_test_skill(other_repo.path(), "test-review", "OTHER_REPO_BODY");
        let mut other_session = session.clone();
        other_session.working_dir = other_repo.path().to_path_buf();
        let loaded = loaded_skills_prompt(&services, &other_session, &config).await;
        assert!(!loaded.contains("OTHER_REPO_BODY"), "{loaded}");
    }

    #[tokio::test]
    async fn concurrent_skill_enables_both_survive() {
        let (dir, services, session, config) = test_setup("extensions:\n").await;
        install_test_skill(dir.path(), "alpha", "BODY_ALPHA");
        install_test_skill(dir.path(), "beta", "BODY_BETA");
        let enable = |name: &str| json!({"action": "enable", "name": name});
        let (first, second) = tokio::join!(
            run_manage(&services, &session, &config, enable("alpha")),
            run_manage(&services, &session, &config, enable("beta"))
        );
        assert!(first.0 && second.0, "{first:?} {second:?}");
        let loaded = loaded_skills_prompt(&services, &session, &config).await;
        assert!(loaded.contains("BODY_ALPHA") && loaded.contains("BODY_BETA"));
    }

    #[tokio::test]
    async fn global_skill_enable_persists_to_config() {
        let (dir, services, session, config) = test_setup("extensions:\n").await;
        let config_path = dir.path().join("config.yaml");
        let config_text = || std::fs::read_to_string(&config_path).unwrap();
        let (ok, text) =
            manage!(services, session, config, {"action": "enable", "name": "goose-doc-guide"});
        assert!(ok && text.contains("now enabled"), "{text}");
        assert!(config_text().contains("goose-doc-guide"));
        let (ok, text) =
            manage!(services, session, config, {"action": "disable", "name": "goose-doc-guide"});
        assert!(ok && text.contains("now disabled"), "{text}");
        assert!(!config_text().contains("goose-doc-guide"));
    }

    #[tokio::test]
    async fn subagent_prompt_omits_unloaded_items() {
        let (dir, services, session, config) = test_setup("extensions:\n").await;
        install_test_skill(dir.path(), "test-review", "BODY_TOKEN");
        let mut subagent = session.clone();
        subagent.session_type = SessionType::SubAgent;
        let snapshot = services.current_tools(&session.id).await.unwrap();
        let parts = skills_prompt_parts(&services, &subagent, &snapshot, &config).await;
        assert!(parts.iter().all(|(key, _)| key != "unloaded_items"));
        let (ok, _) =
            manage!(services, session, config, {"action": "enable", "name": "test-review"});
        assert!(ok);
        let parts = skills_prompt_parts(&services, &subagent, &snapshot, &config).await;
        assert!(parts.iter().all(|(key, _)| key != "unloaded_items"));
        let skills_part = parts.iter().find(|(k, _)| k == "skills").unwrap();
        assert!(skills_part.1.contains("BODY_TOKEN"));
    }
}
