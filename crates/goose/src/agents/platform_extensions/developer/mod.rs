mod edit;
pub mod image;
mod search;
pub mod shell;
mod shell_multiline;
mod shell_output_streaming;
mod shell_process;
mod system;
pub mod tree;

use crate::agents::platform_extensions::PlatformExtension;
use crate::agents::ToolCallContext;
use anyhow::Result;
use async_trait::async_trait;
use edit::{EditTools, FileEditParams, FileWriteParams};
use image::{ImageReadParams, ImageTool};
use indoc::indoc;
use oi_kit_agent::mcp::client::Error;
use rmcp::model::{
    Annotations, CallToolResult, ContentBlock, Implementation, InitializeResult, JsonObject,
    ServerCapabilities, TextContent, Tool, ToolAnnotations,
};
use schemars::{schema_for, JsonSchema};
use search::{GrepParams, ReadFileParams, SearchTools};
use serde_json::Value;
use shell::{shell_display_name, ShellOutput, ShellParams, ShellTool};
use std::sync::Arc;
use system::{SpawnJobParams, SystemStatusParams, SystemTools};
use tokio_util::sync::CancellationToken;
use tree::{TreeParams, TreeTool};

pub static EXTENSION_NAME: &str = "developer";

fn visible_text(text: impl Into<String>) -> ContentBlock {
    ContentBlock::Text(
        TextContent::new(text).with_annotations(Annotations::default().with_priority(0.0)),
    )
}

pub struct DeveloperClient {
    info: InitializeResult,
    shell_tool: Arc<ShellTool>,
    edit_tools: Arc<EditTools>,
    search_tools: Arc<SearchTools>,
    tree_tool: Arc<TreeTool>,
    image_tool: Arc<ImageTool>,
    system_tools: Arc<SystemTools>,
}

fn developer_instructions() -> &'static str {
    if cfg!(windows) {
        indoc! {"
            Use the developer extension to build software and operate a terminal.

            Make sure to use the tools *efficiently* - reading all the content you need in as few
            iterations as possible and then making the requested edits or running commands. You are
            responsible for managing your context window, and to minimize unnecessary turns which
            cost the user money.

            For editing software, prefer the flow of using tree to understand the codebase structure
            and file sizes, grep to find text, and read_file (with start_line and end_line) to read
            the lines you need. Prefer these deterministic tools over shell commands such as type,
            Get-Content, Select-String, findstr, or python -c for reading and searching files.
            Always read before editing. Use write and edit to make changes; edit matches text
            tolerantly and reports nearby line numbers when it finds no match. Use shell for tests,
            builds, and other terminal commands. Test and verify as appropriate.

            Use system_status for GPU utilization and VRAM, free RAM, processes, scheduled tasks,
            and background jobs. Use spawn_job for background or long-running commands instead of
            Start-Process, Invoke-CimMethod Win32_Process, wmic, or schtasks /Create.
        "}
    } else {
        indoc! {"
            Use the developer extension to build software and operate a terminal.

            Make sure to use the tools *efficiently* - reading all the content you need in as few
            iterations as possible and then making the requested edits or running commands. You are
            responsible for managing your context window, and to minimize unnecessary turns which
            cost the user money.

            For editing software, prefer the flow of using tree to understand the codebase structure
            and file sizes, grep to find text, and read_file (with start_line and end_line) to read
            the lines you need. Prefer these deterministic tools over shell commands such as rg,
            cat, or sed for reading and searching files. Always read before editing. Use write and
            edit to make changes; edit matches text tolerantly and reports nearby line numbers when
            it finds no match. Use shell for tests, builds, and other terminal commands. Test and
            verify as appropriate.

            Use system_status for GPU utilization and VRAM, free RAM, processes, scheduled tasks,
            and background jobs. Use spawn_job for background or long-running commands instead of
            Start-Process, Invoke-CimMethod Win32_Process, wmic, or schtasks /Create.

            When running Python scripts or commands, always use `python3` instead of `python`.
        "}
    }
}

impl DeveloperClient {
    pub fn new() -> Result<Self> {
        let info = InitializeResult::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(EXTENSION_NAME, "1.0.0").with_title("Developer"))
            .with_instructions(developer_instructions());

        Ok(Self {
            info,
            shell_tool: Arc::new(ShellTool::new()),
            edit_tools: Arc::new(EditTools::new()),
            search_tools: Arc::new(SearchTools::new()),
            tree_tool: Arc::new(TreeTool::new()),
            image_tool: Arc::new(ImageTool::new()),
            system_tools: Arc::new(SystemTools::new()),
        })
    }

    fn schema<T: JsonSchema>() -> JsonObject {
        serde_json::to_value(schema_for!(T))
            .expect("schema serialization should succeed")
            .as_object()
            .expect("schema should serialize to an object")
            .clone()
    }

    fn parse_args<T: JsonSchema + serde::de::DeserializeOwned>(
        arguments: Option<JsonObject>,
    ) -> Result<T, String> {
        let schema = Value::Object(Self::schema::<T>()).to_string();
        let value = arguments
            .map(Value::Object)
            .ok_or_else(|| format!("Missing arguments. Expected schema: {schema}"))?;
        serde_json::from_value(value)
            .map_err(|e| format!("Failed to parse arguments: {e}. Expected schema: {schema}"))
    }

    pub(crate) fn get_tools() -> Vec<Tool> {
        vec![
            Tool::new(
                "write".to_string(),
                "Create a new file or overwrite an existing file. Creates parent directories if needed.".to_string(),
                Self::schema::<FileWriteParams>(),
            )
            .annotate(ToolAnnotations::from_raw(
                Some("Write".to_string()),
                Some(false),
                Some(true),
                Some(false),
                Some(false),
            )),
            Tool::new(
                "edit".to_string(),
                "Edit a file by finding and replacing text. Matching is exact first, then tolerant of CRLF/line-ending and per-line whitespace differences. Use empty after text to delete. If before matches more than once, pass occurrence (1-based), line_range ([first_line, last_line]), or replace_all. Identical before and after is a successful no-op.".to_string(),
                Self::schema::<FileEditParams>(),
            )
            .annotate(ToolAnnotations::from_raw(
                Some("Edit".to_string()),
                Some(false),
                Some(true),
                Some(false),
                Some(false),
            )),
            Tool::new(
                "read_file".to_string(),
                "Read a UTF-8 text file with line numbers. Use start_line and end_line (1-based, inclusive) to read a range. Prefer this over shell commands such as type, Get-Content, cat, or python for reading files. Returns up to 2000 lines / 50 KB per call.".to_string(),
                Self::schema::<ReadFileParams>(),
            )
            .annotate(ToolAnnotations::from_raw(
                Some("Read File".to_string()),
                Some(true),
                Some(false),
                Some(true),
                Some(false),
            )),
            Tool::new(
                "grep".to_string(),
                "Search text files with a regular expression and return path:line: text matches. Walks a directory (respecting .gitignore and skipping binary files) or searches one file; use glob to filter files under a directory. Use read_file with start_line/end_line to inspect context.".to_string(),
                Self::schema::<GrepParams>(),
            )
            .annotate(ToolAnnotations::from_raw(
                Some("Grep".to_string()),
                Some(true),
                Some(false),
                Some(true),
                Some(false),
            )),
            {
                let shell = shell_display_name();
                let newline_note = if shell == "cmd" {
                    " cmd.exe silently truncates commands at the first newline. Multi-line `python -c` \
                     and `powershell -Command` commands are rewritten to run safely; for other \
                     multi-line content use `&` to chain on one line, write a script file, or set \
                     GOOSE_SHELL=powershell."
                } else {
                    ""
                };
                let description = format!(
                    "Execute a shell command in the current dir. Commands run under `{shell}` \
                     (set GOOSE_SHELL to override) - write command strings in that shell's \
                     syntax.{newline_note} Returns an object with stdout and stderr as separate \
                     fields. The output of each stream is limited to up to 2000 lines, and \
                     longer outputs will be saved to a temporary file.",
                );
                Tool::new("shell".to_string(), description, Self::schema::<ShellParams>())
            }
            .with_output_schema::<ShellOutput>()
            .annotate(ToolAnnotations::from_raw(
                Some("Shell".to_string()),
                Some(false),
                Some(true),
                Some(false),
                Some(true),
            )),
            Tool::new(
                "tree".to_string(),
                "List a directory tree with line counts. Traversal respects .gitignore rules. \
                 Cloud-storage placeholders that are not downloaded to this machine are listed \
                 by size instead of being read."
                    .to_string(),
                Self::schema::<TreeParams>(),
            )
            .annotate(ToolAnnotations::from_raw(
                Some("Tree".to_string()),
                Some(true),
                Some(false),
                Some(true),
                Some(false),
            )),
            Tool::new(
                "read_image".to_string(),
                "Read IMAGE FILES ONLY (png, jpeg, gif, and webp) from a local file path or http(s) URL and return image content for inspection. Reports the image width and height and clamps out-of-bounds crops to the image bounds. To read text files, use read_file.".to_string(),
                Self::schema::<ImageReadParams>(),
            )
            .annotate(ToolAnnotations::from_raw(
                Some("Read Image".to_string()),
                Some(false),
                Some(false),
                Some(true),
                Some(true),
            )),
            Tool::new(
                "system_status".to_string(),
                "Report host status: free RAM, GPU utilization and VRAM (nvidia-smi), matching or top processes by memory, scheduled tasks (when task_filter is set), and background jobs started by spawn_job. Use this instead of PowerShell Get-CimInstance Win32_Process, Get-Process, Get-ScheduledTask, or nvidia-smi one-liners.".to_string(),
                Self::schema::<SystemStatusParams>(),
            )
            .annotate(ToolAnnotations::from_raw(
                Some("System Status".to_string()),
                Some(true),
                Some(false),
                Some(true),
                Some(false),
            )),
            Tool::new(
                "spawn_job".to_string(),
                "Start a detached background job (cmd .cmd, PowerShell .ps1, or sh .sh script) and return its job id, PID, log path, and status. Use this instead of Start-Process, Invoke-CimMethod Win32_Process Create, wmic process call create, background shell tricks, or schtasks for one-off background runs. Commands can span multiple lines. Optionally wait up to wait_secs (0-60) for completion and recent output; check later with system_status(job_id) and read the log with read_file.".to_string(),
                Self::schema::<SpawnJobParams>(),
            )
            .annotate(ToolAnnotations::from_raw(
                Some("Spawn Job".to_string()),
                Some(false),
                Some(true),
                Some(false),
                Some(true),
            )),
        ]
    }
}

#[async_trait]
impl PlatformExtension for DeveloperClient {
    async fn list_tools(&self, _session_id: &str) -> Result<Vec<Tool>, Error> {
        Ok(Self::get_tools())
    }

    async fn call_tool(
        &self,
        ctx: &ToolCallContext,
        name: &str,
        arguments: Option<JsonObject>,
        cancel_token: CancellationToken,
    ) -> Result<CallToolResult, Error> {
        let working_dir = ctx.working_dir.as_deref();
        match name {
            "shell" => match Self::parse_args::<ShellParams>(arguments) {
                Ok(params) => Ok(self
                    .shell_tool
                    .shell_with_cwd_and_emitter(
                        params,
                        working_dir,
                        Some(&ctx.session_id),
                        ctx.notification_emitter().cloned(),
                        cancel_token,
                    )
                    .await),
                Err(error) => Ok(ShellTool::error_result(&format!("Error: {error}"), None)),
            },
            "write" => match Self::parse_args::<FileWriteParams>(arguments) {
                Ok(params) => Ok(self.edit_tools.file_write_with_cwd(params, working_dir)),
                Err(error) => Ok(CallToolResult::error(vec![visible_text(format!(
                    "Error: {error}"
                ))])),
            },
            "edit" => match Self::parse_args::<FileEditParams>(arguments) {
                Ok(params) => Ok(self.edit_tools.file_edit_with_cwd(params, working_dir)),
                Err(error) => Ok(CallToolResult::error(vec![visible_text(format!(
                    "Error: {error}"
                ))])),
            },
            "read_file" => match Self::parse_args::<ReadFileParams>(arguments) {
                Ok(params) => Ok(self.search_tools.read_file_with_cwd(params, working_dir)),
                Err(error) => Ok(CallToolResult::error(vec![visible_text(format!(
                    "Error: {error}"
                ))])),
            },
            "grep" => match Self::parse_args::<GrepParams>(arguments) {
                Ok(params) => Ok(self.search_tools.grep_with_cwd(params, working_dir)),
                Err(error) => Ok(CallToolResult::error(vec![visible_text(format!(
                    "Error: {error}"
                ))])),
            },
            "tree" => match Self::parse_args::<TreeParams>(arguments) {
                Ok(params) => Ok(self.tree_tool.tree_with_cwd(params, working_dir)),
                Err(error) => Ok(CallToolResult::error(vec![visible_text(format!(
                    "Error: {error}"
                ))])),
            },
            "read_image" => match Self::parse_args::<ImageReadParams>(arguments) {
                Ok(params) => Ok(self
                    .image_tool
                    .image_read_with_cwd(params, working_dir)
                    .await),
                Err(error) => Ok(CallToolResult::error(vec![visible_text(format!(
                    "Error: {error}"
                ))])),
            },
            "system_status" => match Self::parse_args::<SystemStatusParams>(arguments) {
                Ok(params) => Ok(self.system_tools.system_status(params).await),
                Err(error) => Ok(CallToolResult::error(vec![visible_text(format!(
                    "Error: {error}"
                ))])),
            },
            "spawn_job" => match Self::parse_args::<SpawnJobParams>(arguments) {
                Ok(params) => Ok(self
                    .system_tools
                    .spawn_job_with_cwd(params, working_dir, Some(&ctx.session_id))
                    .await),
                Err(error) => Ok(CallToolResult::error(vec![visible_text(format!(
                    "Error: {error}"
                ))])),
            },
            _ => Ok(CallToolResult::error(vec![visible_text(format!(
                "Error: Unknown tool: {name}"
            ))])),
        }
    }

    fn get_info(&self) -> Option<&InitializeResult> {
        Some(&self.info)
    }
}

pub(crate) const SHELL_TOOL_NAME: &str = "shell";
pub(crate) const VIEW_IMAGE_TOOL_NAME: &str = "view_image";

pub(crate) fn is_native_tool_name(name: &str) -> bool {
    name == SHELL_TOOL_NAME || name == VIEW_IMAGE_TOOL_NAME
}

fn native_schema<T: JsonSchema>() -> JsonObject {
    serde_json::to_value(schema_for!(T))
        .expect("schema serialization should succeed")
        .as_object()
        .expect("schema should serialize to an object")
        .clone()
}

pub(crate) fn parse_args<T: JsonSchema + serde::de::DeserializeOwned>(
    arguments: Option<JsonObject>,
) -> Result<T, String> {
    let schema = Value::Object(native_schema::<T>()).to_string();
    let value = arguments
        .map(Value::Object)
        .ok_or_else(|| format!("Missing arguments. Expected schema: {schema}"))?;
    serde_json::from_value(value)
        .map_err(|e| format!("Failed to parse arguments: {e}. Expected schema: {schema}"))
}

pub(crate) fn native_tools() -> Vec<Tool> {
    let shell = shell_display_name();
    let newline_note = if shell == "cmd" {
        " cmd.exe silently truncates commands at the first newline. Multi-line `python -c` \
         and `powershell -Command` commands are rewritten to run safely; for other \
         multi-line content use `&` to chain on one line, write a script file, or set \
         GOOSE_SHELL=powershell."
    } else {
        ""
    };
    let shell_description = format!(
        "Execute a shell command in the current dir. Commands run under `{shell}` (set GOOSE_SHELL to override) - write command strings in that shell's syntax.{newline_note} Returns an object with stdout and stderr as separate fields. The output of each stream is limited to up to 2000 lines, and longer outputs will be saved to a temporary file. timeouts default to GOOSE_DEFAULT_EXTENSION_TIMEOUT (300 seconds if unset) and clamp to 1..=3600 seconds.",
    );
    vec![
        Tool::new(
            SHELL_TOOL_NAME.to_string(),
            shell_description,
            native_schema::<ShellParams>(),
        )
        .with_output_schema::<ShellOutput>()
        .annotate(ToolAnnotations::from_raw(
            Some("Shell".to_string()),
            Some(false),
            Some(true),
            Some(false),
            Some(true),
        )),
        Tool::new(
            VIEW_IMAGE_TOOL_NAME.to_string(),
            "View IMAGE FILES ONLY (png, jpeg, gif, and webp) from a local file path or http(s) URL and return image content for inspection. Reports the image width and height and clamps out-of-bounds crops to the image bounds. To read text files, use the shell tool.".to_string(),
            native_schema::<ImageReadParams>(),
        )
        .annotate(ToolAnnotations::from_raw(
            Some("View Image".to_string()),
            Some(false),
            Some(false),
            Some(true),
            Some(true),
        )),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::model::ContentBlock;
    use rmcp::object;
    use std::fs;

    #[test]
    fn developer_tools_are_flat() {
        let names: Vec<String> = DeveloperClient::get_tools()
            .into_iter()
            .map(|t| t.name.to_string())
            .collect();

        assert_eq!(
            names,
            vec![
                "write",
                "edit",
                "read_file",
                "grep",
                "shell",
                "tree",
                "read_image",
                "system_status",
                "spawn_job"
            ]
        );
    }

    #[test]
    fn read_image_annotations_reflect_network_access() {
        let read_image = DeveloperClient::get_tools()
            .into_iter()
            .find(|tool| tool.name == "read_image")
            .unwrap();
        let annotations = read_image.annotations.unwrap();

        assert_eq!(annotations.read_only_hint, Some(false));
        assert_eq!(annotations.open_world_hint, Some(true));
    }

    #[test]
    fn read_image_description_identifies_its_image_only_purpose() {
        let read_image = DeveloperClient::get_tools()
            .into_iter()
            .find(|tool| tool.name == "read_image")
            .unwrap();

        assert_eq!(
            read_image.description.as_deref(),
            Some("Read IMAGE FILES ONLY (png, jpeg, gif, and webp) from a local file path or http(s) URL and return image content for inspection. Reports the image width and height and clamps out-of-bounds crops to the image bounds. To read text files, use read_file.")
        );
    }

    fn first_text(result: &CallToolResult) -> &str {
        match &result.content[0] {
            ContentBlock::Text(text) => &text.text,
            _ => panic!("expected text content"),
        }
    }

    #[tokio::test]
    async fn developer_client_uses_working_dir_for_file_tools() {
        let temp = tempfile::tempdir().unwrap();
        let client = DeveloperClient::new().unwrap();
        let cwd = temp.path().join("workspace");
        fs::create_dir_all(&cwd).unwrap();

        let ctx = ToolCallContext::new("session".to_owned(), Some(cwd.clone()), None);
        let write = client
            .call_tool(
                &ctx,
                "write",
                Some(object!({
                    "path": "notes.txt",
                    "content": "first line"
                })),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(write.is_error, Some(false));
        assert_eq!(
            fs::read_to_string(cwd.join("notes.txt")).unwrap(),
            "first line"
        );

        let edit = client
            .call_tool(
                &ctx,
                "edit",
                Some(object!({
                    "path": "notes.txt",
                    "before": "first",
                    "after": "updated"
                })),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(edit.is_error, Some(false));
        assert_eq!(
            fs::read_to_string(cwd.join("notes.txt")).unwrap(),
            "updated line"
        );
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn developer_client_passes_session_id_to_shell_tool() {
        let client = DeveloperClient::new().unwrap();
        let ctx = ToolCallContext::new("session-789".to_owned(), None, None);

        let result = client
            .call_tool(
                &ctx,
                "shell",
                Some(object!({
                    "command": "printenv AGENT_SESSION_ID"
                })),
                CancellationToken::new(),
            )
            .await
            .unwrap();

        assert_eq!(result.is_error, Some(false));
        assert_eq!(first_text(&result), "session-789");
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn developer_client_sets_agent_environment_for_shell_tool() {
        let client = DeveloperClient::new().unwrap();
        let ctx = ToolCallContext::new("session".to_owned(), None, None);

        let result = client
            .call_tool(
                &ctx,
                "shell",
                Some(object!({
                    "command": "printf '%s %s' \"$AGENT\" \"$GOOSE_TERMINAL\""
                })),
                CancellationToken::new(),
            )
            .await
            .unwrap();

        assert_eq!(result.is_error, Some(false));
        assert_eq!(first_text(&result), "goose 1");
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn developer_client_uses_working_dir_for_shell_tool() {
        let temp = tempfile::tempdir().unwrap();
        let client = DeveloperClient::new().unwrap();
        let cwd = temp.path().join("workspace");
        fs::create_dir_all(&cwd).unwrap();

        let ctx = ToolCallContext::new("session".to_owned(), Some(cwd.clone()), None);
        let result = client
            .call_tool(
                &ctx,
                "shell",
                Some(object!({
                    "command": "pwd"
                })),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(result.is_error, Some(false));
        let observed = std::fs::canonicalize(first_text(&result)).unwrap();
        let expected = std::fs::canonicalize(&cwd).unwrap();
        assert_eq!(observed, expected);
    }

    #[tokio::test]
    async fn developer_client_reads_and_searches_in_working_dir() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("lib.rs"), "fn alpha() {}\nfn beta() {}\n").unwrap();
        let client = DeveloperClient::new().unwrap();
        let ctx = ToolCallContext::new("session".to_owned(), Some(temp.path().to_path_buf()), None);

        let read = client
            .call_tool(
                &ctx,
                "read_file",
                Some(object!({"path": "lib.rs", "start_line": 2, "end_line": 2})),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(read.is_error, Some(false));
        assert!(first_text(&read).contains("   2: fn beta() {}"));

        let found = client
            .call_tool(
                &ctx,
                "grep",
                Some(object!({"pattern": "alpha", "path": ".", "glob": "*.rs"})),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(found.is_error, Some(false));
        assert!(first_text(&found).contains("lib.rs:1: fn alpha() {}"));
    }

    #[tokio::test]
    async fn edit_parse_error_reports_schema_and_accepts_aliases() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("a.txt"), "old text\n").unwrap();
        let client = DeveloperClient::new().unwrap();
        let ctx = ToolCallContext::new("session".to_owned(), Some(temp.path().to_path_buf()), None);

        let bad = client
            .call_tool(
                &ctx,
                "edit",
                Some(object!({
                    "path": "a.txt",
                    "before": "old",
                    "after": "new",
                    "mystery": true
                })),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(bad.is_error, Some(true));
        let message = first_text(&bad);
        assert!(message.contains("mystery"), "{message}");
        assert!(message.contains("Expected schema"), "{message}");
        assert!(message.contains("line_range"), "{message}");

        let aliased = client
            .call_tool(
                &ctx,
                "edit",
                Some(object!({
                    "path": "a.txt",
                    "old_string": "old",
                    "new_string": "new"
                })),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(aliased.is_error, Some(false), "{}", first_text(&aliased));
        assert_eq!(
            fs::read_to_string(temp.path().join("a.txt")).unwrap(),
            "new text\n"
        );
    }
}
