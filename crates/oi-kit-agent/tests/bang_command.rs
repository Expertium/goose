use anyhow::Result;
use oi_kit_agent::bang_command::BangCommandOperation;
use oi_kit_agent::operation::{Emitter, Operation, OperationResult};
use oi_kit_provider_types::conversation::message::{
    AgentMessageContent, Message, MessageContentBlock,
};
use oi_kit_provider_types::conversation::Conversation;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

async fn run(
    operation: &BangCommandOperation,
    messages: Vec<Message>,
) -> Result<OperationResult<Message>> {
    let (tx, _rx) = mpsc::unbounded_channel();
    let emit = Emitter::new(tx, CancellationToken::new());
    let conversation = Conversation::new_unvalidated(messages);
    operation.run(&(), &conversation, &emit).await
}

fn agent_message(body: &str) -> Message {
    Message::user().with_content(MessageContentBlock::AgentMessage(Box::new(
        AgentMessageContent {
            from_session_id: "session-a".to_string(),
            from_title: "Chat A".to_string(),
            body: body.to_string(),
        },
    )))
}

#[tokio::test]
async fn agent_message_body_never_runs_bang_commands() -> Result<()> {
    let operation = BangCommandOperation::new("shell", "command");

    assert!(matches!(
        run(&operation, vec![agent_message("!echo hi")]).await?,
        OperationResult::NotApplicable
    ));
    assert!(matches!(
        run(&operation, vec![Message::user().with_text("!echo hi")]).await?,
        OperationResult::Applied(_)
    ));
    Ok(())
}
