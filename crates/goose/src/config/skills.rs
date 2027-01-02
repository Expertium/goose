use super::{Config, ConfigError};

const ENABLED_SKILLS_KEY: &str = "enabled_skills";

pub(crate) fn enabled_skills_with_config(config: &Config) -> Vec<String> {
    config
        .get_param::<Vec<String>>(ENABLED_SKILLS_KEY)
        .unwrap_or_default()
        .into_iter()
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .collect()
}

pub(crate) fn persist_skill_enabled(
    config: &Config,
    name: &str,
    enabled: bool,
) -> Result<(), ConfigError> {
    let has = enabled_skills_with_config(config)
        .iter()
        .any(|skill| skill.eq_ignore_ascii_case(name));
    if has == enabled {
        return Ok(());
    }
    config.update_param::<Vec<String>, Vec<String>, _>(ENABLED_SKILLS_KEY, |mut skills| {
        if enabled {
            skills.push(name.to_string());
        } else {
            skills.retain(|skill| !skill.eq_ignore_ascii_case(name));
        }
        skills
    })
}
