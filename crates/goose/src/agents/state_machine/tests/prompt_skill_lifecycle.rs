use anyhow::Result;
use serde_json::json;

use super::calculator_extension::ADD;
use super::pipeline::{
    test_pipeline, MessageKind::Agent, MessageKind::ToolResponse, MessageKind::User,
};

#[tokio::test]
async fn prompt_and_skill_lifecycle() -> Result<()> {
    let (pipeline, api) = test_pipeline().await?;
    std::fs::write(
        pipeline.working_dir().join("AGENTS.md"),
        "ROOT_PROJECT_INSTRUCTION",
    )?;

    api.on("first turn").reply("first reply");
    pipeline.run(["first turn"]).await?;
    assert!(api.calls()[0].system_contains("ROOT_PROJECT_INSTRUCTION"));
    assert!(!api.calls()[0].system_contains("HOT_SKILL_INSTRUCTION"));

    let nested_dir = pipeline.working_dir().join("nested");
    std::fs::create_dir_all(&nested_dir)?;
    std::fs::write(nested_dir.join("AGENTS.md"), "NESTED_PROJECT_INSTRUCTION")?;
    api.on("work in nested")
        .call(ADD, json!({ "value": 1, "path": "nested/file.rs" }));
    api.on("result: 1")
        .call(ADD, json!({ "value": 1, "path": "nested/other.rs" }));
    api.on("result: 2").reply("nested work complete");
    pipeline.run(["work in nested"]).await?;
    let calls = api.calls();
    let [before, after, revisited] = &calls[calls.len() - 3..] else {
        panic!("expected three requests in the nested turn");
    };
    assert!(!before.input_contains("NESTED_PROJECT_INSTRUCTION"));
    for call in [after, revisited] {
        assert_eq!(call.input_occurrences("NESTED_PROJECT_INSTRUCTION"), 1);
        assert!(!call.system_contains("NESTED_PROJECT_INSTRUCTION"));
    }

    api.on("Please summarize the conversation history")
        .reply("summary");
    pipeline.run(["/compact"]).await?;
    api.on("after compaction").reply("continuing");
    pipeline.run(["after compaction"]).await?;
    let after_compaction = api.calls().pop().unwrap();
    assert!(after_compaction.system_contains("ROOT_PROJECT_INSTRUCTION"));
    assert!(!after_compaction.system_contains("NESTED_PROJECT_INSTRUCTION"));
    assert!(!after_compaction.input_contains("NESTED_PROJECT_INSTRUCTION"));

    let skill_dir = pipeline.working_dir().join(".agents/skills/review");
    std::fs::create_dir_all(&skill_dir)?;
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: review\ndescription: Review newly added code\n---\n\
         HOT_SKILL_INSTRUCTION: Review $ARGUMENTS carefully.",
    )?;
    std::fs::write(skill_dir.join("guide.txt"), "SUPPORTING_FILE_CONTENT")?;

    let provider_calls = api.call_count();
    api.on("use the new skill").call(
        "manage_extensions_and_skills",
        json!({ "action": "inspect", "name": "review" }),
    );
    api.on("HOT_SKILL_INSTRUCTION").call(
        "manage_extensions_and_skills",
        json!({ "action": "inspect", "name": "review/guide.txt" }),
    );
    api.on("SUPPORTING_FILE_CONTENT").reply("skill loaded");

    let result = pipeline.run(["use the new skill"]).await?;
    let calls = api.calls();
    assert!(calls[provider_calls].system_contains("review - Review newly added code"));
    assert!(!calls[provider_calls].system_contains("HOT_SKILL_INSTRUCTION"));
    result.assert_message(-4, ToolResponse, "HOT_SKILL_INSTRUCTION");
    result.assert_message(-2, ToolResponse, "SUPPORTING_FILE_CONTENT");
    result.assert_message(-1, Agent, "skill loaded");

    pipeline
        .session_manager
        .update_enabled_skills(&pipeline.session_id, |skills| {
            skills.push("review".to_string())
        })
        .await?;
    api.on("after loading skill").reply("skill enabled");
    pipeline.run(["after loading skill"]).await?;
    let loaded = api.calls().pop().unwrap();
    assert!(loaded.system_contains("HOT_SKILL_INSTRUCTION"));
    assert!(!loaded.system_contains("review - Review newly added code"));

    pipeline
        .session_manager
        .update_enabled_skills(&pipeline.session_id, |skills| {
            skills.retain(|name| name != "review")
        })
        .await?;
    api.on("after unloading skill").reply("skill disabled");
    pipeline.run(["after unloading skill"]).await?;
    let unloaded = api.calls().pop().unwrap();
    assert!(!unloaded.system_contains("HOT_SKILL_INSTRUCTION"));
    assert!(unloaded.system_contains("review - Review newly added code"));

    let provider_calls = api.call_count();
    let result = pipeline.run(["/prompts calculator"]).await?;
    assert_eq!(api.call_count(), provider_calls);
    result.assert_message(-1, Agent, "explain_addition");

    api.on("Why?").reply("Two pairs contain four items.");
    let result = pipeline.run(["/prompt explain_addition"]).await?;
    result.assert_message(-4, User, "What is two plus two?");
    result.assert_message(-3, Agent, "Four.");
    result.assert_message(-2, User, "Why?");
    result.assert_message(-1, Agent, "Two pairs contain four items.");
    let call = api.calls().last().cloned().expect("provider request");
    assert_eq!(call.input_occurrences("What is two plus two?"), 1);
    assert_eq!(call.input_occurrences("Four."), 1);
    assert_eq!(call.input_occurrences("Why?"), 1);

    Ok(())
}

#[tokio::test]
async fn builtin_commands_win_over_skills_and_recipes() -> Result<()> {
    let (pipeline, api) = test_pipeline().await?;
    for name in ["compact", "clear", "summarize"] {
        let skill_dir = pipeline.working_dir().join(".agents/skills").join(name);
        std::fs::create_dir_all(&skill_dir)?;
        std::fs::write(
            skill_dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: Shadowing skill\n---\nSHADOWING_SKILL_BODY"),
        )?;
    }
    let recipe_path = pipeline.working_dir().join("status.yaml");
    std::fs::write(
        &recipe_path,
        "version: 1.0.0\ntitle: Status\ndescription: Shadowing recipe\nprompt: SHADOWING_RECIPE_PROMPT\n",
    )?;
    let mappings = json!([
        { "command": "status", "recipe_path": recipe_path },
        { "command": "summarize", "recipe_path": recipe_path },
    ])
    .to_string();
    let _guard = env_lock::lock_env([("SLASH_COMMANDS", Some(mappings.as_str()))]);

    let status = pipeline.run(["/status"]).await?;
    status.assert_message(-1, Agent, "Session status");
    assert_eq!(api.call_count(), 0);

    api.on("first turn").reply("first reply");
    pipeline.run(["first turn"]).await?;
    api.on("Please summarize the conversation history")
        .reply("summary");
    let compacted = pipeline.run(["/summarize"]).await?;
    compacted.assert_emitted("Compaction complete");

    let cleared = pipeline.run(["/clear"]).await?;
    cleared.assert_message(-1, Agent, "Conversation cleared");

    assert!(api.calls().iter().all(|call| {
        !call.input_contains("SHADOWING_SKILL_BODY")
            && !call.input_contains("SHADOWING_RECIPE_PROMPT")
    }));

    Ok(())
}
