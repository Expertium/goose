use std::collections::HashSet;
use std::path::Path;

use super::types::{SlashCommandEntry, SlashCommandSource};
use super::util::normalize_command_name;
use crate::agents::execute_commands;

pub fn list_builtin_commands() -> Vec<SlashCommandEntry> {
    crate::agents::execute_commands::list_commands()
        .iter()
        .filter(|command| command.name != "skills")
        .map(|command| SlashCommandEntry {
            name: command.name.to_string(),
            description: command.description.to_string(),
            source: SlashCommandSource::Builtin,
            source_path: None,
            input_hint: None,
        })
        .collect()
}

pub fn list_acp_commands(_working_dir: Option<&Path>) -> Vec<SlashCommandEntry> {
    merge_command_sources(
        list_builtin_commands(),
        super::recipe_slash_command::commands_from_mappings(
            super::recipe_slash_command::list_commands(),
        ),
    )
}

pub fn is_builtin_command(command: &str) -> bool {
    let command = normalize_command_name(command);
    // The static list leaves out aliases, and `summarize` is an alias of `compact`.
    command == "summarize"
        || execute_commands::list_commands()
            .iter()
            .any(|builtin| builtin.name == command)
}

pub(super) fn merge_command_sources(
    builtins: Vec<SlashCommandEntry>,
    recipes: Vec<SlashCommandEntry>,
) -> Vec<SlashCommandEntry> {
    let mut commands = builtins;
    let mut reserved_names: HashSet<String> = commands
        .iter()
        .map(|command| normalize_command_name(&command.name))
        .collect();

    for command in recipes {
        let name = normalize_command_name(&command.name);
        if !is_builtin_command(&name) && reserved_names.insert(name) {
            commands.push(command);
        }
    }
    commands
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_acp_safe_builtin_commands() {
        let commands = list_builtin_commands();
        let names: Vec<_> = commands
            .iter()
            .map(|command| command.name.as_str())
            .collect();

        assert_eq!(
            names,
            vec!["prompts", "prompt", "compact", "clear", "doctor", "goal", "grind", "status"]
        );
        assert!(!names.contains(&"skills"));
        assert!(commands
            .iter()
            .all(|command| command.source == SlashCommandSource::Builtin));
    }

    fn entry(name: &str, source: SlashCommandSource) -> SlashCommandEntry {
        SlashCommandEntry {
            name: name.to_string(),
            description: format!("{name} description"),
            source,
            source_path: None,
            input_hint: None,
        }
    }

    #[test]
    fn merge_builtin_wins_over_recipe_on_name_collision() {
        let merged = merge_command_sources(
            vec![entry("compact", SlashCommandSource::Builtin)],
            vec![entry("/COMPACT", SlashCommandSource::Recipe)],
        );

        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].source, SlashCommandSource::Builtin);
    }

    #[test]
    fn list_acp_commands_omits_installed_skills() {
        let _guard = env_lock::lock_env([("SLASH_COMMANDS", Some("[]"))]);
        let dir = tempfile::tempdir().unwrap();
        let skill_dir = dir.path().join(".agents/skills/review");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: review\ndescription: Review code\n---\nReview instructions",
        )
        .unwrap();

        let commands = list_acp_commands(Some(dir.path()));
        for builtin in ["compact", "clear", "doctor"] {
            assert!(
                commands.iter().any(|command| command.name == builtin),
                "missing builtin {builtin}"
            );
        }
        assert!(commands.iter().all(|command| command.name != "review"));
    }

    #[test]
    fn skills_stays_reserved_so_a_recipe_cannot_shadow_it() {
        assert!(crate::agents::execute_commands::list_commands()
            .iter()
            .any(|command| command.name == "skills"));
        assert!(list_builtin_commands()
            .iter()
            .all(|command| command.name != "skills"));
        assert!(is_builtin_command("skills"));
        assert!(is_builtin_command("/SKILLS"));

        let merged = merge_command_sources(
            list_builtin_commands(),
            vec![entry("skills", SlashCommandSource::Recipe)],
        );
        assert!(merged.iter().all(|command| command.name != "skills"));
    }

    #[test]
    fn merge_keeps_distinct_recipes() {
        let merged = merge_command_sources(
            vec![entry("compact", SlashCommandSource::Builtin)],
            vec![entry("review", SlashCommandSource::Recipe)],
        );

        let names: Vec<_> = merged.iter().map(|command| command.name.as_str()).collect();
        assert_eq!(names, vec!["compact", "review"]);
    }
}
