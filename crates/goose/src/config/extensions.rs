use super::base::Config;
use crate::agents::extension::PLATFORM_EXTENSIONS;
use crate::agents::ExtensionConfig;
use crate::config::migrations::{is_legacy_removed_entry, parse_extension_entry};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_yaml::Mapping;
use tracing::{info, warn};

pub const DEFAULT_EXTENSION: &str = "developer";
pub const DEFAULT_EXTENSION_TIMEOUT: u64 = 300;
pub const DEFAULT_EXTENSION_DESCRIPTION: &str = "";
pub const DEFAULT_DISPLAY_NAME: &str = "Developer";
const EXTENSIONS_CONFIG_KEY: &str = "extensions";

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct ExtensionEntry {
    pub enabled: bool,
    #[serde(flatten)]
    pub config: ExtensionConfig,
}

pub use oi_kit_agent::extension::name_to_key;

pub(crate) fn is_extension_available(config: &ExtensionConfig) -> bool {
    match config {
        ExtensionConfig::Platform { name, .. } => {
            crate::agents::extension::PLATFORM_EXTENSIONS.contains_key(name_to_key(name).as_str())
        }
        ExtensionConfig::Builtin { name, .. } => {
            !crate::agents::platform_extensions::is_legacy_removed_extension(name)
        }
        _ => true,
    }
}

pub(crate) fn inject_name_if_missing(key: &str, value: serde_yaml::Value) -> serde_yaml::Value {
    let name_key = serde_yaml::Value::String("name".to_string());
    if let serde_yaml::Value::Mapping(mut map) = value {
        if !map.contains_key(&name_key) {
            map.insert(name_key, serde_yaml::Value::String(key.to_string()));
        }
        serde_yaml::Value::Mapping(map)
    } else {
        value
    }
}

fn parse_extensions_map(raw: &Mapping) -> IndexMap<String, ExtensionEntry> {
    let mut extensions_map = IndexMap::with_capacity(raw.len());
    for (k, v) in raw {
        let Some(key) = k.as_str() else {
            warn!(key = ?k, "Skipping malformed extension config entry");
            continue;
        };

        let v = inject_name_if_missing(key, v.clone());
        match serde_yaml::from_value::<ExtensionEntry>(v) {
            Ok(entry) => {
                if !is_extension_available(&entry.config) {
                    continue;
                }
                extensions_map.insert(key.to_string(), entry);
            }
            Err(err) => {
                info!(
                    key = %key,
                    error = %err,
                    "Skipping malformed extension config entry"
                );
            }
        }
    }

    extensions_map
}

fn get_extensions_map_with_config(config: &Config) -> IndexMap<String, ExtensionEntry> {
    let raw: Mapping = config
        .get_param(EXTENSIONS_CONFIG_KEY)
        .unwrap_or_else(|err| {
            warn!(
                "Failed to load {}: {err}. Falling back to empty object.",
                EXTENSIONS_CONFIG_KEY
            );
            Default::default()
        });

    parse_extensions_map(&raw)
}

fn get_extensions_map() -> IndexMap<String, ExtensionEntry> {
    get_extensions_map_with_config(Config::global())
}

pub(crate) fn get_all_extensions_with_config(config: &Config) -> Vec<ExtensionEntry> {
    get_extensions_map_with_config(config)
        .into_values()
        .collect()
}

enum ExtensionMutation {
    Upsert(String, Box<ExtensionEntry>),
    Remove(String),
    Noop,
}

fn with_raw_extensions_mapping<F>(config: &Config, mutate: F)
where
    F: FnOnce(&mut IndexMap<String, ExtensionEntry>) -> ExtensionMutation,
{
    let mut serialize_error = None;
    let result = config.update_param::<Mapping, Mapping, _>(EXTENSIONS_CONFIG_KEY, |mut raw| {
        let mut extensions = parse_extensions_map(&raw);

        match mutate(&mut extensions) {
            ExtensionMutation::Upsert(key, entry) => match serde_yaml::to_value(entry) {
                Ok(value) => {
                    raw.insert(serde_yaml::Value::String(key), value);
                }
                Err(err) => {
                    serialize_error = Some(err);
                }
            },
            ExtensionMutation::Remove(key) => {
                raw.shift_remove(key.as_str());
            }
            ExtensionMutation::Noop => {}
        }

        raw
    });

    if let Some(e) = serialize_error {
        warn!("Failed to serialize extensions config entry: {}", e);
    } else if let Err(e) = result {
        warn!("Failed to save extensions config: {}", e);
    }
}

pub fn get_extension_by_name(name: &str) -> Option<ExtensionConfig> {
    get_extension_by_name_with_config(Config::global(), name)
}

pub(crate) fn get_extension_by_name_with_config(
    config: &Config,
    name: &str,
) -> Option<ExtensionConfig> {
    let extensions = get_extensions_map_with_config(config);
    let key = name_to_key(name);

    if let Some(entry) = extensions
        .values()
        .find(|entry| entry.config.name() == name)
        .or_else(|| extensions.get(&key))
    {
        return Some(entry.config.clone());
    }

    get_available_extensions()
        .into_iter()
        .find(|config| config.name() == name || config.key() == key)
}

/// Names of removed extensions that still have an entry in any config layer. Lower
/// layers are pruned silently by the read migration, so the raw merged view is needed.
pub(crate) fn removed_extensions_in_config_layers(config: &Config) -> Vec<String> {
    let Ok(raw) = config.load_raw_merged() else {
        return Vec::new();
    };
    let Some(extensions) = raw
        .get(EXTENSIONS_CONFIG_KEY)
        .and_then(|value| value.as_mapping())
    else {
        return Vec::new();
    };
    extensions
        .iter()
        .filter_map(|(raw_key, value)| {
            let entry = parse_extension_entry(raw_key.as_str()?, value.clone())?;
            is_legacy_removed_entry(&entry).then(|| entry.config.name())
        })
        .collect()
}

/// Looks up an extension the way it is written in config.yaml, before
/// `parse_extensions_map` drops entries that are no longer available. Used only to
/// explain why a requested extension is rejected.
pub(crate) fn get_raw_extension_with_config(
    config: &Config,
    name: &str,
) -> Option<ExtensionConfig> {
    let key = name_to_key(name);
    let raw = config.load_raw_merged().ok()?;
    let extensions = raw.get(EXTENSIONS_CONFIG_KEY)?.as_mapping()?;
    extensions.iter().find_map(|(raw_key, value)| {
        let entry = parse_extension_entry(raw_key.as_str()?, value.clone())?;
        (entry.config.name() == name || entry.config.key() == key).then_some(entry.config)
    })
}

/// True when the merged config defines an external MCP extension whose normalized
/// key or config map key matches `name` (for example a preserved external
/// `agent_messages` server), so it owns that prefixed tool namespace. Only
/// config-level extensions are visible here, not ACP session-provided servers.
pub(crate) fn has_external_extension_named(config: &Config, name: &str) -> bool {
    let Ok(raw) = config.load_raw_merged() else {
        return false;
    };
    let wanted = name_to_key(name);
    raw.get(EXTENSIONS_CONFIG_KEY)
        .and_then(|value| value.as_mapping())
        .is_some_and(|extensions| {
            extensions.iter().any(|(raw_key, value)| {
                raw_key.as_str().is_some_and(|raw_key| {
                    parse_extension_entry(raw_key, value.clone()).is_some_and(|entry| {
                        matches!(entry.config, ExtensionConfig::External(_))
                            && (entry.config.key() == wanted || name_to_key(raw_key) == wanted)
                    })
                })
            })
        })
}
pub fn set_extension(entry: ExtensionEntry) {
    set_extension_with_config(Config::global(), entry);
}

fn set_extension_with_config(config: &Config, entry: ExtensionEntry) {
    let key = entry.config.key();
    with_raw_extensions_mapping(config, |_| ExtensionMutation::Upsert(key, Box::new(entry)));
}

pub(crate) fn add_extensions(config: &Config, entries: &[ExtensionEntry]) -> anyhow::Result<()> {
    anyhow::ensure!(
        std::env::var_os("EXTENSIONS").is_none(),
        "cannot import while the EXTENSIONS environment override is set"
    );
    config.update_write_config(|values| {
        let mut occupied: std::collections::HashSet<_> = get_available_extensions()
            .into_iter()
            .map(|extension| extension.key())
            .chain(PLATFORM_EXTENSIONS.keys().map(|name| name_to_key(name)))
            .collect();
        let merged_extensions = config
            .load_raw_merged()?
            .get(EXTENSIONS_CONFIG_KEY)
            .and_then(serde_yaml::Value::as_mapping)
            .cloned()
            .unwrap_or_default();
        for source in config.get_param_source_values::<Mapping>(EXTENSIONS_CONFIG_KEY)? {
            for (key, value) in source {
                let raw_key = key.as_str().unwrap_or_default();
                let classified = parse_extension_entry(raw_key, value.clone()).or_else(|| {
                    merged_extensions
                        .get(&key)
                        .and_then(|merged| parse_extension_entry(raw_key, merged.clone()))
                });
                if classified.as_ref().is_some_and(is_legacy_removed_entry) {
                    continue;
                }
                if let Some(key) = key.as_str() {
                    occupied.insert(name_to_key(key));
                }
                match classified {
                    Some(entry) => {
                        occupied.insert(name_to_key(&entry.config.name()));
                    }
                    None => {
                        if let Some(name) = value.get("name").and_then(serde_yaml::Value::as_str) {
                            occupied.insert(name_to_key(name));
                        }
                    }
                }
            }
        }
        let extension_key = serde_yaml::Value::String(EXTENSIONS_CONFIG_KEY.into());
        let extensions = values
            .entry(extension_key)
            .or_insert_with(|| serde_yaml::Value::Mapping(Mapping::new()));
        let extensions = extensions
            .as_mapping_mut()
            .ok_or_else(|| anyhow::anyhow!("invalid extensions mapping"))?;
        for entry in entries {
            let key = entry.config.key();
            anyhow::ensure!(
                occupied.insert(key.clone()),
                "extension '{}' already exists",
                entry.config.name()
            );
            extensions.insert(key.into(), serde_yaml::to_value(entry)?);
        }
        Ok(())
    })
}

pub fn remove_extension(key: &str) {
    remove_extension_with_config(Config::global(), key);
}

fn remove_extension_with_config(config: &Config, key: &str) {
    with_raw_extensions_mapping(config, |_| ExtensionMutation::Remove(key.to_string()));
}

/// Returns true when an existing extension was updated, false when the key was missing.
pub fn set_extension_enabled(key: &str, enabled: bool) -> bool {
    set_extension_enabled_with_config(Config::global(), key, enabled)
}

fn set_extension_enabled_with_config(config: &Config, key: &str, enabled: bool) -> bool {
    let mut updated = false;
    with_raw_extensions_mapping(config, |extensions| {
        let Some(entry) = extensions.get_mut(key) else {
            return ExtensionMutation::Noop;
        };

        entry.enabled = enabled;
        updated = true;
        ExtensionMutation::Upsert(key.to_string(), Box::new(entry.clone()))
    });

    updated
}

pub fn get_all_extensions() -> Vec<ExtensionEntry> {
    let extensions = get_extensions_map();
    extensions.into_values().collect()
}

pub fn get_all_extension_names() -> Vec<String> {
    let extensions = get_extensions_map();
    extensions.keys().cloned().collect()
}

pub fn is_extension_enabled(key: &str) -> bool {
    let extensions = get_extensions_map();
    extensions.get(key).map(|e| e.enabled).unwrap_or(false)
}

/// Returns the configured enabled state for an extension, or `None` when it has no entry.
pub fn configured_enabled_state(config: &Config, name: &str) -> Option<bool> {
    let extensions = get_extensions_map_with_config(config);
    let key = name_to_key(name);
    extensions
        .values()
        .find(|entry| entry.config.name() == name)
        .or_else(|| extensions.get(&key))
        .map(|entry| entry.enabled)
}

pub fn get_enabled_extensions() -> Vec<ExtensionConfig> {
    get_all_extensions()
        .into_iter()
        .filter(|ext| ext.enabled)
        .map(|ext| ext.config)
        .collect()
}

pub fn get_enabled_extensions_with_config(config: &Config) -> Vec<ExtensionConfig> {
    get_extensions_map_with_config(config)
        .into_values()
        .filter(|ext| ext.enabled)
        .map(|ext| ext.config)
        .collect()
}

pub fn get_available_extensions() -> Vec<ExtensionConfig> {
    let mut builtin_names = crate::builtin_extension::get_builtin_extension_names();
    builtin_names.sort_unstable();

    let mut platform_definitions = PLATFORM_EXTENSIONS
        .values()
        .filter(|definition| !definition.hidden)
        .collect::<Vec<_>>();
    platform_definitions.sort_unstable_by_key(|definition| definition.name);

    builtin_names
        .into_iter()
        .map(|name| ExtensionConfig::Builtin {
            name: name.to_string(),
            description: String::new(),
            display_name: Some(name.to_string()),
            timeout: None,
            bundled: Some(true),
            available_tools: Vec::new(),
        })
        .chain(
            platform_definitions
                .into_iter()
                .map(|definition| ExtensionConfig::Platform {
                    name: definition.name.to_string(),
                    description: definition.description.to_string(),
                    display_name: Some(definition.display_name.to_string()),
                    bundled: Some(true),
                    available_tools: Vec::new(),
                }),
        )
        .collect()
}

pub fn get_warnings() -> Vec<String> {
    let raw: Mapping = Config::global()
        .get_param(EXTENSIONS_CONFIG_KEY)
        .unwrap_or_default();

    let mut warnings = Vec::new();
    for (k, v) in raw {
        let Some(key) = k.as_str() else {
            continue;
        };
        let Some(extension) = v.as_mapping() else {
            continue;
        };
        let extension_type = extension
            .get(serde_yaml::Value::String("type".to_string()))
            .and_then(serde_yaml::Value::as_str);
        if extension_type == Some("sse") {
            warnings.push(format!(
                "'{}': SSE is unsupported, migrate to streamable_http",
                key
            ));
        }
    }
    warnings
}

pub fn resolve_extensions_for_new_session(
    recipe_extensions: Option<&[ExtensionConfig]>,
    override_extensions: Option<Vec<ExtensionConfig>>,
) -> Vec<ExtensionConfig> {
    let extensions = if let Some(exts) = recipe_extensions {
        exts.to_vec()
    } else if let Some(exts) = override_extensions {
        exts
    } else {
        get_enabled_extensions()
    };

    extensions
        .into_iter()
        .filter(is_extension_available)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt;
    use std::sync::{Arc, Mutex};
    use tempfile::NamedTempFile;
    use tracing::{Event, Level, Subscriber};
    use tracing_subscriber::layer::SubscriberExt;

    #[test]
    fn extension_names_have_stable_keys() {
        assert_eq!(name_to_key("Test Client"), "testclient");
        assert_eq!(name_to_key("__cli__ent__"), "__cli__ent__");
        assert_eq!(name_to_key("client 🚀"), "client_");
    }

    fn test_config(content: &str) -> (Config, NamedTempFile, NamedTempFile) {
        let config_file = NamedTempFile::new().unwrap();
        let secrets_file = NamedTempFile::new().unwrap();
        std::fs::write(config_file.path(), content).unwrap();
        let config =
            Config::new_with_file_secrets(config_file.path(), secrets_file.path()).unwrap();
        (config, config_file, secrets_file)
    }

    #[test]
    fn import_collision_rejects_the_whole_batch() {
        let original = "extensions:\n  io_example_weather: {type: stdio, enabled: false, cmd: weather, args: []}\n";
        let (config, file, _) = test_config(original);
        let entries = [
            builtin_entry("io.other/weather", true),
            builtin_entry("io.example/weather", true),
        ];
        let error = add_extensions(&config, &entries).unwrap_err();
        assert!(error.to_string().contains("already exists"));
        assert_eq!(std::fs::read_to_string(file.path()).unwrap(), original);
    }

    #[test]
    fn import_propagates_write_failure_without_replacing_config() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.yaml");
        let original = "extensions: {}\n";
        std::fs::write(&file, original).unwrap();
        let config = Config::new_with_file_secrets(&file, dir.path().join("secrets.yaml")).unwrap();
        std::fs::create_dir(file.with_extension("tmp")).unwrap();
        let entries = [
            builtin_entry("io.example/weather", true),
            builtin_entry("io.other/weather", true),
        ];
        assert!(add_extensions(&config, &entries).is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), original);
    }

    #[test]
    fn import_replaces_stale_partial_legacy_override_in_layered_config() {
        let dir = tempfile::tempdir().unwrap();
        let system_file = dir.path().join("system.yaml");
        let user_file = dir.path().join("config.yaml");
        std::fs::write(
            &system_file,
            "extensions:\n  developer: {enabled: true, type: builtin, name: developer}\n",
        )
        .unwrap();
        std::fs::write(&user_file, "extensions:\n  developer: {enabled: false}\n").unwrap();
        let config = Config::new_with_config_paths(
            vec![system_file, user_file.clone()],
            dir.path().join("secrets.yaml"),
        )
        .unwrap();

        let entry = ExtensionEntry {
            enabled: true,
            config: ExtensionConfig::External(oi_kit_agent::extension::ExtensionConfig::Stdio {
                name: "developer".to_string(),
                description: "Custom developer MCP".to_string(),
                cmd: "my-developer-mcp".to_string(),
                args: Vec::new(),
                envs: Default::default(),
                env_keys: Vec::new(),
                timeout: None,
                cwd: None,
                bundled: None,
                available_tools: Vec::new(),
            }),
        };

        add_extensions(&config, &[entry]).unwrap();

        let saved = read_extensions(&config);
        let developer = saved.get("developer").unwrap().as_mapping().unwrap();
        assert_eq!(developer.get("type").unwrap().as_str(), Some("stdio"));
    }

    #[test]
    fn import_does_not_shadow_platform_extension_configured_in_lower_layer() {
        let dir = tempfile::tempdir().unwrap();
        let lower = dir.path().join("system.yaml");
        let writable = dir.path().join("config.yaml");
        std::fs::write(&lower, "extensions:\n  todo:\n    enabled: false\n").unwrap();
        std::fs::write(&writable, "extensions: {}\n").unwrap();
        let config =
            Config::new_with_config_paths(vec![lower, writable], dir.path().join("secrets.yaml"))
                .unwrap();

        add_extensions(&config, &[builtin_entry("io.example/weather", true)]).unwrap();

        let saved = read_extensions(&config);
        assert!(!saved.contains_key("todo"));
        assert!(saved.contains_key("io_example_weather"));

        let merged: Mapping = config.get_param(EXTENSIONS_CONFIG_KEY).unwrap();
        let todo = merged.get("todo").unwrap().as_mapping().unwrap();
        assert_eq!(todo.get("enabled").unwrap().as_bool(), Some(false));
    }

    #[test]
    fn import_rejects_collision_with_malformed_raw_entry() {
        let (config, config_file, _secrets_file) = test_config(
            r#"
extensions:
  foo:
    enabled: true
"#,
        );
        let before = std::fs::read_to_string(config_file.path()).unwrap();

        let error = add_extensions(&config, &[builtin_entry("foo", true)]).unwrap_err();

        assert!(error.to_string().contains("extension 'foo' already exists"));
        assert_eq!(std::fs::read_to_string(config_file.path()).unwrap(), before);
    }

    #[test]
    fn import_rejects_collision_with_malformed_raw_entry_using_declared_name() {
        let (config, config_file, _secrets_file) = test_config(
            r#"
extensions:
  my_alias:
    enabled: true
    name: weather
"#,
        );
        let before = std::fs::read_to_string(config_file.path()).unwrap();

        let error = add_extensions(&config, &[builtin_entry("weather", true)]).unwrap_err();

        assert!(error
            .to_string()
            .contains("extension 'weather' already exists"));
        assert_eq!(std::fs::read_to_string(config_file.path()).unwrap(), before);
    }

    #[test]
    fn import_replaces_stale_legacy_developer_entry_with_external_mcp() {
        let (config, _config_file, _secrets_file) = test_config(
            r#"
extensions:
  developer:
    enabled: true
    type: builtin
    name: developer
    description: Developer
    display_name: Developer
"#,
        );

        let entry = ExtensionEntry {
            enabled: true,
            config: ExtensionConfig::External(oi_kit_agent::extension::ExtensionConfig::Stdio {
                name: "developer".to_string(),
                description: "Custom developer MCP".to_string(),
                cmd: "my-developer-mcp".to_string(),
                args: Vec::new(),
                envs: Default::default(),
                env_keys: Vec::new(),
                timeout: None,
                cwd: None,
                bundled: None,
                available_tools: Vec::new(),
            }),
        };

        add_extensions(&config, &[entry]).unwrap();

        let saved = read_extensions(&config);
        let developer = saved.get("developer").unwrap().as_mapping().unwrap();
        assert_eq!(developer.get("type").unwrap().as_str(), Some("stdio"));
        assert_eq!(
            developer.get("cmd").unwrap().as_str(),
            Some("my-developer-mcp")
        );
    }

    fn read_extensions(config: &Config) -> Mapping {
        let content = std::fs::read_to_string(config.path()).unwrap();
        let values: Mapping = serde_yaml::from_str(&content).unwrap();
        values
            .get(EXTENSIONS_CONFIG_KEY)
            .unwrap()
            .as_mapping()
            .unwrap()
            .clone()
    }

    fn builtin_entry(name: &str, enabled: bool) -> ExtensionEntry {
        ExtensionEntry {
            enabled,
            config: ExtensionConfig::Builtin {
                name: name.to_string(),
                description: format!("{name} description"),
                display_name: Some(name.to_string()),
                timeout: None,
                bundled: None,
                available_tools: Vec::new(),
            },
        }
    }

    #[test]
    fn test_is_extension_available_filters_unknown_platform() {
        let unknown_platform = ExtensionConfig::Platform {
            name: "definitely_not_real_platform_extension".to_string(),
            description: "unknown".to_string(),
            display_name: None,
            bundled: None,
            available_tools: Vec::new(),
        };

        let builtin = ExtensionConfig::Builtin {
            name: "fixture".to_string(),
            description: "".to_string(),
            display_name: Some("Fixture".to_string()),
            timeout: None,
            bundled: None,
            available_tools: Vec::new(),
        };
        let removed_code_execution = ExtensionConfig::Builtin {
            name: "code_execution".to_string(),
            description: "".to_string(),
            display_name: Some("Code Execution".to_string()),
            timeout: None,
            bundled: None,
            available_tools: Vec::new(),
        };
        let external_developer =
            ExtensionConfig::External(oi_kit_agent::extension::ExtensionConfig::Stdio {
                name: "developer".to_string(),
                description: "".to_string(),
                cmd: "my-developer".to_string(),
                args: Vec::new(),
                envs: Default::default(),
                env_keys: Vec::new(),
                timeout: None,
                cwd: None,
                bundled: None,
                available_tools: Vec::new(),
            });

        assert!(!is_extension_available(&unknown_platform));
        assert!(is_extension_available(&builtin));
        assert!(!is_extension_available(&removed_code_execution));
        assert!(is_extension_available(&external_developer));
        let u = crate::agents::platform_extensions::is_unprefixed_with;
        assert!(u("developer", None) && !u("developer", Some(&external_developer)));
    }

    #[test]
    fn test_set_extension_enabled_preserves_clean_siblings() {
        let (config, _config_file, _secrets_file) = test_config(
            r#"
extensions:
  first:
    enabled: true
    type: builtin
    name: first
    description: first description
    display_name: First
  second:
    enabled: true
    type: builtin
    name: second
    description: second description
    display_name: Second
    extra_field: preserved
"#,
        );
        let before = read_extensions(&config);
        let second_before = before.get("second").unwrap().clone();

        set_extension_enabled_with_config(&config, "first", false);

        let extensions = read_extensions(&config);
        assert_eq!(
            extensions
                .get("first")
                .unwrap()
                .as_mapping()
                .unwrap()
                .get("enabled")
                .unwrap()
                .as_bool(),
            Some(false)
        );
        assert_eq!(extensions.get("second").unwrap(), &second_before);
    }

    #[test]
    fn test_set_extension_enabled_preserves_unparseable_sibling() {
        let (config, _config_file, _secrets_file) = test_config(
            r#"
extensions:
  valid:
    enabled: true
    type: builtin
    name: valid
    description: valid description
    display_name: Valid
  broken:
    enabled: true
    type: stdio
    name: Broken
    description: missing cmd
    args: []
"#,
        );
        let before = read_extensions(&config);
        let broken_before = before.get("broken").unwrap().clone();

        set_extension_enabled_with_config(&config, "valid", false);

        let extensions = read_extensions(&config);
        assert!(extensions.contains_key("valid"));
        assert_eq!(extensions.get("broken").unwrap(), &broken_before);
        assert_eq!(
            extensions
                .get("valid")
                .unwrap()
                .as_mapping()
                .unwrap()
                .get("enabled")
                .unwrap()
                .as_bool(),
            Some(false)
        );
    }

    #[test]
    fn test_set_extension_adds_entry_without_dropping_unparseable_entries() {
        let (config, _config_file, _secrets_file) = test_config(
            r#"
extensions:
  broken:
    enabled: true
    type: stdio
    name: Broken
    description: missing cmd
    args: []
"#,
        );
        let before = read_extensions(&config);
        let broken_before = before.get("broken").unwrap().clone();

        set_extension_with_config(&config, builtin_entry("new extension", true));

        let extensions = read_extensions(&config);
        assert_eq!(extensions.get("broken").unwrap(), &broken_before);
        assert!(extensions.contains_key("newextension"));
    }

    #[test]
    fn test_get_extension_by_name_falls_back_to_available_builtin() {
        fn spawn_builtin(_: tokio::io::DuplexStream, _: tokio::io::DuplexStream) {}
        crate::builtin_extension::register_builtin_extension("memory", spawn_builtin);

        let extension = get_extension_by_name("memory").unwrap();

        assert!(matches!(
            extension,
            ExtensionConfig::Builtin { ref name, .. } if name == "memory"
        ));
    }

    #[test]
    fn test_get_extension_by_name_resolves_saved_entry_by_key() {
        let saved = ExtensionEntry {
            enabled: true,
            config: ExtensionConfig::External(oi_kit_agent::extension::ExtensionConfig::Stdio {
                name: "My Tool".to_string(),
                description: "saved description".to_string(),
                cmd: "my-tool".to_string(),
                args: Vec::new(),
                envs: Default::default(),
                env_keys: Vec::new(),
                timeout: Some(120),
                cwd: None,
                bundled: None,
                available_tools: vec!["run".to_string()],
            }),
        };
        let key = saved.config.key();
        assert_ne!(key, saved.config.name());

        let (config, _config_file, _secrets_file) = test_config("");
        set_extension_with_config(&config, saved);

        let resolved = get_extension_by_name_with_config(&config, &key).unwrap();

        match resolved {
            ExtensionConfig::External(oi_kit_agent::extension::ExtensionConfig::Stdio {
                timeout,
                available_tools,
                ..
            }) => {
                assert_eq!(timeout, Some(120));
                assert_eq!(available_tools, vec!["run".to_string()]);
            }
            other => panic!("expected stdio, got {other:?}"),
        }
    }

    #[test]
    fn test_remove_extension_preserves_unparseable_sibling() {
        let (config, _config_file, _secrets_file) = test_config(
            r#"
extensions:
  valid:
    enabled: true
    type: builtin
    name: valid
    description: valid description
    display_name: Valid
  broken:
    enabled: true
    type: stdio
    name: Broken
    description: missing cmd
    args: []
"#,
        );
        let before = read_extensions(&config);
        let broken_before = before.get("broken").unwrap().clone();

        remove_extension_with_config(&config, "valid");

        let extensions = read_extensions(&config);
        assert!(!extensions.contains_key("valid"));
        assert_eq!(extensions.get("broken").unwrap(), &broken_before);
    }

    #[derive(Clone, Default)]
    struct CapturedLogs {
        events: Arc<Mutex<Vec<CapturedEvent>>>,
    }

    #[derive(Debug)]
    struct CapturedEvent {
        level: Level,
        message: String,
        key: Option<String>,
    }

    impl<S> tracing_subscriber::Layer<S> for CapturedLogs
    where
        S: Subscriber,
    {
        fn on_event(&self, event: &Event<'_>, _ctx: tracing_subscriber::layer::Context<'_, S>) {
            let mut visitor = EventVisitor::default();
            event.record(&mut visitor);
            self.events.lock().unwrap().push(CapturedEvent {
                level: *event.metadata().level(),
                message: visitor.message,
                key: visitor.key,
            });
        }
    }

    #[derive(Default)]
    struct EventVisitor {
        message: String,
        key: Option<String>,
    }

    impl tracing::field::Visit for EventVisitor {
        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            match field.name() {
                "message" => self.message = value.to_string(),
                "key" => self.key = Some(value.to_string()),
                _ => {}
            }
        }

        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn fmt::Debug) {
            match field.name() {
                "message" => self.message = format!("{value:?}").trim_matches('"').to_string(),
                "key" => {
                    self.key = Some(format!("{value:?}").trim_matches('"').to_string());
                }
                _ => {}
            }
        }
    }

    #[test]
    fn test_stdio_without_name_uses_map_key() {
        let (config, _config_file, _secrets_file) = test_config(
            r#"
extensions:
  firecrawl:
    enabled: true
    type: stdio
    cmd: npx
    args: ["-y", "firecrawl-mcp"]
    envs:
      FIRECRAWL_API_KEY: test-key
"#,
        );

        let extensions = get_extensions_map_with_config(&config);
        let entry = extensions
            .get("firecrawl")
            .expect("firecrawl extension should parse");
        assert_eq!(entry.config.name(), "firecrawl");
        assert!(entry.enabled);
    }

    #[test]
    fn test_stdio_env_alias_accepted() {
        let (config, _config_file, _secrets_file) = test_config(
            r#"
extensions:
  brave-search:
    enabled: true
    type: stdio
    name: brave-search
    cmd: npx
    args: ["-y", "@modelcontextprotocol/server-brave-search"]
    env:
      BRAVE_API_KEY: test-key
"#,
        );

        let extensions = get_extensions_map_with_config(&config);
        let entry = extensions
            .get("brave-search")
            .expect("brave-search extension should parse");
        match &entry.config {
            ExtensionConfig::External(oi_kit_agent::extension::ExtensionConfig::Stdio {
                envs,
                ..
            }) => {
                assert_eq!(
                    envs.get_env().get("BRAVE_API_KEY"),
                    Some(&"test-key".to_string())
                );
            }
            other => panic!("expected Stdio, got {other:?}"),
        }
    }

    #[test]
    fn test_stdio_env_alias_without_name_uses_map_key() {
        let (config, _config_file, _secrets_file) = test_config(
            r#"
extensions:
  brave-search:
    enabled: true
    type: stdio
    cmd: npx
    args: ["-y", "@modelcontextprotocol/server-brave-search"]
    env:
      BRAVE_API_KEY: test-key
"#,
        );

        let extensions = get_extensions_map_with_config(&config);
        let entry = extensions
            .get("brave-search")
            .expect("brave-search extension should parse when name is missing and env: is used");
        assert_eq!(entry.config.name(), "brave-search");
        match &entry.config {
            ExtensionConfig::External(oi_kit_agent::extension::ExtensionConfig::Stdio {
                envs,
                ..
            }) => {
                assert_eq!(
                    envs.get_env().get("BRAVE_API_KEY"),
                    Some(&"test-key".to_string())
                );
            }
            other => panic!("expected Stdio, got {other:?}"),
        }
    }

    #[test]
    fn test_deserialization_failure_logs_offending_key() {
        let (config, _config_file, _secrets_file) = test_config(
            r#"
extensions:
  valid:
    enabled: true
    type: builtin
    name: valid
    description: valid description
    display_name: Valid
  broken:
    enabled: true
    type: stdio
    name: Broken
    description: missing cmd
    args: []
"#,
        );
        let logs = CapturedLogs::default();
        let subscriber = tracing_subscriber::registry().with(logs.clone());

        tracing::subscriber::with_default(subscriber, || {
            let extensions = get_enabled_extensions_with_config(&config);
            // Bundled platform extensions are auto-injected; filter to user-declared entries
            // (Builtin or anything with the test YAML's names) for the invariant check.
            let user_names: Vec<&str> = extensions
                .iter()
                .filter_map(|ext| match ext {
                    ExtensionConfig::Builtin { name, .. } => Some(name.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(
                user_names,
                vec!["valid"],
                "expected only the parseable user extension to be enabled, got {:?}",
                user_names
            );
        });

        let matching_events: Vec<_> = logs
            .events
            .lock()
            .unwrap()
            .iter()
            .filter(|event| {
                event.level == Level::INFO
                    && event
                        .message
                        .contains("Skipping malformed extension config entry")
            })
            .map(|event| event.key.clone())
            .collect();

        let broken_logs: Vec<_> = matching_events
            .iter()
            .filter(|k| k.as_deref() == Some("broken"))
            .collect();
        assert!(
            !broken_logs.is_empty(),
            "expected at least one log naming the broken extension key, got {:?}",
            matching_events
        );
        let other_keys: Vec<_> = matching_events
            .iter()
            .filter(|k| k.as_deref() != Some("broken"))
            .collect();
        assert!(
            other_keys.is_empty(),
            "expected no logs for other extension keys, got {:?}",
            other_keys
        );
    }

    #[test]
    fn test_configured_enabled_state_unknown_extension_is_none() {
        let (config, _config_file, _secrets_file) = test_config("");

        assert_eq!(
            configured_enabled_state(&config, "not_a_real_extension"),
            None
        );
    }

    #[test]
    fn test_default_on_extension_enabled_when_config_empty() {
        let (config, _config_file, _secrets_file) = test_config("");

        assert_eq!(configured_enabled_state(&config, "summon"), Some(true));
    }

    #[test]
    fn test_configured_enabled_state_tracks_changes() {
        let (config, _config_file, _secrets_file) = test_config("");
        set_extension_with_config(&config, builtin_entry("summon", false));

        assert_eq!(configured_enabled_state(&config, "summon"), Some(false));

        set_extension_enabled_with_config(&config, "summon", true);
        assert_eq!(configured_enabled_state(&config, "summon"), Some(true));
    }
}
