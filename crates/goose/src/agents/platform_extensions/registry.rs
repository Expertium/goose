use super::{PlatformExtension, PlatformExtensionContext, PLATFORM_EXTENSIONS};
use crate::agents::extension::ExtensionConfig;
use crate::agents::tool_snapshot::{PlatformEntry, PlatformTools};
use crate::config::extensions::name_to_key;
use std::sync::{Arc, Mutex};
use tokio::sync::OnceCell;

pub(crate) type PlatformClients =
    std::collections::HashMap<(String, String), Arc<dyn PlatformExtension>>;

pub(crate) fn is_platform(config: &ExtensionConfig) -> bool {
    if !matches!(
        config,
        ExtensionConfig::Builtin { .. } | ExtensionConfig::Platform { .. }
    ) {
        return false;
    }
    let key = name_to_key(&config.name());
    PLATFORM_EXTENSIONS.contains_key(key.as_str()) || super::is_legacy_removed_extension(&key)
}

#[derive(Default)]
pub struct PlatformExtensions {
    clients: Mutex<PlatformClients>,
}

impl PlatformExtensions {
    pub(crate) fn select(
        &self,
        scope: &str,
        working_dir: Option<std::path::PathBuf>,
        configs: &[ExtensionConfig],
        context: &PlatformExtensionContext,
    ) -> Arc<PlatformTools> {
        let selected: std::collections::HashSet<_> = configs
            .iter()
            .filter(|config| is_platform(config))
            .map(ExtensionConfig::key)
            .collect();
        let mut clients = self.clients.lock().expect("platform clients unavailable");
        clients.retain(|(session, key), _| session != scope || selected.contains(key));
        let entries: Vec<PlatformEntry> = configs
            .iter()
            .filter(|config| is_platform(config))
            .filter_map(|config| {
                let key = name_to_key(&config.name());
                let definition = PLATFORM_EXTENSIONS.get(key.as_str())?;
                let cache_key = (scope.to_string(), key.clone());
                let client = match clients.get(&cache_key) {
                    Some(client) => Arc::clone(client),
                    None => {
                        let client: Arc<dyn PlatformExtension> =
                            Arc::from((definition.client_factory)(context.clone())?);
                        clients.insert(cache_key, Arc::clone(&client));
                        client
                    }
                };
                Some(PlatformEntry {
                    key,
                    config: config.clone(),
                    client,
                    unprefixed: definition.unprefixed_tools,
                })
            })
            .collect();
        drop(clients);
        Arc::new(PlatformTools {
            entries,
            catalog: OnceCell::new(),
            session_id: scope.to_string(),
            working_dir,
        })
    }

    pub(crate) fn release(&self, session: &str) {
        self.clients
            .lock()
            .expect("platform clients unavailable")
            .retain(|(scope, _), _| scope != session);
    }

    #[cfg(test)]
    pub(crate) fn contains(&self, scope: &str, key: &str) -> bool {
        self.clients
            .lock()
            .unwrap()
            .contains_key(&(scope.to_string(), key.to_string()))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::platform_extensions::PlatformExtensionContext;

    fn test_context() -> PlatformExtensionContext {
        PlatformExtensionContext {
            providers: Default::default(),
            session_manager: std::sync::Arc::new(crate::session::SessionManager::instance()),
            scheduler: None,
        }
    }

    fn developer_config(available_tools: Vec<&str>) -> ExtensionConfig {
        ExtensionConfig::Platform {
            name: "developer".to_string(),
            description: String::new(),
            display_name: None,
            bundled: None,
            available_tools: available_tools.into_iter().map(str::to_string).collect(),
        }
    }

    #[test]
    fn select_only_builds_configured_platform_extensions() {
        let platform = PlatformExtensions::default();
        let context = test_context();

        assert!(platform
            .select("scope", None, &[], &context)
            .entries
            .is_empty());

        let config = developer_config(vec!["shell"]);
        let selected = platform.select("scope", None, &[config], &context);
        assert_eq!(selected.entries.len(), 1);
        assert!(matches!(
            &selected.entries[0].config,
            ExtensionConfig::Platform { available_tools, .. } if available_tools == &["shell"]
        ));
    }

    #[test]
    fn native_client_is_scoped_per_session() {
        let platform = PlatformExtensions::default();
        let context = test_context();
        let config = developer_config(vec![]);

        let first = platform.select("session-a", None, std::slice::from_ref(&config), &context);
        let second = platform.select("session-b", None, &[config], &context);

        assert!(!std::sync::Arc::ptr_eq(
            &first.entries[0].client,
            &second.entries[0].client
        ));
    }
}
