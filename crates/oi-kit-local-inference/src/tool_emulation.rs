//! Shared text-based tool call emulation for local inference backends.
//!
//! Models that do not have native tool-calling support are prompted to emit shell commands
//! as `$ command` on a new line. The parser converts those patterns into Goose tool-call
//! messages.

use pulldown_cmark::{Event, Parser, Tag};

use oi_kit_provider_types::conversation::message::Message;
use rmcp::model::{CallToolRequestParams, Tool};
use serde_json::json;
use std::borrow::Cow;
use uuid::Uuid;

pub(crate) const SHELL_TOOL: &str = "shell";

pub(crate) fn load_tiny_model_prompt() -> String {
    use std::env;

    let os = if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else {
        "unknown"
    };

    let working_directory = env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "unknown".to_string());

    let shell = env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string());

    let context = json!({
        "os": os,
        "working_directory": working_directory,
        "shell": shell,
    });

    crate::prompt_template::render_template("tiny_model_system.md", &context).unwrap_or_else(|e| {
        tracing::warn!("Failed to load tiny_model_system.md: {:?}", e);
        "You are Goose, an AI assistant. You can execute shell commands by starting lines with $."
            .to_string()
    })
}

pub(crate) fn build_emulator_tool_description(tools: &[Tool]) -> String {
    let mut tool_desc = String::from("\n\n# Tools\n\nYou have access to the following tools:\n\n");
    for tool in tools {
        let desc = tool
            .description
            .as_ref()
            .map(|d| d.as_ref())
            .unwrap_or("No description");
        tool_desc.push_str(&format!("- {}: {}\n", tool.name, desc));
    }
    tool_desc
}

pub(crate) enum EmulatorAction {
    Text(String),
    ShellCommand(String),
}

// pulldown-cmark parses complete documents, so fail closed once reparsing would become expensive.
const MAX_MARKDOWN_CONTEXT_BYTES: usize = 256 * 1024;
const MAX_MARKDOWN_PARSE_BYTES: usize = 1024 * 1024;

pub(crate) struct StreamingEmulatorParser {
    buffer: String,
    document: String,
    markdown_context_available: bool,
    markdown_parse_bytes_remaining: usize,
}

fn is_top_level_paragraph_line(markdown: &str, line_start: usize) -> bool {
    let mut depth = 0;
    for (event, range) in Parser::new(markdown).into_offset_iter() {
        match event {
            Event::Start(tag) => {
                if depth == 0
                    && matches!(tag, Tag::Paragraph)
                    && range.start <= line_start
                    && line_start < range.end
                {
                    return true;
                }
                depth += 1;
            }
            Event::End(_) => depth -= 1,
            _ => {}
        }
    }
    false
}

impl StreamingEmulatorParser {
    pub(crate) fn new() -> Self {
        Self {
            buffer: String::new(),
            document: String::new(),
            markdown_context_available: true,
            markdown_parse_bytes_remaining: MAX_MARKDOWN_PARSE_BYTES,
        }
    }

    fn append_markdown_context(&mut self, chunk: &str) {
        if !self.markdown_context_available {
            return;
        }

        if self.document.len().saturating_add(chunk.len()) > MAX_MARKDOWN_CONTEXT_BYTES {
            self.disable_markdown_emulation();
        } else {
            self.document.push_str(chunk);
        }
    }

    fn consume_markdown_parse_budget(&mut self, bytes: usize) -> bool {
        if bytes > self.markdown_parse_bytes_remaining {
            self.disable_markdown_emulation();
            false
        } else {
            self.markdown_parse_bytes_remaining -= bytes;
            true
        }
    }

    fn markdown_matches(
        &mut self,
        range: Option<(usize, usize)>,
        predicate: fn(&str, usize) -> bool,
    ) -> bool {
        let Some((line_start, markdown_end)) = range else {
            return false;
        };
        if !self.consume_markdown_parse_budget(markdown_end) {
            return false;
        }

        let markdown = self
            .document
            .get(..markdown_end)
            .expect("markdown end must be a character boundary");
        predicate(markdown, line_start)
    }

    fn disable_markdown_emulation(&mut self) {
        self.document.clear();
        self.markdown_context_available = false;
        self.markdown_parse_bytes_remaining = 0;
    }

    pub(crate) fn process_chunk(&mut self, chunk: &str) -> Vec<EmulatorAction> {
        self.buffer.push_str(chunk);
        self.append_markdown_context(chunk);
        let mut results = Vec::new();

        while let Some(line_end) = self.buffer.find('\n') {
            let markdown_range = self.markdown_context_available.then(|| {
                let line_start = self.document.len() - self.buffer.len();
                (line_start, line_start + line_end + 1)
            });
            let line = self
                .buffer
                .get(..line_end)
                .expect("line end must be a character boundary")
                .to_string();
            let line_with_newline = self
                .buffer
                .get(..=line_end)
                .expect("newline must be a character boundary")
                .to_string();
            self.buffer.replace_range(..=line_end, "");

            let line_without_cr = line.strip_suffix('\r').unwrap_or(&line);
            if let Some(command) = line_without_cr.strip_prefix('$') {
                if self.markdown_matches(markdown_range, is_top_level_paragraph_line) {
                    let command = command.trim();
                    if !command.is_empty() {
                        results.push(EmulatorAction::ShellCommand(command.to_string()));
                    }
                    continue;
                }
            }

            results.push(EmulatorAction::Text(line_with_newline));
        }

        results
    }

    pub(crate) fn flush(&mut self) -> Vec<EmulatorAction> {
        let mut results = self.process_chunk("");

        if !self.buffer.is_empty() {
            let line = self
                .buffer
                .strip_suffix('\r')
                .unwrap_or(&self.buffer)
                .to_string();
            let markdown_range = self.markdown_context_available.then(|| {
                let line_start = self.document.len() - self.buffer.len();
                (line_start, self.document.len())
            });

            if let Some(command) = line.strip_prefix('$') {
                if self.markdown_matches(markdown_range, is_top_level_paragraph_line) {
                    let command = command.trim();
                    if !command.is_empty() {
                        results.push(EmulatorAction::ShellCommand(command.to_string()));
                    }
                } else {
                    results.push(EmulatorAction::Text(self.buffer.clone()));
                }
            } else {
                results.push(EmulatorAction::Text(self.buffer.clone()));
            }
        }

        self.buffer.clear();
        self.document.clear();
        self.markdown_context_available = true;
        self.markdown_parse_bytes_remaining = MAX_MARKDOWN_PARSE_BYTES;
        results
    }
}

pub(crate) fn message_for_emulator_action(
    action: &EmulatorAction,
    message_id: &str,
) -> (Message, bool) {
    let (name, arguments) = match action {
        EmulatorAction::Text(text) => {
            let mut message = Message::assistant().with_text(text);
            message.id = Some(message_id.to_string());
            return (message, false);
        }
        EmulatorAction::ShellCommand(command) => {
            let mut args = serde_json::Map::new();
            args.insert("command".to_string(), json!(command));
            (SHELL_TOOL, args)
        }
    };
    let tool_call = CallToolRequestParams::new(Cow::Borrowed(name)).with_arguments(arguments);
    let mut message =
        Message::assistant().with_tool_request(Uuid::new_v4().to_string(), Ok(tool_call));
    message.id = Some(message_id.to_string());
    (message, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use oi_kit_provider_types::conversation::message::MessageContent;

    fn parse_chunks(chunks: &[&str]) -> Vec<EmulatorAction> {
        let mut parser = StreamingEmulatorParser::new();
        let mut actions = Vec::new();
        for chunk in chunks {
            actions.extend(parser.process_chunk(chunk));
        }
        actions.extend(parser.flush());
        actions
    }

    fn parse_all(input: &str) -> Vec<EmulatorAction> {
        parse_chunks(&[input])
    }

    fn text(actions: &[EmulatorAction]) -> String {
        actions
            .iter()
            .filter_map(|action| match action {
                EmulatorAction::Text(text) => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    fn shell_commands(actions: &[EmulatorAction]) -> Vec<&str> {
        actions
            .iter()
            .filter_map(|action| match action {
                EmulatorAction::ShellCommand(command) => Some(command.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn plain_text_is_preserved() {
        let input = "Hello, world!\n";
        let actions = parse_all(input);

        assert_eq!(text(&actions), input);
        assert!(shell_commands(&actions).is_empty());
    }

    #[test]
    fn shell_action_emits_bare_native_shell_tool_request() {
        let (message, emitted) =
            message_for_emulator_action(&EmulatorAction::ShellCommand("echo hi".into()), "m1");
        assert!(emitted);
        let call = message
            .content
            .iter()
            .find_map(|content| match content {
                MessageContent::ToolRequest(request) => request.tool_call.as_ref().ok(),
                _ => None,
            })
            .expect("tool request");
        assert_eq!(call.name.as_ref(), "shell");
        assert_eq!(
            call.arguments
                .as_ref()
                .unwrap()
                .get("command")
                .and_then(|v| v.as_str()),
            Some("echo hi")
        );
    }

    #[test]
    fn top_level_shell_commands_are_detected() {
        let actions = parse_chunks(&["Let me check:\n", "$ who", "ami\n$ pwd"]);

        assert_eq!(shell_commands(&actions), ["whoami", "pwd"]);
        assert_eq!(text(&actions), "Let me check:\n");
    }

    #[test]
    fn dollar_sign_mid_sentence_is_text() {
        let input = "It costs $50 per month";
        let actions = parse_all(input);

        assert_eq!(text(&actions), input);
        assert!(shell_commands(&actions).is_empty());
    }

    #[test]
    fn markdown_contained_shell_commands_remain_text() {
        let cases = [
            "````markdown\n$ inert\n````\n",
            "> $ inert\n",
            "- $ inert\n",
            "<div>\n$ inert\n\n",
        ];

        for input in cases {
            let actions = parse_all(input);
            assert_eq!(text(&actions), input, "input: {input:?}");
            assert!(shell_commands(&actions).is_empty(), "input: {input:?}");
        }
    }

    #[test]
    fn removed_code_mode_fences_remain_text() {
        for input in [
            "```execute_javascript\nconsole.log('hi');\n```\n",
            "```list_functions\n{}\n```\n",
            "```get_function_details\n{\"functions\":[\"x\"]}\n```\n",
            "````markdown\n```execute_javascript\ninert();\n```\n````\n",
        ] {
            let actions = parse_all(input);
            assert_eq!(text(&actions), input, "input: {input:?}");
            assert!(shell_commands(&actions).is_empty(), "input: {input:?}");
        }
    }

    #[test]
    fn markdown_parse_work_is_bounded() {
        let mut input = String::from("````markdown\n");
        for _ in 0..1000 {
            input.push_str("$ inert\n");
        }
        input.push_str("````\n$ still inert\n");

        let actions = parse_all(&input);

        assert_eq!(text(&actions), input);
        assert!(shell_commands(&actions).is_empty());
    }

    #[test]
    fn tool_description_omits_code_mode_fences() {
        let description = build_emulator_tool_description(&[]);

        assert!(!description.contains("execute_javascript"));
        assert!(!description.contains("list_functions"));
        assert!(!description.contains("get_function_details"));
    }
}
