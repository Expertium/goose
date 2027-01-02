use crate::agents::extension::PLATFORM_EXTENSIONS;
use crate::agents::platform_extensions::is_legacy_removed_extension;
use crate::agents::ExtensionConfig;
use crate::config::extensions::{inject_name_if_missing, ExtensionEntry};
use crate::config::providers::ProviderEntry;
use serde_yaml::Mapping;

const EXTENSIONS_CONFIG_KEY: &str = "extensions";
const PROVIDERS_CONFIG_KEY: &str = "providers";
const ACTIVE_PROVIDER_KEY: &str = "active_provider";

#[cfg(test)]
pub fn run_migrations(config: &mut Mapping) -> bool {
    run_migrations_inner(config, None)
}

/// Write-path migrations that also receive the raw merged view of all config
/// layers, so a partial override in the writable layer (for example
/// `developer: { enabled: false }` alongside a lower-layer legacy entry) can
/// be classified by what it resolves to after merging.
pub fn run_write_migrations(config: &mut Mapping, merged: &Mapping) -> bool {
    run_migrations_inner(config, Some(merged))
}

fn run_migrations_inner(config: &mut Mapping, merged: Option<&Mapping>) -> bool {
    let mut changed = false;
    changed |= migrate_legacy_removed_extensions(config, merged);
    changed |= migrate_platform_extensions(config);
    changed |= migrate_provider_config(config);
    changed
}

/// Run only non-destructive migrations suitable for in-memory read paths.
/// Provider migration is excluded because it removes flat keys that
/// `get_param()` callers may still look up directly.
pub fn run_read_migrations(config: &mut Mapping) {
    migrate_legacy_removed_extensions(config, None);
    migrate_platform_extensions(config);
}

fn read_enabled_field(value: &serde_yaml::Value) -> Option<bool> {
    value
        .as_mapping()?
        .get(serde_yaml::Value::String("enabled".to_string()))?
        .as_bool()
}

/// Prune raw config entries for extensions that were removed from Goose.
///
/// `parse_extensions_map` hides legacy Builtin entries from runtime callers,
/// so the stale raw entries would otherwise linger in config.yaml forever.
/// Only Builtin/Platform entries are removed; External MCP servers that happen
/// to use one of the legacy names are user configuration and are kept.
///
/// A partial override entry (one without a `type`, e.g. `developer: { enabled:
/// false }`) cannot be classified on its own; when `merged` is provided, it is
/// classified by the entry it resolves to after merging all config layers.
pub(crate) fn migrate_legacy_removed_extensions(
    config: &mut Mapping,
    merged: Option<&Mapping>,
) -> bool {
    let extensions_key = serde_yaml::Value::String(EXTENSIONS_CONFIG_KEY.to_string());
    let Some(serde_yaml::Value::Mapping(mut extensions_map)) = config.get(&extensions_key).cloned()
    else {
        return false;
    };

    let merged_extensions = merged.and_then(|merged| {
        merged
            .get(&extensions_key)
            .and_then(serde_yaml::Value::as_mapping)
    });

    let stale_keys: Vec<serde_yaml::Value> = extensions_map
        .iter()
        .filter_map(|(key, value)| {
            let key_str = key.as_str()?;
            let entry = parse_extension_entry(key_str, value.clone()).or_else(|| {
                merged_extensions
                    .and_then(|map| map.get(key))
                    .and_then(|merged_value| parse_extension_entry(key_str, merged_value.clone()))
            });
            let is_stale = entry.as_ref().is_some_and(is_legacy_removed_entry);
            is_stale.then(|| serde_yaml::Value::String(key_str.to_string()))
        })
        .collect();

    if stale_keys.is_empty() {
        return false;
    }

    for key in stale_keys {
        if merged.is_some() {
            // The read path prunes stale entries in memory on every config read; the write
            // path is where the removal is persisted, so only that path warns the user.
            if let Some(name) = key.as_str() {
                tracing::warn!("{}", removed_extension_warning(name));
            }
        }
        extensions_map.shift_remove(&key);
    }
    config.insert(extensions_key, serde_yaml::Value::Mapping(extensions_map));
    true
}

/// Explains that an entry for a removed extension is ignored.
pub(crate) fn removed_extension_warning(name: &str) -> String {
    if name == "tom" {
        "The 'tom' extension was removed from Goose: GOOSE_MOIM_MESSAGE_TEXT and \
         GOOSE_MOIM_MESSAGE_FILE are no longer read. Put persistent instructions in a \
         .goosehints file or a recipe instead."
            .to_string()
    } else if name == "agent_messages" {
        "The 'agent_messages' extension was removed from Goose: its capability still \
         exists as the always-on native 'send_message' tool. This config entry is \
         ignored and no longer enables or disables it."
            .to_string()
    } else {
        format!("The '{name}' extension was removed from Goose and its config entry is ignored.")
    }
}

pub(crate) fn parse_extension_entry(key: &str, value: serde_yaml::Value) -> Option<ExtensionEntry> {
    serde_yaml::from_value::<ExtensionEntry>(inject_name_if_missing(key, value)).ok()
}

pub(crate) fn is_legacy_removed_config(config: &ExtensionConfig) -> bool {
    match config {
        ExtensionConfig::Builtin { name, .. } | ExtensionConfig::Platform { name, .. } => {
            is_legacy_removed_extension(name)
        }
        _ => false,
    }
}

pub(crate) fn is_legacy_removed_entry(entry: &ExtensionEntry) -> bool {
    is_legacy_removed_config(&entry.config)
}

fn migrate_platform_extensions(config: &mut Mapping) -> bool {
    let extensions_key = serde_yaml::Value::String(EXTENSIONS_CONFIG_KEY.to_string());

    let extensions_value = config
        .get(&extensions_key)
        .cloned()
        .unwrap_or(serde_yaml::Value::Mapping(Mapping::new()));

    let mut extensions_map: Mapping = match extensions_value {
        serde_yaml::Value::Mapping(m) => m,
        _ => Mapping::new(),
    };

    let mut needs_save = false;

    for (name, def) in PLATFORM_EXTENSIONS.iter() {
        let ext_key = serde_yaml::Value::String(name.to_string());
        let existing = extensions_map.get(&ext_key);

        let needs_migration = match existing {
            None => true,
            Some(value) => match serde_yaml::from_value::<ExtensionEntry>(value.clone()) {
                Ok(entry) => match &entry.config {
                    ExtensionConfig::Platform {
                        description,
                        display_name,
                        ..
                    }
                    | ExtensionConfig::Builtin {
                        description,
                        display_name,
                        ..
                    } => {
                        description != def.description
                            || display_name.as_deref() != Some(def.display_name)
                    }
                    ExtensionConfig::External(_) => false,
                },
                Err(_) => true,
            },
        };

        if needs_migration {
            let existing_entry =
                existing.and_then(|v| serde_yaml::from_value::<ExtensionEntry>(v.clone()).ok());

            let enabled = existing
                .and_then(read_enabled_field)
                .unwrap_or(def.default_enabled);

            let available_tools = existing_entry
                .as_ref()
                .and_then(|entry| match &entry.config {
                    ExtensionConfig::Builtin {
                        available_tools, ..
                    }
                    | ExtensionConfig::Platform {
                        available_tools, ..
                    } => Some(available_tools.clone()),
                    _ => None,
                })
                .unwrap_or_default();

            // If the extension already exists as type 'builtin', preserve that type
            let is_existing_builtin = existing_entry
                .as_ref()
                .is_some_and(|e| matches!(e.config, ExtensionConfig::Builtin { .. }));

            let config = if is_existing_builtin {
                ExtensionConfig::Builtin {
                    name: def.name.to_string(),
                    description: def.description.to_string(),
                    display_name: Some(def.display_name.to_string()),
                    timeout: None,
                    bundled: Some(true),
                    available_tools,
                }
            } else {
                ExtensionConfig::Platform {
                    name: def.name.to_string(),
                    description: def.description.to_string(),
                    display_name: Some(def.display_name.to_string()),
                    bundled: Some(true),
                    available_tools,
                }
            };

            let new_entry = ExtensionEntry { config, enabled };

            if let Ok(value) = serde_yaml::to_value(&new_entry) {
                extensions_map.insert(ext_key, value);
                needs_save = true;
            }
        }
    }

    if needs_save {
        config.insert(extensions_key, serde_yaml::Value::Mapping(extensions_map));
    }

    needs_save
}

/// Remove leftover legacy flat keys when `providers:` block already exists.
fn cleanup_legacy_provider_keys(config: &mut Mapping) -> bool {
    let configured_suffix = "_configured";
    let mut changed = false;

    let stale_keys: Vec<serde_yaml::Value> = config
        .keys()
        .filter(|k| {
            k.as_str()
                .map(|s| {
                    s == "GOOSE_PROVIDER" || s == "GOOSE_MODEL" || s.ends_with(configured_suffix)
                })
                .unwrap_or(false)
        })
        .cloned()
        .collect();

    for key in stale_keys {
        config.shift_remove(&key);
        changed = true;
    }

    changed
}

/// Migrate flat provider keys to the structured `providers:` block.
///
/// Old layout (flat keys):
/// ```yaml
/// GOOSE_PROVIDER: claude-acp
/// GOOSE_MODEL: current
/// claude-acp_configured: true
/// lmstudio_configured: true
/// ```
///
/// New layout:
/// ```yaml
/// active_provider: claude-acp
/// providers:
///   claude-acp:
///     enabled: true
///     model: current
///     configured: true
///   lmstudio:
///     enabled: true
///     model: ""
///     configured: true
/// ```
///
fn migrate_provider_config(config: &mut Mapping) -> bool {
    let providers_key = serde_yaml::Value::String(PROVIDERS_CONFIG_KEY.to_string());

    // If providers block already exists, backfill active_provider from the
    // legacy flat key when missing, then clean up leftover flat keys.
    if config.contains_key(&providers_key) {
        let ap_key = serde_yaml::Value::String(ACTIVE_PROVIDER_KEY.to_string());
        if !config.contains_key(&ap_key) {
            if let Some(legacy) = config
                .get(serde_yaml::Value::String("GOOSE_PROVIDER".to_string()))
                .and_then(|v| v.as_str())
            {
                config.insert(ap_key, serde_yaml::Value::String(legacy.to_string()));
            }
        }
        return cleanup_legacy_provider_keys(config);
    }

    // Read the old flat keys, if present.
    let active_provider = config
        .get(serde_yaml::Value::String("GOOSE_PROVIDER".to_string()))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    let active_model = config
        .get(serde_yaml::Value::String("GOOSE_MODEL".to_string()))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .unwrap_or_default();

    // Scan for `*_configured` keys to discover all previously-used providers.
    let configured_suffix = "_configured";
    let mut discovered_providers: Vec<String> = config
        .keys()
        .filter_map(|k| {
            k.as_str().and_then(|s| {
                if s.ends_with(configured_suffix) {
                    Some(s.trim_end_matches(configured_suffix).to_string())
                } else {
                    None
                }
            })
        })
        .collect();

    // Ensure the active provider is in the list even if no `*_configured`
    // marker exists for it yet.
    if let Some(ref ap) = active_provider {
        if !discovered_providers.contains(ap) {
            discovered_providers.push(ap.clone());
        }
    }

    // If there is nothing to migrate, bail out.
    if discovered_providers.is_empty() && active_provider.is_none() {
        return false;
    }

    // Build the providers mapping.
    let mut providers_map = Mapping::new();
    for name in &discovered_providers {
        let is_active = active_provider.as_deref() == Some(name.as_str());
        let model = if is_active {
            active_model.clone()
        } else {
            String::new()
        };
        let entry = ProviderEntry {
            enabled: true,
            model,
            configured: true,
        };
        if let Ok(value) = serde_yaml::to_value(&entry) {
            providers_map.insert(serde_yaml::Value::String(name.clone()), value);
        }
    }

    config.insert(providers_key, serde_yaml::Value::Mapping(providers_map));

    // Write `active_provider` top-level key.
    if let Some(ref ap) = active_provider {
        config.insert(
            serde_yaml::Value::String(ACTIVE_PROVIDER_KEY.to_string()),
            serde_yaml::Value::String(ap.clone()),
        );
    }

    // Remove old flat keys.
    config.shift_remove(serde_yaml::Value::String("GOOSE_PROVIDER".to_string()));
    config.shift_remove(serde_yaml::Value::String("GOOSE_MODEL".to_string()));
    for name in &discovered_providers {
        let marker_key = serde_yaml::Value::String(format!("{}{}", name, configured_suffix));
        config.shift_remove(&marker_key);
    }

    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    #[test]
    fn test_migrate_platform_extensions_empty_config() {
        let mut config = Mapping::new();
        let changed = run_migrations(&mut config);

        assert!(changed);
        let extensions_key = serde_yaml::Value::String(EXTENSIONS_CONFIG_KEY.to_string());
        assert!(config.contains_key(&extensions_key));
    }

    #[test]
    fn test_migrate_platform_extensions_preserves_restrictions() {
        let mut config = Mapping::new();
        let mut extensions = Mapping::new();
        let todo_entry = ExtensionEntry {
            config: ExtensionConfig::Platform {
                name: "todo".to_string(),
                description: "old description".to_string(),
                display_name: Some("Old Name".to_string()),
                bundled: Some(true),
                available_tools: vec!["todo_read".to_string()],
            },
            enabled: false,
        };
        extensions.insert(
            serde_yaml::Value::String("todo".to_string()),
            serde_yaml::to_value(&todo_entry).unwrap(),
        );
        config.insert(
            serde_yaml::Value::String(EXTENSIONS_CONFIG_KEY.to_string()),
            serde_yaml::Value::Mapping(extensions),
        );

        let changed = run_migrations(&mut config);
        assert!(changed);

        let extensions_key = serde_yaml::Value::String(EXTENSIONS_CONFIG_KEY.to_string());
        let extensions = config.get(&extensions_key).unwrap().as_mapping().unwrap();
        let todo_key = serde_yaml::Value::String("todo".to_string());
        let todo_value = extensions.get(&todo_key).unwrap();
        let todo_entry: ExtensionEntry = serde_yaml::from_value(todo_value.clone()).unwrap();

        assert!(!todo_entry.enabled);
        assert!(matches!(
            todo_entry.config,
            ExtensionConfig::Platform {
                available_tools,
                ..
            } if available_tools == ["todo_read"]
        ));
        assert!(!run_migrations(&mut config));
    }

    #[test]
    fn test_migrate_builtin_extensions_preserves_restrictions() {
        let def = PLATFORM_EXTENSIONS.get("todo").unwrap();
        let mut config = Mapping::new();
        let mut extensions = Mapping::new();
        let todo_entry = ExtensionEntry {
            config: ExtensionConfig::Builtin {
                name: def.name.to_string(),
                description: "old description".to_string(),
                display_name: Some("Old Name".to_string()),
                timeout: Some(30),
                bundled: Some(true),
                available_tools: vec!["todo_read".to_string()],
            },
            enabled: true,
        };
        extensions.insert(
            serde_yaml::Value::String("todo".to_string()),
            serde_yaml::to_value(&todo_entry).unwrap(),
        );
        config.insert(
            serde_yaml::Value::String(EXTENSIONS_CONFIG_KEY.to_string()),
            serde_yaml::Value::Mapping(extensions),
        );

        assert!(run_migrations(&mut config));

        let extensions_key = serde_yaml::Value::String(EXTENSIONS_CONFIG_KEY.to_string());
        let extensions = config.get(&extensions_key).unwrap().as_mapping().unwrap();
        let todo_entry: ExtensionEntry = serde_yaml::from_value(
            extensions
                .get(serde_yaml::Value::String("todo".to_string()))
                .unwrap()
                .clone(),
        )
        .unwrap();

        assert!(todo_entry.enabled);
        assert!(matches!(
            todo_entry.config,
            ExtensionConfig::Builtin {
                available_tools,
                ..
            } if available_tools == ["todo_read"]
        ));
    }

    #[test]
    fn test_migrate_platform_extensions_idempotent() {
        let mut config = Mapping::new();
        run_migrations(&mut config);

        let changed = run_migrations(&mut config);
        assert!(!changed);
    }

    // -----------------------------------------------------------------------
    // Provider migration tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_migrate_provider_config_basic() {
        let mut config = Mapping::new();
        config.insert(
            serde_yaml::Value::String("GOOSE_PROVIDER".to_string()),
            serde_yaml::Value::String("claude-acp".to_string()),
        );
        config.insert(
            serde_yaml::Value::String("GOOSE_MODEL".to_string()),
            serde_yaml::Value::String("current".to_string()),
        );
        config.insert(
            serde_yaml::Value::String("claude-acp_configured".to_string()),
            serde_yaml::Value::Bool(true),
        );

        let changed = migrate_provider_config(&mut config);
        assert!(changed);

        // active_provider should be set
        let active = config
            .get(serde_yaml::Value::String("active_provider".to_string()))
            .unwrap()
            .as_str()
            .unwrap();
        assert_eq!(active, "claude-acp");

        // providers block should exist with the entry
        let providers = config
            .get(serde_yaml::Value::String("providers".to_string()))
            .unwrap()
            .as_mapping()
            .unwrap();
        let entry: ProviderEntry = serde_yaml::from_value(
            providers
                .get(serde_yaml::Value::String("claude-acp".to_string()))
                .unwrap()
                .clone(),
        )
        .unwrap();
        assert!(entry.enabled);
        assert!(entry.configured);
        assert_eq!(entry.model, "current");

        // Old flat keys should be removed
        assert!(!config.contains_key(serde_yaml::Value::String("GOOSE_PROVIDER".to_string())));
        assert!(!config.contains_key(serde_yaml::Value::String("GOOSE_MODEL".to_string())));
        assert!(!config.contains_key(serde_yaml::Value::String(
            "claude-acp_configured".to_string()
        )));
    }

    #[test]
    fn test_migrate_provider_config_multiple_configured() {
        let mut config = Mapping::new();
        config.insert(
            serde_yaml::Value::String("GOOSE_PROVIDER".to_string()),
            serde_yaml::Value::String("claude-acp".to_string()),
        );
        config.insert(
            serde_yaml::Value::String("GOOSE_MODEL".to_string()),
            serde_yaml::Value::String("current".to_string()),
        );
        config.insert(
            serde_yaml::Value::String("claude-acp_configured".to_string()),
            serde_yaml::Value::Bool(true),
        );
        config.insert(
            serde_yaml::Value::String("lmstudio_configured".to_string()),
            serde_yaml::Value::Bool(true),
        );

        let changed = migrate_provider_config(&mut config);
        assert!(changed);

        let providers = config
            .get(serde_yaml::Value::String("providers".to_string()))
            .unwrap()
            .as_mapping()
            .unwrap();

        // Both providers should exist
        let claude: ProviderEntry = serde_yaml::from_value(
            providers
                .get(serde_yaml::Value::String("claude-acp".to_string()))
                .unwrap()
                .clone(),
        )
        .unwrap();
        assert_eq!(claude.model, "current");
        assert!(claude.configured);

        let lmstudio: ProviderEntry = serde_yaml::from_value(
            providers
                .get(serde_yaml::Value::String("lmstudio".to_string()))
                .unwrap()
                .clone(),
        )
        .unwrap();
        // lmstudio was not the active provider, so model should be empty
        assert_eq!(lmstudio.model, "");
        assert!(lmstudio.configured);

        // Old markers removed
        assert!(!config.contains_key(serde_yaml::Value::String(
            "claude-acp_configured".to_string()
        )));
        assert!(!config.contains_key(serde_yaml::Value::String("lmstudio_configured".to_string())));
    }

    #[test]
    fn test_migrate_provider_config_idempotent() {
        let mut config = Mapping::new();
        config.insert(
            serde_yaml::Value::String("GOOSE_PROVIDER".to_string()),
            serde_yaml::Value::String("openai".to_string()),
        );
        config.insert(
            serde_yaml::Value::String("GOOSE_MODEL".to_string()),
            serde_yaml::Value::String("gpt-4o".to_string()),
        );

        let changed_first = migrate_provider_config(&mut config);
        assert!(changed_first);

        let changed_second = migrate_provider_config(&mut config);
        assert!(!changed_second, "Second migration run should be a no-op");
    }

    #[test]
    fn test_migrate_provider_config_empty_config() {
        let mut config = Mapping::new();

        let changed = migrate_provider_config(&mut config);
        assert!(!changed, "Empty config should not trigger migration");
    }

    #[test]
    fn test_migrate_provider_config_no_model() {
        let mut config = Mapping::new();
        config.insert(
            serde_yaml::Value::String("GOOSE_PROVIDER".to_string()),
            serde_yaml::Value::String("anthropic".to_string()),
        );
        // No GOOSE_MODEL key

        let changed = migrate_provider_config(&mut config);
        assert!(changed);

        let providers = config
            .get(serde_yaml::Value::String("providers".to_string()))
            .unwrap()
            .as_mapping()
            .unwrap();
        let entry: ProviderEntry = serde_yaml::from_value(
            providers
                .get(serde_yaml::Value::String("anthropic".to_string()))
                .unwrap()
                .clone(),
        )
        .unwrap();
        assert_eq!(entry.model, "");
    }

    #[test]
    fn test_cleanup_legacy_keys_when_providers_exists() {
        let mut config = Mapping::new();
        // Simulate state: providers block exists but stale flat keys remain
        let mut providers_map = Mapping::new();
        if let Ok(value) = serde_yaml::to_value(&ProviderEntry {
            enabled: true,
            model: "current".to_string(),
            configured: true,
        }) {
            providers_map.insert(serde_yaml::Value::String("claude-acp".to_string()), value);
        }
        config.insert(
            serde_yaml::Value::String("providers".to_string()),
            serde_yaml::Value::Mapping(providers_map),
        );
        config.insert(
            serde_yaml::Value::String("GOOSE_PROVIDER".to_string()),
            serde_yaml::Value::String("lmstudio".to_string()),
        );
        config.insert(
            serde_yaml::Value::String("GOOSE_MODEL".to_string()),
            serde_yaml::Value::String("some-model".to_string()),
        );
        config.insert(
            serde_yaml::Value::String("claude-acp_configured".to_string()),
            serde_yaml::Value::Bool(true),
        );

        let changed = migrate_provider_config(&mut config);
        assert!(changed);

        // Legacy keys should be gone
        assert!(!config.contains_key(serde_yaml::Value::String("GOOSE_PROVIDER".to_string())));
        assert!(!config.contains_key(serde_yaml::Value::String("GOOSE_MODEL".to_string())));
        assert!(!config.contains_key(serde_yaml::Value::String(
            "claude-acp_configured".to_string()
        )));

        // Providers block should be untouched
        assert!(config.contains_key(serde_yaml::Value::String("providers".to_string())));

        // active_provider should be backfilled from legacy GOOSE_PROVIDER
        assert_eq!(
            config
                .get(serde_yaml::Value::String("active_provider".to_string()))
                .and_then(|v| v.as_str()),
            Some("lmstudio")
        );
    }

    #[test]
    fn test_migrate_legacy_removed_extensions_prunes_builtin_and_platform() {
        let mut config: Mapping = serde_yaml::from_str(
            r#"
extensions:
  developer:
    enabled: true
    type: builtin
    name: developer
    description: Developer tools
    display_name: Developer
    timeout: 300
    bundled: true
  code_execution:
    enabled: true
    type: platform
    name: code_execution
    description: Code execution
    display_name: Code Execution
    bundled: true
  tom:
    enabled: true
    type: builtin
    name: tom
  chatrecall:
    enabled: true
    type: builtin
    name: chatrecall
  developer_alias:
    enabled: true
    type: builtin
    name: developer
  agent_messages:
    enabled: true
    type: platform
    name: agent_messages
    description: Agent Messages
    display_name: Agent Messages
    bundled: true
  memory:
    enabled: true
    type: builtin
    name: memory
    description: Memory
    display_name: Memory
"#,
        )
        .unwrap();

        assert!(migrate_legacy_removed_extensions(&mut config, None));

        let extensions_key = serde_yaml::Value::String(EXTENSIONS_CONFIG_KEY.to_string());
        let extensions = config.get(&extensions_key).unwrap().as_mapping().unwrap();
        for removed in [
            "developer",
            "code_execution",
            "developer_alias",
            "tom",
            "chatrecall",
            "agent_messages",
        ] {
            assert!(!extensions.contains_key(serde_yaml::Value::String(removed.to_string())));
        }
        assert!(extensions.contains_key(serde_yaml::Value::String("memory".to_string())));

        assert!(!migrate_legacy_removed_extensions(&mut config, None));
    }

    #[derive(Clone, Default)]
    struct CapturedWarnings(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for CapturedWarnings {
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
            self.0.lock().unwrap().push(message.0);
        }
    }

    fn migrate_with_captured_warnings(
        config: &mut Mapping,
        merged: Option<&Mapping>,
    ) -> (bool, Vec<String>) {
        let warnings = CapturedWarnings::default();
        let subscriber = tracing_subscriber::layer::SubscriberExt::with(
            tracing_subscriber::registry(),
            warnings.clone(),
        );
        let mut removed = false;
        tracing::subscriber::with_default(subscriber, || {
            removed = migrate_legacy_removed_extensions(config, merged);
        });
        let captured = warnings.0.lock().unwrap().clone();
        (removed, captured)
    }

    #[test]
    fn test_persisting_removed_tom_entry_warns_about_moim() {
        let mut config: Mapping = serde_yaml::from_str(
            "extensions:\n  tom:\n    enabled: true\n    type: builtin\n    name: tom\n",
        )
        .unwrap();

        let (removed, warnings) =
            migrate_with_captured_warnings(&mut config, Some(&Mapping::new()));

        assert!(removed);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("tom"));
        assert!(warnings[0].contains("GOOSE_MOIM_MESSAGE_TEXT"));
        assert!(warnings[0].contains(".goosehints"));
    }

    #[test]
    fn test_persisting_removed_agent_messages_entry_warns_about_send_message() {
        let mut config: Mapping = serde_yaml::from_str(
            "extensions:\n  agent_messages:\n    enabled: true\n    type: platform\n    name: agent_messages\n",
        )
        .unwrap();

        let (removed, warnings) =
            migrate_with_captured_warnings(&mut config, Some(&Mapping::new()));

        assert!(removed);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("agent_messages"));
        assert!(warnings[0].contains("send_message"));
        assert!(warnings[0].contains("always-on"));
    }

    #[test]
    fn test_in_memory_legacy_entry_prune_does_not_warn() {
        let mut config: Mapping = serde_yaml::from_str(
            "extensions:\n  tom:\n    enabled: true\n    type: builtin\n    name: tom\n",
        )
        .unwrap();

        let (removed, warnings) = migrate_with_captured_warnings(&mut config, None);

        assert!(removed);
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[test]
    fn test_migrate_legacy_removed_extensions_keeps_external_mcp() {
        let mut config: Mapping = serde_yaml::from_str(
            r#"
extensions:
  developer:
    enabled: true
    type: stdio
    name: developer
    description: My own developer MCP
    cmd: my-developer-mcp
    args: []
    timeout: 300
  code_execution:
    enabled: true
    type: streamable_http
    name: code_execution
    description: My own code execution MCP
    uri: "http://127.0.0.1:8080/mcp"
  agent_messages:
    enabled: true
    type: stdio
    name: agent_messages
    description: My own agent messages MCP
    cmd: my-agent-messages-mcp
    args: []
    timeout: 300
  broken: "not-a-mapping"
"#,
        )
        .unwrap();

        assert!(!migrate_legacy_removed_extensions(&mut config, None));

        let extensions_key = serde_yaml::Value::String(EXTENSIONS_CONFIG_KEY.to_string());
        let extensions = config.get(&extensions_key).unwrap().as_mapping().unwrap();
        for name in ["developer", "code_execution", "agent_messages"] {
            let entry: ExtensionEntry = serde_yaml::from_value(
                extensions
                    .get(serde_yaml::Value::String(name.to_string()))
                    .unwrap()
                    .clone(),
            )
            .unwrap();
            assert!(matches!(entry.config, ExtensionConfig::External(_)));
            assert_eq!(entry.config.name(), name);
        }
        assert!(extensions.contains_key(serde_yaml::Value::String("broken".to_string())));
    }

    #[test]
    fn test_config_load_prunes_legacy_removed_extensions_and_persists() {
        let temp_dir = tempfile::tempdir().unwrap();
        let config_path = temp_dir.path().join("config.yaml");
        let secrets_path = temp_dir.path().join("secrets.yaml");
        let initial_config = r#"
extensions:
  developer:
    enabled: true
    type: builtin
    name: developer
    description: Developer tools
    display_name: Developer
    timeout: 300
    bundled: true
  code_execution_legacy:
    enabled: true
    type: platform
    name: code_execution
    description: Code execution
    display_name: Code Execution
    bundled: true
  code_execution:
    enabled: true
    type: streamable_http
    name: code_execution
    description: External code MCP
    uri: "http://127.0.0.1:8080/mcp"
"#;
        std::fs::write(&config_path, initial_config).unwrap();

        let config = Config::new_with_file_secrets(&config_path, &secrets_path).unwrap();
        let extensions_key = serde_yaml::Value::String(EXTENSIONS_CONFIG_KEY.to_string());

        // Read path: run_read_migrations cleans the in-memory view only.
        let loaded: Mapping = config.get_param(EXTENSIONS_CONFIG_KEY).unwrap();
        assert!(!loaded.contains_key(serde_yaml::Value::String("developer".to_string())));
        assert!(!loaded.contains_key(serde_yaml::Value::String(
            "code_execution_legacy".to_string()
        )));
        let loaded_external: ExtensionEntry = serde_yaml::from_value(
            loaded
                .get(serde_yaml::Value::String("code_execution".to_string()))
                .unwrap()
                .clone(),
        )
        .unwrap();
        assert!(matches!(
            loaded_external.config,
            ExtensionConfig::External(_)
        ));

        // The file itself is untouched until a write occurs.
        let on_disk: Mapping =
            serde_yaml::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
        let on_disk_extensions = on_disk.get(&extensions_key).unwrap().as_mapping().unwrap();
        assert!(on_disk_extensions.contains_key(serde_yaml::Value::String("developer".to_string())));

        // Write path: load_write_config runs run_migrations and persists the prune.
        config.set_param("ui_test_marker", "seen").unwrap();

        let persisted: Mapping =
            serde_yaml::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
        let persisted_extensions = persisted
            .get(&extensions_key)
            .unwrap()
            .as_mapping()
            .unwrap();
        assert!(
            !persisted_extensions.contains_key(serde_yaml::Value::String("developer".to_string()))
        );
        assert!(
            !persisted_extensions.contains_key(serde_yaml::Value::String(
                "code_execution_legacy".to_string()
            ))
        );
        let external: ExtensionEntry = serde_yaml::from_value(
            persisted_extensions
                .get(serde_yaml::Value::String("code_execution".to_string()))
                .unwrap()
                .clone(),
        )
        .unwrap();
        assert!(matches!(external.config, ExtensionConfig::External(_)));
    }

    #[test]
    fn test_layered_write_migration_prunes_partial_legacy_override() {
        let dir = tempfile::tempdir().unwrap();
        let system_path = dir.path().join("system.yaml");
        let user_path = dir.path().join("config.yaml");
        let secrets_path = dir.path().join("secrets.yaml");

        std::fs::write(
            &system_path,
            r#"
extensions:
  developer:
    enabled: true
    type: builtin
    name: developer
    description: Developer
    display_name: Developer
  code_execution:
    enabled: true
    type: platform
    name: code_execution
    description: Code Execution
    display_name: Code Execution
  external_mcp:
    enabled: true
    type: stdio
    name: external_mcp
    cmd: external-mcp
    args: []
"#,
        )
        .unwrap();
        std::fs::write(
            &user_path,
            r#"
extensions:
  developer:
    enabled: false
  code_execution:
    enabled: false
  external_mcp:
    enabled: false
"#,
        )
        .unwrap();

        let config = Config::new_with_config_paths(
            vec![system_path.clone(), user_path.clone()],
            &secrets_path,
        )
        .unwrap();

        // Read path: the merged view already hides the legacy builtins and
        // keeps the external MCP override.
        let loaded: Mapping = config.get_param(EXTENSIONS_CONFIG_KEY).unwrap();
        let key = |name: &str| serde_yaml::Value::String(name.to_string());
        assert!(!loaded.contains_key(key("developer")));
        assert!(!loaded.contains_key(key("code_execution")));
        let external: ExtensionEntry =
            serde_yaml::from_value(loaded.get(key("external_mcp")).unwrap().clone()).unwrap();
        assert!(!external.enabled);
        assert!(matches!(external.config, ExtensionConfig::External(_)));

        // Write path: partial overrides whose merged entry is a legacy
        // Builtin/Platform are pruned; the external MCP override is kept.
        config.set_param("ui_test_marker", "seen").unwrap();

        let persisted: Mapping =
            serde_yaml::from_str(&std::fs::read_to_string(&user_path).unwrap()).unwrap();
        let persisted_extensions = persisted
            .get(key(EXTENSIONS_CONFIG_KEY))
            .unwrap()
            .as_mapping()
            .unwrap();
        assert!(!persisted_extensions.contains_key(key("developer")));
        assert!(!persisted_extensions.contains_key(key("code_execution")));
        let external_override = persisted_extensions
            .get(key("external_mcp"))
            .unwrap()
            .as_mapping()
            .unwrap();
        assert_eq!(
            external_override.get(key("enabled")).unwrap().as_bool(),
            Some(false)
        );
        assert!(!external_override.contains_key(key("type")));
    }
}
