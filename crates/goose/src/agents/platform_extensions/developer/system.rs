#[cfg(any(windows, test))]
use std::collections::HashSet;
use std::fs;
#[cfg(windows)]
use std::fs::OpenOptions;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use chrono::{SecondsFormat, Utc};
use rmcp::model::{Annotations, CallToolResult, ContentBlock, TextContent};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::process::Command;
use tokio::time::{sleep, timeout};

use crate::config::paths::Paths;
use crate::subprocess::SubprocessExt;

use super::edit::resolve_path;
use super::shell::{apply_session_environment, configured_shell, shell_basename};

const DEFAULT_PROCESS_LIMIT: usize = 15;
const MAX_PROCESS_LIMIT: usize = 100;
const DEFAULT_JOB_LIMIT: usize = 20;
const MAX_JOB_LIMIT: usize = 100;
const MAX_WAIT_SECS: u64 = 60;
#[cfg(windows)]
const MAX_SCHEDULED_TASKS: usize = 50;
const LOG_TAIL_MAX_BYTES: u64 = 6000;
const LOG_TAIL_MAX_LINES: usize = 30;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(windows)]
const SCHTASKS_TIMEOUT: Duration = Duration::from_secs(10);
const WAIT_POLL_INTERVAL: Duration = Duration::from_millis(100);

fn visible_text(text: impl Into<String>) -> ContentBlock {
    ContentBlock::Text(
        TextContent::new(text).with_annotations(Annotations::default().with_priority(0.0)),
    )
}

fn error_result(message: impl Into<String>) -> CallToolResult {
    CallToolResult::error(vec![visible_text(format!("Error: {}", message.into()))])
}

fn success_result(text: String) -> CallToolResult {
    CallToolResult::success(vec![visible_text(text)])
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SystemStatusParams {
    /// Case-insensitive substring filter for process names, or an exact PID. When omitted, the top processes by memory are listed.
    #[serde(
        default,
        alias = "process",
        alias = "process_name",
        alias = "processes",
        alias = "filter"
    )]
    pub process_filter: Option<String>,
    /// Case-insensitive substring filter for scheduled task names (Windows schtasks). Use "*" to list all tasks. Omit to skip scheduled tasks.
    #[serde(
        default,
        alias = "tasks",
        alias = "task",
        alias = "task_name",
        alias = "scheduled_tasks"
    )]
    pub task_filter: Option<String>,
    /// Include background jobs started by spawn_job (default true).
    #[serde(default)]
    pub include_jobs: Option<bool>,
    /// Show details and the log tail for one job id returned by spawn_job.
    #[serde(default, alias = "job")]
    pub job_id: Option<String>,
    /// Maximum number of recent jobs to list (default 20, max 100).
    #[serde(default, alias = "jobs")]
    pub job_limit: Option<usize>,
    /// Maximum number of processes to list (default 15, max 100).
    #[serde(default, alias = "top", alias = "process_limit")]
    pub top_processes: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SpawnJobParams {
    /// Command to run in the background. It is written to a script file (cmd: .cmd, PowerShell: .ps1, other shells: .sh) and supports multiple lines.
    #[serde(alias = "cmd")]
    pub command: String,
    /// Optional short job name used in the job id and status output.
    #[serde(default, alias = "job_name", alias = "label")]
    pub name: Option<String>,
    /// Working directory for the job. Relative paths resolve against the session working directory.
    #[serde(default, alias = "cwd", alias = "dir")]
    pub working_dir: Option<String>,
    /// Log file path (absolute, or relative to the working directory). Defaults to log.txt inside the job directory. Output is appended.
    #[serde(default, alias = "log", alias = "log_path", alias = "output")]
    pub log_file: Option<String>,
    /// Optional shell override: cmd, powershell, pwsh, or a POSIX shell such as bash or sh. Defaults to the configured shell.
    #[serde(default)]
    pub shell: Option<String>,
    /// Wait up to this many seconds (0-60) for the job to finish. 0 returns immediately. Nonzero exit codes are reported as errors when the job finishes within the wait.
    #[serde(default, alias = "wait", alias = "wait_seconds")]
    pub wait_secs: Option<u64>,
}

pub struct SystemTools {
    jobs_dir: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShellKind {
    Cmd,
    PowerShell,
    Posix,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct JobRecord {
    id: String,
    #[serde(default)]
    name: Option<String>,
    command: String,
    working_dir: String,
    shell: String,
    command_path: String,
    log_path: String,
    pid: u32,
    started_at: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JobState {
    Running,
    Exited(i32),
    Unknown,
}

struct JobListing {
    record: JobRecord,
    dir: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProcessInfo {
    pid: u32,
    ppid: u32,
    name: String,
    memory_bytes: u64,
}

struct MemoryInfo {
    total_bytes: u64,
    available_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct GpuInfo {
    index: String,
    name: String,
    utilization: String,
    memory_used: String,
    memory_total: String,
    temperature: String,
}

#[cfg(any(windows, test))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct ScheduledTask {
    name: String,
    next_run: String,
    status: String,
}

struct CommandOutput {
    exit_code: Option<i32>,
    stdout: String,
    stderr: String,
}

#[derive(Debug)]
struct StartedJob {
    record: JobRecord,
    dir: PathBuf,
}

impl SystemTools {
    pub fn new() -> Self {
        Self {
            jobs_dir: Paths::in_data_dir("developer-jobs"),
        }
    }

    pub async fn system_status(&self, params: SystemStatusParams) -> CallToolResult {
        let mut sections = Vec::new();

        match memory_info() {
            Some(memory) => sections.push(memory_line(&memory)),
            None => sections.push("RAM: unavailable on this platform.".to_string()),
        }

        sections.push(gpu_section().await);
        sections.push(process_section(&params));

        if let Some(filter) = params.task_filter.as_deref() {
            sections.push(scheduled_task_section(filter).await);
        }

        let show_jobs = params.include_jobs.unwrap_or(true) || params.job_id.is_some();
        if show_jobs {
            match &params.job_id {
                Some(job_id) => match find_job(&self.jobs_dir, job_id) {
                    Some(listing) => sections.push(job_detail_section(&listing)),
                    None => {
                        return error_result(format!(
                            "No job found with id '{job_id}'. Jobs are stored in {}.",
                            self.jobs_dir.display()
                        ))
                    }
                },
                None => sections.push(jobs_section(&self.jobs_dir, &params)),
            }
        }

        success_result(sections.join("\n\n"))
    }

    pub async fn spawn_job_with_cwd(
        &self,
        params: SpawnJobParams,
        working_dir: Option<&Path>,
        session_id: Option<&str>,
    ) -> CallToolResult {
        if params.command.trim().is_empty() {
            return error_result("Command cannot be empty.");
        }
        let wait_secs = params.wait_secs.unwrap_or(0);
        if wait_secs > MAX_WAIT_SECS {
            return error_result(format!(
                "wait_secs must be between 0 and {MAX_WAIT_SECS} (got {wait_secs})."
            ));
        }
        let working_dir = match resolve_working_dir(params.working_dir.as_deref(), working_dir) {
            Ok(dir) => dir,
            Err(error) => return error_result(error),
        };
        let (shell, shell_name) = match resolve_shell(params.shell.as_deref()) {
            Ok(value) => value,
            Err(error) => return error_result(error),
        };
        let kind = match classify_shell(&shell_name) {
            Ok(kind) => kind,
            Err(error) => return error_result(error),
        };
        let requested_log_path = requested_log_path(params.log_file.as_deref(), &working_dir);
        if let Some(path) = &requested_log_path {
            if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                if let Err(error) = fs::create_dir_all(parent) {
                    return error_result(format!(
                        "Failed to create log directory {}: {error}",
                        parent.display()
                    ));
                }
            }
        }

        if let Err(error) = fs::create_dir_all(&self.jobs_dir) {
            return error_result(format!(
                "Failed to create jobs directory {}: {error}",
                self.jobs_dir.display()
            ));
        }
        let (id, job_dir) = match create_job_dir(&self.jobs_dir, params.name.as_deref()) {
            Ok(value) => value,
            Err(error) => return error_result(error),
        };
        let log_path = requested_log_path.unwrap_or_else(|| job_dir.join("log.txt"));

        let started = self
            .start_job(
                &id,
                &job_dir,
                params.name.as_deref(),
                &params.command,
                &working_dir,
                &log_path,
                &shell,
                &shell_name,
                kind,
                session_id,
            )
            .await;
        let started = match started {
            Ok(started) => started,
            Err(error) => {
                let _ = fs::remove_dir_all(&job_dir);
                return error_result(error);
            }
        };

        let exit_path = job_dir.join("exit.txt");
        let finished = wait_for_exit(&exit_path, wait_secs)
            .await
            .or_else(|| read_exit_code(&exit_path));
        let running = finished.is_none() && process_is_alive(started.record.pid);
        let is_error =
            matches!(finished, Some(code) if code != 0) || (finished.is_none() && !running);
        let text = format_spawn_result(&started, finished, wait_secs, running);
        if is_error {
            CallToolResult::error(vec![visible_text(text)])
        } else {
            success_result(text)
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn start_job(
        &self,
        id: &str,
        job_dir: &Path,
        name: Option<&str>,
        command: &str,
        working_dir: &Path,
        log_path: &Path,
        shell: &str,
        shell_name: &str,
        kind: ShellKind,
        session_id: Option<&str>,
    ) -> Result<StartedJob, String> {
        let (command_file, wrapper_file) = match kind {
            ShellKind::Cmd => ("command.cmd", "run.cmd"),
            ShellKind::PowerShell => ("command.ps1", "run.cmd"),
            ShellKind::Posix if cfg!(windows) => ("command.sh", "run.cmd"),
            ShellKind::Posix => ("command.sh", "run.sh"),
        };
        let command_path = job_dir.join(command_file);
        let wrapper_path = job_dir.join(wrapper_file);

        write_command_script(&command_path, command, kind)?;
        write_wrapper_script(&wrapper_path, kind)?;

        let pid = launch_job(
            &wrapper_path,
            working_dir,
            log_path,
            shell,
            &command_path,
            job_dir,
            kind,
            session_id,
        )
        .await?;

        let record = JobRecord {
            id: id.to_string(),
            name: name
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string),
            command: command.to_string(),
            working_dir: working_dir.display().to_string(),
            shell: shell_name.to_string(),
            command_path: command_path.display().to_string(),
            log_path: log_path.display().to_string(),
            pid,
            started_at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        };
        write_record(job_dir, &record)?;
        Ok(StartedJob {
            record,
            dir: job_dir.to_path_buf(),
        })
    }
}

impl Default for SystemTools {
    fn default() -> Self {
        Self::new()
    }
}

fn resolve_working_dir(
    requested: Option<&str>,
    session_dir: Option<&Path>,
) -> Result<PathBuf, String> {
    let path = match requested.map(str::trim).filter(|value| !value.is_empty()) {
        Some(value) => resolve_path(value, session_dir),
        None => session_dir
            .map(Path::to_path_buf)
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from(".")),
    };
    let path = if path.is_absolute() {
        path
    } else {
        std::env::current_dir()
            .map_err(|error| format!("Cannot resolve working directory: {error}"))?
            .join(path)
    };
    if !path.exists() {
        return Err(format!(
            "Working directory does not exist: {}",
            path.display()
        ));
    }
    if !path.is_dir() {
        return Err(format!(
            "Working directory is not a directory: {}",
            path.display()
        ));
    }
    Ok(path)
}

fn requested_log_path(requested: Option<&str>, working_dir: &Path) -> Option<PathBuf> {
    let value = requested.map(str::trim).filter(|value| !value.is_empty())?;
    let path = PathBuf::from(value);
    Some(if path.is_absolute() {
        path
    } else {
        working_dir.join(path)
    })
}

fn resolve_shell(requested: Option<&str>) -> Result<(String, String), String> {
    match requested.map(str::trim).filter(|value| !value.is_empty()) {
        Some(value) => Ok((value.to_string(), shell_basename(value))),
        None => Ok(configured_shell()),
    }
}

fn classify_shell(shell_name: &str) -> Result<ShellKind, String> {
    let name = shell_name.to_ascii_lowercase();
    if cfg!(windows) {
        match name.as_str() {
            "cmd" => Ok(ShellKind::Cmd),
            "powershell" | "pwsh" => Ok(ShellKind::PowerShell),
            _ => Ok(ShellKind::Posix),
        }
    } else {
        match name.as_str() {
            "cmd" | "powershell" | "pwsh" => Err(format!(
                "The {name} shell is only supported on Windows. Use a POSIX shell such as bash or sh."
            )),
            _ => Ok(ShellKind::Posix),
        }
    }
}

fn sanitize_job_name(name: &str) -> String {
    let mut slug = String::new();
    let mut previous_dash = false;
    for ch in name.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            previous_dash = false;
        } else if !previous_dash && !slug.is_empty() {
            slug.push('-');
            previous_dash = true;
        }
        if slug.len() >= 32 {
            break;
        }
    }
    slug.trim_matches('-').to_string()
}

fn create_job_dir(jobs_dir: &Path, name: Option<&str>) -> Result<(String, PathBuf), String> {
    let now = Utc::now();
    let mut base = format!(
        "{}-{:03}",
        now.format("%Y%m%d-%H%M%S"),
        now.timestamp_subsec_millis()
    );
    if let Some(name) = name {
        let slug = sanitize_job_name(name);
        if !slug.is_empty() {
            base.push('-');
            base.push_str(&slug);
        }
    }
    for attempt in 1..=1000 {
        let id = if attempt == 1 {
            base.clone()
        } else {
            format!("{base}-{attempt}")
        };
        let dir = jobs_dir.join(&id);
        match fs::create_dir(&dir) {
            Ok(()) => return Ok((id, dir)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(format!(
                    "Failed to create job directory {}: {error}",
                    dir.display()
                ))
            }
        }
    }
    Err("Could not allocate a unique job directory.".to_string())
}

fn normalize_crlf(text: &str) -> String {
    let mut normalized = String::with_capacity(text.len() + 2);
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                normalized.push_str("\r\n");
            }
            '\n' => normalized.push_str("\r\n"),
            other => normalized.push(other),
        }
    }
    if !normalized.ends_with("\r\n") {
        normalized.push_str("\r\n");
    }
    normalized
}

fn normalize_lf(text: &str) -> String {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    if normalized.ends_with('\n') {
        normalized
    } else {
        format!("{normalized}\n")
    }
}

fn write_command_script(path: &Path, command: &str, kind: ShellKind) -> Result<(), String> {
    let content = match kind {
        ShellKind::Cmd => normalize_crlf(command),
        ShellKind::PowerShell => {
            let mut content = String::from("\u{feff}");
            content.push_str(&normalize_lf(command));
            content.push_str(
                "$__goose_job_ok = $?\n\
                 $__goose_job_code = 0\n\
                 if ($null -ne $LASTEXITCODE -and $LASTEXITCODE -ne 0) {\n\
                     $__goose_job_code = $LASTEXITCODE\n\
                 } elseif (-not $__goose_job_ok) {\n\
                     $__goose_job_code = 1\n\
                 }\n\
                 exit $__goose_job_code\n",
            );
            content
        }
        ShellKind::Posix => normalize_lf(command),
    };
    fs::write(path, content)
        .map_err(|error| format!("Failed to write command script {}: {error}", path.display()))
}

fn write_wrapper_script(path: &Path, kind: ShellKind) -> Result<(), String> {
    let content = if cfg!(windows) {
        let invoke = match kind {
            ShellKind::Cmd => "\"%COMSPEC%\" /D /S /C \"\"%GOOSE_JOB_COMMAND%\"\"",
            ShellKind::PowerShell => {
                "\"%GOOSE_JOB_SHELL%\" -NoProfile -NonInteractive -ExecutionPolicy Bypass -File \"%GOOSE_JOB_COMMAND%\""
            }
            ShellKind::Posix => "\"%GOOSE_JOB_SHELL%\" \"%GOOSE_JOB_COMMAND%\"",
        };
        format!(
            "@echo off\r\n\
             {invoke}\r\n\
             set \"_GOOSE_JOB_EXIT=%ERRORLEVEL%\"\r\n\
             > \"%~dp0exit.tmp\" echo %_GOOSE_JOB_EXIT%\r\n\
             move /y \"%~dp0exit.tmp\" \"%~dp0exit.txt\" >nul 2>nul\r\n\
             exit /b %_GOOSE_JOB_EXIT%\r\n"
        )
    } else {
        "#!/bin/sh\n\
         \"$GOOSE_JOB_SHELL\" \"$GOOSE_JOB_COMMAND\"\n\
         __goose_job_exit=$?\n\
         printf '%s\\n' \"$__goose_job_exit\" > \"$GOOSE_JOB_EXIT_TMP\"\n\
         mv -f \"$GOOSE_JOB_EXIT_TMP\" \"$GOOSE_JOB_EXIT\"\n\
         exit \"$__goose_job_exit\"\n"
            .to_string()
    };
    fs::write(path, content)
        .map_err(|error| format!("Failed to write job wrapper {}: {error}", path.display()))
}

#[allow(clippy::too_many_arguments)]
async fn launch_job(
    wrapper_path: &Path,
    working_dir: &Path,
    log_path: &Path,
    shell: &str,
    command_path: &Path,
    job_dir: &Path,
    kind: ShellKind,
    session_id: Option<&str>,
) -> Result<u32, String> {
    #[cfg(not(windows))]
    let _ = kind;

    #[cfg(windows)]
    {
        let log_file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_path)
            .map_err(|error| format!("Failed to open log file {}: {error}", log_path.display()))?;
        let log_err = log_file
            .try_clone()
            .map_err(|error| format!("Failed to clone log handle: {error}"))?;

        let comspec = std::env::var("ComSpec").unwrap_or_else(|_| "cmd.exe".to_string());
        let command_env = if matches!(kind, ShellKind::Posix) {
            PathBuf::from(command_path.display().to_string().replace('\\', "/"))
        } else {
            command_path.to_path_buf()
        };
        let mut command = Command::new(comspec);
        command.args(["/D", "/S", "/C"]);
        let wrapper_arg = escape_for_cmd_command_line(&wrapper_path.display().to_string());
        command.raw_arg(format!("\"\"{wrapper_arg}\"\""));
        command.current_dir(working_dir);
        command.stdin(Stdio::null());
        command.stdout(Stdio::from(log_file));
        command.stderr(Stdio::from(log_err));
        apply_session_environment(&mut command, session_id);
        command.env("GOOSE_JOB_SHELL", shell);
        command.env("GOOSE_JOB_COMMAND", command_env);
        command.env("GOOSE_JOB_DIR", job_dir);
        command.creation_flags(
            winapi::um::winbase::CREATE_NO_WINDOW | winapi::um::winbase::CREATE_NEW_PROCESS_GROUP,
        );
        let child = command
            .spawn()
            .map_err(|error| format!("Failed to start job process: {error}"))?;
        let pid = child
            .id()
            .ok_or_else(|| "Job process exited before its PID could be read.".to_string())?;
        drop(child);
        Ok(pid)
    }

    #[cfg(unix)]
    {
        let exit_path = job_dir.join("exit.txt");
        let exit_tmp_path = job_dir.join("exit.tmp");
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg("/bin/sh \"$GOOSE_JOB_RUN\" >>\"$GOOSE_JOB_LOG\" 2>&1 </dev/null & echo $!")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        command.current_dir(working_dir);
        apply_session_environment(&mut command, session_id);
        command.env("GOOSE_JOB_RUN", wrapper_path);
        command.env("GOOSE_JOB_SHELL", shell);
        command.env("GOOSE_JOB_COMMAND", command_path);
        command.env("GOOSE_JOB_EXIT_TMP", &exit_tmp_path);
        command.env("GOOSE_JOB_EXIT", &exit_path);
        command.env("GOOSE_JOB_LOG", log_path);
        command.env("GOOSE_JOB_DIR", job_dir);
        let output = timeout(Duration::from_secs(5), command.output())
            .await
            .map_err(|_| "Timed out launching the detached job wrapper.".to_string())?
            .map_err(|error| format!("Failed to launch job wrapper: {error}"))?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let pid = stdout
            .lines()
            .rev()
            .find_map(|line| line.trim().parse::<u32>().ok())
            .ok_or_else(|| {
                format!(
                    "Job wrapper did not report a PID (exit code {:?}): {}",
                    output.status.code(),
                    String::from_utf8_lossy(&output.stderr).trim()
                )
            })?;
        Ok(pid)
    }

    #[cfg(not(any(windows, unix)))]
    {
        let _ = (
            wrapper_path,
            working_dir,
            log_path,
            shell,
            command_path,
            job_dir,
            kind,
            session_id,
        );
        Err("spawn_job is not supported on this platform.".to_string())
    }
}

#[cfg(windows)]
fn escape_for_cmd_command_line(path: &str) -> String {
    path.replace('%', "%%")
}

fn write_record(job_dir: &Path, record: &JobRecord) -> Result<(), String> {
    let payload = serde_json::to_string_pretty(record)
        .map_err(|error| format!("Failed to serialize job record: {error}"))?;
    let tmp_path = job_dir.join("record.json.tmp");
    let record_path = job_dir.join("record.json");
    fs::write(&tmp_path, payload)
        .map_err(|error| format!("Failed to write job record {}: {error}", tmp_path.display()))?;
    fs::rename(&tmp_path, &record_path).map_err(|error| {
        format!(
            "Failed to store job record {}: {error}",
            record_path.display()
        )
    })
}

async fn wait_for_exit(exit_path: &Path, wait_secs: u64) -> Option<i32> {
    let deadline = if wait_secs == 0 {
        None
    } else {
        Some(Instant::now() + Duration::from_secs(wait_secs))
    };
    loop {
        if let Some(code) = read_exit_code(exit_path) {
            return Some(code);
        }
        match deadline {
            None => return None,
            Some(deadline) => {
                let now = Instant::now();
                if now >= deadline {
                    return None;
                }
                sleep((deadline - now).min(WAIT_POLL_INTERVAL)).await;
            }
        }
    }
}

fn read_exit_code(exit_path: &Path) -> Option<i32> {
    let text = fs::read_to_string(exit_path).ok()?;
    text.trim().parse::<i32>().ok()
}

fn format_spawn_result(
    started: &StartedJob,
    finished: Option<i32>,
    wait_secs: u64,
    running: bool,
) -> String {
    let record = &started.record;
    let mut lines = vec![format!("Started job {}", record.id)];
    if let Some(name) = &record.name {
        lines.push(format!("  Name: {name}"));
    }
    lines.push(format!("  Command: {}", command_summary(&record.command)));
    lines.push(format!("  Working directory: {}", record.working_dir));
    lines.push(format!("  Shell: {}", record.shell));
    lines.push(format!("  PID: {}", record.pid));
    lines.push(format!("  Log: {}", record.log_path));
    lines.push(format!("  Job directory: {}", started.dir.display()));

    let state = match finished {
        Some(code) => {
            lines.push(format!("  Status: exited with code {code}"));
            JobState::Exited(code)
        }
        None if running => {
            if wait_secs > 0 {
                lines.push(format!(
                    "  Status: running (still running after waiting {wait_secs}s)"
                ));
            } else {
                lines.push("  Status: running".to_string());
            }
            JobState::Running
        }
        None => {
            lines.push("  Status: stopped (no exit code recorded)".to_string());
            JobState::Unknown
        }
    };

    let log_tail = read_log_tail(&record.log_path);
    if log_tail.trim().is_empty() {
        lines.push("  Output: (no output yet)".to_string());
    } else {
        lines.push("  Output:".to_string());
        lines.push(log_tail.trim_end().to_string());
    }
    if matches!(state, JobState::Running) {
        lines.push(format!(
            "  Next: system_status(job_id: \"{}\") or read_file(path: \"{}\")",
            record.id, record.log_path
        ));
    }
    lines.join("\n")
}

fn read_log_tail(log_path: &str) -> String {
    let path = Path::new(log_path);
    let mut file = match fs::File::open(path) {
        Ok(file) => file,
        Err(_) => return String::new(),
    };
    let len = file.metadata().map(|meta| meta.len()).unwrap_or(0);
    if len == 0 {
        return String::new();
    }
    let truncated = len > LOG_TAIL_MAX_BYTES;
    if truncated {
        let _ = file.seek(SeekFrom::End(-(LOG_TAIL_MAX_BYTES as i64)));
    }
    let mut buffer = Vec::new();
    if file.read_to_end(&mut buffer).is_err() {
        return String::new();
    }
    let text = String::from_utf8_lossy(&buffer).into_owned();
    let mut lines: Vec<&str> = text.lines().collect();
    let mut omitted = false;
    if truncated && lines.len() > 1 {
        lines.remove(0);
        omitted = true;
    }
    if lines.len() > LOG_TAIL_MAX_LINES {
        let remove = lines.len() - LOG_TAIL_MAX_LINES;
        lines.drain(0..remove);
        omitted = true;
    }
    let mut out = String::new();
    if omitted {
        out.push_str("[... earlier output omitted ...]\n");
    }
    out.push_str(&lines.join("\n"));
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

fn command_summary(command: &str) -> String {
    let mut lines = command.lines();
    let first = lines.next().unwrap_or("").trim();
    let extra = lines.count();
    let mut summary = if extra > 0 {
        format!("{first} (+{extra} more lines)")
    } else {
        first.to_string()
    };
    if summary.chars().count() > 120 {
        summary = summary.chars().take(117).collect::<String>() + "...";
    }
    summary
}

fn memory_line(memory: &MemoryInfo) -> String {
    let gb = 1024.0 * 1024.0 * 1024.0;
    let used_percent = if memory.total_bytes > 0 {
        100.0 * memory.total_bytes.saturating_sub(memory.available_bytes) as f64
            / memory.total_bytes as f64
    } else {
        0.0
    };
    format!(
        "RAM: {:.1} GB free of {:.1} GB ({used_percent:.0}% used)",
        memory.available_bytes as f64 / gb,
        memory.total_bytes as f64 / gb
    )
}

fn process_section(params: &SystemStatusParams) -> String {
    let processes = match list_processes() {
        Ok(processes) => processes,
        Err(error) => return format!("Processes: unavailable ({error})"),
    };
    let total = processes.len();
    let limit = params
        .top_processes
        .unwrap_or(DEFAULT_PROCESS_LIMIT)
        .clamp(1, MAX_PROCESS_LIMIT);

    let filter = params
        .process_filter
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let (mut matched, header) = match filter {
        Some(needle) => {
            let needle_lower = needle.to_ascii_lowercase();
            let numeric = needle.parse::<u32>().ok();
            let matched: Vec<ProcessInfo> = processes
                .into_iter()
                .filter(|process| {
                    process.name.to_ascii_lowercase().contains(&needle_lower)
                        || numeric == Some(process.pid)
                })
                .collect();
            if matched.is_empty() {
                return format!("Processes: no process matches \"{needle}\" ({total} total).");
            }
            let count = matched.len();
            (
                matched,
                format!("Processes matching \"{needle}\": {count} of {total} total:"),
            )
        }
        None => {
            let header = format!("Processes: top {} of {total} by memory:", limit.min(total));
            (processes, header)
        }
    };
    matched.sort_by(|left, right| {
        right
            .memory_bytes
            .cmp(&left.memory_bytes)
            .then_with(|| left.name.cmp(&right.name))
            .then_with(|| left.pid.cmp(&right.pid))
    });
    let mut lines = vec![header];
    let shown = limit.min(matched.len());
    for process in matched.iter().take(limit) {
        lines.push(format!(
            "  {:>9.1} MB  pid {:>6}  ppid {:>6}  {}",
            process.memory_bytes as f64 / (1024.0 * 1024.0),
            process.pid,
            process.ppid,
            process.name
        ));
    }
    if matched.len() > shown {
        lines.push(format!(
            "  ... {} more process(es) not shown (raise top_processes).",
            matched.len() - shown
        ));
    }
    lines.join("\n")
}

async fn gpu_section() -> String {
    let Some(program) = find_nvidia_smi() else {
        return "GPU: nvidia-smi not found (no NVIDIA GPU telemetry available).".to_string();
    };
    let args = [
        "--query-gpu=index,name,utilization.gpu,memory.used,memory.total,temperature.gpu",
        "--format=csv,noheader,nounits",
    ];
    let output = match run_capture(&program, &args, COMMAND_TIMEOUT).await {
        Ok(output) => output,
        Err(error) => return format!("GPU: nvidia-smi failed: {error}"),
    };
    if output.exit_code != Some(0) {
        let detail = first_non_empty_line(&output.stderr)
            .or_else(|| first_non_empty_line(&output.stdout))
            .unwrap_or_else(|| "no error message".to_string());
        return format!(
            "GPU: nvidia-smi failed (exit code {}): {detail}",
            output
                .exit_code
                .map(|code| code.to_string())
                .unwrap_or_else(|| "unknown".to_string())
        );
    }
    let gpus = parse_nvidia_smi_output(&output.stdout);
    if gpus.is_empty() {
        return "GPU: nvidia-smi reported no GPUs.".to_string();
    }
    let mut lines = vec!["GPU:".to_string()];
    for gpu in gpus {
        let mut line = format!(
            "  GPU {}: {} | utilization {}% | VRAM {}/{} MB",
            gpu.index, gpu.name, gpu.utilization, gpu.memory_used, gpu.memory_total
        );
        if !gpu.temperature.is_empty() {
            line.push_str(&format!(" | {} C", gpu.temperature));
        }
        lines.push(line);
    }
    lines.join("\n")
}

fn find_nvidia_smi() -> Option<PathBuf> {
    if let Ok(path) = which::which("nvidia-smi") {
        return Some(path);
    }
    #[cfg(windows)]
    {
        for candidate in [
            r"C:\Windows\System32\nvidia-smi.exe",
            r"C:\Program Files\NVIDIA Corporation\NVSMI\nvidia-smi.exe",
        ] {
            let path = PathBuf::from(candidate);
            if path.exists() {
                return Some(path);
            }
        }
    }
    #[cfg(unix)]
    {
        for candidate in ["/usr/bin/nvidia-smi", "/usr/local/nvidia/bin/nvidia-smi"] {
            let path = PathBuf::from(candidate);
            if path.exists() {
                return Some(path);
            }
        }
    }
    None
}

fn first_non_empty_line(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(|line| {
            if line.chars().count() > 200 {
                line.chars().take(200).collect::<String>()
            } else {
                line.to_string()
            }
        })
}

async fn scheduled_task_section(filter: &str) -> String {
    #[cfg(windows)]
    {
        let program = windows_schtasks_path();
        let args = ["/Query", "/FO", "CSV", "/NH"];
        let output = match run_capture(&program, &args, SCHTASKS_TIMEOUT).await {
            Ok(output) => output,
            Err(error) => return format!("Scheduled tasks: unavailable ({error})"),
        };
        if output.exit_code != Some(0) {
            let detail = first_non_empty_line(&output.stderr)
                .or_else(|| first_non_empty_line(&output.stdout))
                .unwrap_or_else(|| "no error message".to_string());
            return format!(
                "Scheduled tasks: schtasks failed (exit code {}): {detail}",
                output
                    .exit_code
                    .map(|code| code.to_string())
                    .unwrap_or_else(|| "unknown".to_string())
            );
        }
        let tasks = parse_schtasks_csv(&output.stdout);
        let total = tasks.len();
        let trimmed = filter.trim();
        let filtered = if trimmed.is_empty() || trimmed == "*" {
            tasks
        } else {
            let needle = trimmed.to_ascii_lowercase();
            tasks
                .into_iter()
                .filter(|task| task.name.to_ascii_lowercase().contains(&needle))
                .collect()
        };
        if filtered.is_empty() {
            if trimmed.is_empty() || trimmed == "*" {
                return "Scheduled tasks: none reported by schtasks.".to_string();
            }
            return format!("Scheduled tasks: no task names match \"{trimmed}\" ({total} total).");
        }
        let header = if trimmed.is_empty() || trimmed == "*" {
            format!(
                "Scheduled tasks ({} of {total}):",
                filtered.len().min(MAX_SCHEDULED_TASKS)
            )
        } else {
            format!(
                "Scheduled tasks matching \"{trimmed}\" ({} of {total}):",
                filtered.len().min(MAX_SCHEDULED_TASKS)
            )
        };
        let mut lines = vec![header];
        for task in filtered.iter().take(MAX_SCHEDULED_TASKS) {
            lines.push(format!(
                "  {} | next: {} | {}",
                task.name, task.next_run, task.status
            ));
        }
        if filtered.len() > MAX_SCHEDULED_TASKS {
            lines.push(format!(
                "  ... {} more task(s) not shown.",
                filtered.len() - MAX_SCHEDULED_TASKS
            ));
        }
        lines.join("\n")
    }

    #[cfg(not(windows))]
    {
        let _ = filter;
        "Scheduled tasks: listing is only supported on Windows (schtasks).".to_string()
    }
}

#[cfg(windows)]
fn windows_schtasks_path() -> PathBuf {
    std::env::var_os("SystemRoot")
        .map(|root| PathBuf::from(root).join("System32").join("schtasks.exe"))
        .filter(|path| path.exists())
        .unwrap_or_else(|| PathBuf::from("schtasks"))
}

async fn run_capture(
    program: &Path,
    args: &[&str],
    max_duration: Duration,
) -> Result<CommandOutput, String> {
    let mut command = Command::new(program);
    command.args(args);
    command.stdin(Stdio::null());
    command.stdout(Stdio::piped());
    command.stderr(Stdio::piped());
    command.kill_on_drop(true);
    command.set_no_window();
    let output = timeout(max_duration, command.output())
        .await
        .map_err(|_| format!("timed out after {}s", max_duration.as_secs()))?
        .map_err(|error| error.to_string())?;
    Ok(CommandOutput {
        exit_code: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

fn parse_csv_fields(line: &str) -> Vec<String> {
    let mut fields = Vec::new();
    let mut current = String::new();
    let mut chars = line.chars().peekable();
    let mut in_quotes = false;
    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    current.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                current.push(ch);
            }
        } else if ch == '"' {
            in_quotes = true;
        } else if ch == ',' {
            fields.push(std::mem::take(&mut current));
        } else {
            current.push(ch);
        }
    }
    fields.push(current);
    fields
        .into_iter()
        .map(|field| field.trim().to_string())
        .collect()
}

fn parse_nvidia_smi_output(output: &str) -> Vec<GpuInfo> {
    output
        .lines()
        .filter_map(|line| {
            if line.trim().is_empty() {
                return None;
            }
            let fields = parse_csv_fields(line);
            if fields.len() < 6 {
                return None;
            }
            Some(GpuInfo {
                index: fields[0].clone(),
                name: fields[1].clone(),
                utilization: fields[2].clone(),
                memory_used: fields[3].clone(),
                memory_total: fields[4].clone(),
                temperature: fields[5].clone(),
            })
        })
        .collect()
}

#[cfg(any(windows, test))]
fn parse_schtasks_csv(output: &str) -> Vec<ScheduledTask> {
    let mut seen = HashSet::new();
    let mut tasks = Vec::new();
    for line in output.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let fields = parse_csv_fields(line);
        if fields.len() < 3 {
            continue;
        }
        let task = ScheduledTask {
            name: fields[0].clone(),
            next_run: fields[1].clone(),
            status: fields[2].clone(),
        };
        if seen.insert((
            task.name.clone(),
            task.next_run.clone(),
            task.status.clone(),
        )) {
            tasks.push(task);
        }
    }
    tasks
}

fn load_jobs(jobs_dir: &Path) -> Result<Vec<JobListing>, String> {
    let entries = fs::read_dir(jobs_dir).map_err(|error| {
        format!(
            "Failed to read jobs directory {}: {error}",
            jobs_dir.display()
        )
    })?;
    let mut jobs = Vec::new();
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let record_path = dir.join("record.json");
        let Ok(payload) = fs::read_to_string(&record_path) else {
            continue;
        };
        let Ok(record) = serde_json::from_str::<JobRecord>(&payload) else {
            continue;
        };
        jobs.push(JobListing { record, dir });
    }
    jobs.sort_by(|left, right| {
        right
            .record
            .started_at
            .cmp(&left.record.started_at)
            .then_with(|| right.record.id.cmp(&left.record.id))
    });
    Ok(jobs)
}

fn find_job(jobs_dir: &Path, job_id: &str) -> Option<JobListing> {
    load_jobs(jobs_dir)
        .ok()?
        .into_iter()
        .find(|listing| listing.record.id == job_id)
}

fn job_state(listing: &JobListing) -> JobState {
    let exit_path = listing.dir.join("exit.txt");
    if let Ok(text) = fs::read_to_string(&exit_path) {
        return match text.trim().parse::<i32>() {
            Ok(code) => JobState::Exited(code),
            Err(_) => JobState::Unknown,
        };
    }
    if fs::metadata(&exit_path).is_ok() {
        return JobState::Unknown;
    }
    if process_is_alive(listing.record.pid) {
        JobState::Running
    } else {
        JobState::Unknown
    }
}

fn job_state_long(state: JobState) -> String {
    match state {
        JobState::Running => "running".to_string(),
        JobState::Exited(code) => format!("exited with code {code}"),
        JobState::Unknown => "stopped (no exit code recorded)".to_string(),
    }
}

fn job_state_short(state: JobState) -> String {
    match state {
        JobState::Running => "running".to_string(),
        JobState::Exited(code) => format!("exited {code}"),
        JobState::Unknown => "stopped".to_string(),
    }
}

fn jobs_section(jobs_dir: &Path, params: &SystemStatusParams) -> String {
    let jobs = match load_jobs(jobs_dir) {
        Ok(jobs) => jobs,
        Err(_) => return "Jobs: none".to_string(),
    };
    if jobs.is_empty() {
        return "Jobs: none".to_string();
    }
    let limit = params
        .job_limit
        .unwrap_or(DEFAULT_JOB_LIMIT)
        .clamp(1, MAX_JOB_LIMIT);
    let total = jobs.len();
    let mut lines = vec![format!("Jobs ({total}):")];
    for listing in jobs.iter().take(limit) {
        let state = job_state(listing);
        let record = &listing.record;
        let name = record
            .name
            .as_deref()
            .map(|value| format!(" [{value}]"))
            .unwrap_or_default();
        lines.push(format!(
            "  [{}] {}{name} pid {} started {} log {}",
            job_state_short(state),
            record.id,
            record.pid,
            record.started_at,
            record.log_path
        ));
    }
    if total > limit {
        lines.push(format!(
            "  ... {} more job(s) not shown (raise job_limit or pass job_id).",
            total - limit
        ));
    }
    lines.join("\n")
}

fn job_detail_section(listing: &JobListing) -> String {
    let record = &listing.record;
    let state = job_state(listing);
    let mut lines = vec![format!("Job {}:", record.id)];
    if let Some(name) = &record.name {
        lines.push(format!("  Name: {name}"));
    }
    lines.push(format!("  Status: {}", job_state_long(state)));
    lines.push(format!("  PID: {}", record.pid));
    lines.push(format!("  Started: {}", record.started_at));
    lines.push(format!("  Shell: {}", record.shell));
    lines.push(format!("  Working directory: {}", record.working_dir));
    lines.push("  Command:".to_string());
    for line in record.command.lines() {
        lines.push(format!("    {line}"));
    }
    lines.push(format!("  Script: {}", record.command_path));
    lines.push(format!("  Log: {}", record.log_path));
    lines.push(format!("  Job directory: {}", listing.dir.display()));
    let tail = read_log_tail(&record.log_path);
    if tail.trim().is_empty() {
        lines.push("  Output: (log is empty or not created yet)".to_string());
    } else {
        lines.push("  Output tail:".to_string());
        lines.push(tail.trim_end().to_string());
    }
    lines.join("\n")
}

#[cfg(windows)]
fn windows_process_entries() -> Result<Vec<(u32, u32, String)>, String> {
    use winapi::um::handleapi::{CloseHandle, INVALID_HANDLE_VALUE};
    use winapi::um::tlhelp32::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };

    struct HandleGuard(winapi::um::winnt::HANDLE);

    impl Drop for HandleGuard {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }

    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Err(format!(
            "CreateToolhelp32Snapshot failed: {}",
            io::Error::last_os_error()
        ));
    }
    let _guard = HandleGuard(snapshot);
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
    if unsafe { Process32FirstW(snapshot, &mut entry) } == 0 {
        return Err(format!(
            "Process32FirstW failed: {}",
            io::Error::last_os_error()
        ));
    }
    let mut entries = Vec::new();
    loop {
        let length = entry
            .szExeFile
            .iter()
            .position(|&code| code == 0)
            .unwrap_or(entry.szExeFile.len());
        let name = String::from_utf16_lossy(&entry.szExeFile[..length]);
        entries.push((entry.th32ProcessID, entry.th32ParentProcessID, name));
        if unsafe { Process32NextW(snapshot, &mut entry) } == 0 {
            break;
        }
    }
    Ok(entries)
}

#[cfg(windows)]
fn process_memory_bytes(pid: u32) -> Option<u64> {
    use winapi::um::handleapi::CloseHandle;
    use winapi::um::processthreadsapi::OpenProcess;
    use winapi::um::psapi::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use winapi::um::winnt::{PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_VM_READ};

    if pid == 0 {
        return None;
    }
    let handle =
        unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ, 0, pid) };
    if handle.is_null() {
        return None;
    }
    let mut counters: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
    counters.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    let ok = unsafe { GetProcessMemoryInfo(handle, &mut counters, counters.cb) };
    unsafe {
        CloseHandle(handle);
    }
    if ok != 0 {
        Some(counters.WorkingSetSize as u64)
    } else {
        None
    }
}

#[cfg(windows)]
fn list_processes() -> Result<Vec<ProcessInfo>, String> {
    Ok(windows_process_entries()?
        .into_iter()
        .map(|(pid, ppid, name)| ProcessInfo {
            pid,
            ppid,
            name,
            memory_bytes: process_memory_bytes(pid).unwrap_or(0),
        })
        .collect())
}

#[cfg(windows)]
fn process_is_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    windows_process_entries()
        .map(|entries| entries.iter().any(|(entry_pid, _, _)| *entry_pid == pid))
        .unwrap_or(false)
}

#[cfg(windows)]
fn memory_info() -> Option<MemoryInfo> {
    use winapi::um::sysinfoapi::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

    let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    let ok = unsafe { GlobalMemoryStatusEx(&mut status) };
    if ok == 0 {
        return None;
    }
    Some(MemoryInfo {
        total_bytes: status.ullTotalPhys,
        available_bytes: status.ullAvailPhys,
    })
}

#[cfg(unix)]
fn list_processes() -> Result<Vec<ProcessInfo>, String> {
    let output = std::process::Command::new("ps")
        .args(["-eo", "pid=,ppid=,rss=,comm="])
        .output()
        .map_err(|error| format!("failed to run ps: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "ps exited with {:?}: {}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(parse_ps_output(&String::from_utf8_lossy(&output.stdout)))
}

#[cfg(any(unix, test))]
fn parse_ps_output(output: &str) -> Vec<ProcessInfo> {
    output
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let pid = fields.next()?.parse::<u32>().ok()?;
            let ppid = fields.next()?.parse::<u32>().ok()?;
            let rss_kb = fields.next()?.parse::<u64>().ok()?;
            let name = fields.collect::<Vec<_>>().join(" ");
            if name.is_empty() {
                return None;
            }
            Some(ProcessInfo {
                pid,
                ppid,
                name,
                memory_bytes: rss_kb.saturating_mul(1024),
            })
        })
        .collect()
}

#[cfg(unix)]
fn process_is_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let result = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if result == 0 {
        return true;
    }
    io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(unix)]
fn memory_info() -> Option<MemoryInfo> {
    let text = fs::read_to_string("/proc/meminfo").ok()?;
    let mut total_kb = None;
    let mut available_kb = None;
    let mut free_kb = None;
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let key = parts.next().unwrap_or("");
        let value = parts.next().and_then(|value| value.parse::<u64>().ok());
        match key {
            "MemTotal:" => total_kb = value,
            "MemAvailable:" => available_kb = value,
            "MemFree:" => free_kb = value,
            _ => {}
        }
    }
    let total_kb = total_kb?;
    let available_kb = available_kb.or(free_kb)?;
    Some(MemoryInfo {
        total_bytes: total_kb.saturating_mul(1024),
        available_bytes: available_kb.saturating_mul(1024),
    })
}

#[cfg(not(any(windows, unix)))]
fn list_processes() -> Result<Vec<ProcessInfo>, String> {
    Err("process listing is not supported on this platform".to_string())
}

#[cfg(not(any(windows, unix)))]
fn process_is_alive(_pid: u32) -> bool {
    false
}

#[cfg(not(any(windows, unix)))]
fn memory_info() -> Option<MemoryInfo> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn test_tools() -> (TempDir, SystemTools) {
        let temp = TempDir::new().unwrap();
        let tools = SystemTools {
            jobs_dir: temp.path().join("jobs"),
        };
        (temp, tools)
    }

    fn status_params() -> SystemStatusParams {
        SystemStatusParams {
            process_filter: None,
            task_filter: None,
            include_jobs: Some(false),
            job_id: None,
            job_limit: None,
            top_processes: None,
        }
    }

    fn spawn_params(command: &str, wait_secs: u64) -> SpawnJobParams {
        SpawnJobParams {
            command: command.to_string(),
            name: None,
            working_dir: None,
            log_file: None,
            shell: None,
            wait_secs: Some(wait_secs),
        }
    }

    fn first_text(result: &CallToolResult) -> &str {
        match &result.content[0] {
            ContentBlock::Text(text) => &text.text,
            _ => panic!("expected text content"),
        }
    }

    fn sleep_command(seconds: u32) -> String {
        if cfg!(windows) {
            format!("ping -n {} 127.0.0.1 >nul", seconds + 1)
        } else {
            format!("sleep {seconds}")
        }
    }

    #[tokio::test]
    async fn spawn_job_runs_to_completion_and_reports_output() {
        let (temp, tools) = test_tools();
        let work = temp.path().join("work dir");
        fs::create_dir_all(&work).unwrap();
        let result = tools
            .spawn_job_with_cwd(
                spawn_params("echo hello-spawn-job", 15),
                Some(&work),
                Some("session-1"),
            )
            .await;
        assert_eq!(result.is_error, Some(false), "{}", first_text(&result));
        let text = first_text(&result);
        assert!(text.contains("Started job"), "{text}");
        assert!(text.contains("exited with code 0"), "{text}");
        assert!(text.contains("hello-spawn-job"), "{text}");

        let jobs: Vec<_> = fs::read_dir(&tools.jobs_dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(jobs.len(), 1);
        let job_dir = &jobs[0];
        assert_eq!(
            fs::read_to_string(job_dir.join("exit.txt")).unwrap().trim(),
            "0"
        );
        let record: JobRecord =
            serde_json::from_str(&fs::read_to_string(job_dir.join("record.json")).unwrap())
                .unwrap();
        assert!(record.pid > 0);
        assert!(record.log_path.contains("log.txt"));
        assert!(fs::read_to_string(&record.log_path)
            .unwrap()
            .contains("hello-spawn-job"));
    }

    #[tokio::test]
    async fn spawn_job_reports_nonzero_exit_code() {
        let (temp, tools) = test_tools();
        let result = tools
            .spawn_job_with_cwd(spawn_params("exit 7", 15), Some(temp.path()), None)
            .await;
        assert_eq!(result.is_error, Some(true));
        let text = first_text(&result);
        assert!(text.contains("exited with code 7"), "{text}");
    }

    #[tokio::test]
    async fn spawn_job_reports_running_job_and_system_status_tracks_it() {
        let (temp, tools) = test_tools();
        let command = sleep_command(5);
        let result = tools
            .spawn_job_with_cwd(spawn_params(&command, 0), Some(temp.path()), None)
            .await;
        assert_eq!(result.is_error, Some(false), "{}", first_text(&result));
        let text = first_text(&result);
        assert!(text.contains("Status: running"), "{text}");

        let job_dir = fs::read_dir(&tools.jobs_dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .next()
            .unwrap();
        let record: JobRecord =
            serde_json::from_str(&fs::read_to_string(job_dir.join("record.json")).unwrap())
                .unwrap();

        let mut params = status_params();
        params.include_jobs = Some(true);
        params.job_id = Some(record.id.clone());
        let detail = tools.system_status(params).await;
        assert_eq!(detail.is_error, Some(false), "{}", first_text(&detail));
        let detail_text = first_text(&detail);
        assert!(detail_text.contains(&record.id), "{detail_text}");
        assert!(detail_text.contains("Status: running"), "{detail_text}");
        assert!(
            detail_text.contains("ping") || detail_text.contains("sleep"),
            "{detail_text}"
        );

        let listing = tools
            .system_status(SystemStatusParams {
                include_jobs: Some(true),
                ..status_params()
            })
            .await;
        assert_eq!(listing.is_error, Some(false), "{}", first_text(&listing));
        assert!(
            first_text(&listing).contains("Jobs (1):"),
            "{}",
            first_text(&listing)
        );
        assert!(first_text(&listing).contains(&record.id));
    }

    #[tokio::test]
    async fn spawn_job_honours_names_log_files_and_working_dir() {
        let (temp, tools) = test_tools();
        let work = temp.path().join("project");
        fs::create_dir_all(&work).unwrap();
        let mut params = spawn_params("echo named-job-output", 15);
        params.name = Some("My Test Job!".to_string());
        params.log_file = Some("logs/run.txt".to_string());
        let result = tools.spawn_job_with_cwd(params, Some(&work), None).await;
        assert_eq!(result.is_error, Some(false), "{}", first_text(&result));
        let text = first_text(&result);
        assert!(text.contains("My Test Job!"), "{text}");
        let log_path = work.join("logs").join("run.txt");
        assert!(log_path.exists());
        assert!(fs::read_to_string(&log_path)
            .unwrap()
            .contains("named-job-output"));
    }

    #[tokio::test]
    async fn spawn_job_rejects_bad_inputs() {
        let (temp, tools) = test_tools();
        let empty = tools
            .spawn_job_with_cwd(spawn_params("   ", 0), Some(temp.path()), None)
            .await;
        assert_eq!(empty.is_error, Some(true));
        assert!(first_text(&empty).contains("Command cannot be empty"));

        let too_long = tools
            .spawn_job_with_cwd(
                spawn_params("echo hi", MAX_WAIT_SECS + 1),
                Some(temp.path()),
                None,
            )
            .await;
        assert_eq!(too_long.is_error, Some(true));
        assert!(first_text(&too_long).contains("wait_secs must be between 0 and 60"));

        let mut missing_dir = spawn_params("echo hi", 0);
        missing_dir.working_dir = Some("does-not-exist".to_string());
        let missing = tools
            .spawn_job_with_cwd(missing_dir, Some(temp.path()), None)
            .await;
        assert_eq!(missing.is_error, Some(true));
        assert!(first_text(&missing).contains("Working directory does not exist"));

        if cfg!(not(windows)) {
            let mut unsupported = spawn_params("echo hi", 0);
            unsupported.shell = Some("powershell".to_string());
            let result = tools
                .spawn_job_with_cwd(unsupported, Some(temp.path()), None)
                .await;
            assert_eq!(result.is_error, Some(true));
            assert!(first_text(&result).contains("only supported on Windows"));
        }
    }

    #[tokio::test]
    async fn system_status_reports_ram_gpu_and_processes() {
        let (_temp, tools) = test_tools();
        let pid = std::process::id();
        let params = SystemStatusParams {
            process_filter: Some(pid.to_string()),
            ..status_params()
        };
        let result = tools.system_status(params).await;
        assert_eq!(result.is_error, Some(false), "{}", first_text(&result));
        let text = first_text(&result);
        assert!(text.contains("RAM:"), "{text}");
        assert!(text.contains("GPU:"), "{text}");
        assert!(text.contains("Processes matching"), "{text}");
        assert!(
            text.lines()
                .any(|line| line.contains("pid") && line.contains(&pid.to_string())),
            "{text}"
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn spawn_job_runs_powershell_scripts_and_propagates_native_exit_code() {
        let (temp, tools) = test_tools();
        let mut params = spawn_params("Write-Output 'powershell-spawn-job'\nexit 0", 15);
        params.shell = Some("powershell".to_string());
        let result = tools
            .spawn_job_with_cwd(params, Some(temp.path()), None)
            .await;
        assert_eq!(result.is_error, Some(false), "{}", first_text(&result));
        assert!(
            first_text(&result).contains("powershell-spawn-job"),
            "{}",
            first_text(&result)
        );
        assert!(
            first_text(&result).contains("exited with code 0"),
            "{}",
            first_text(&result)
        );

        let mut failing = spawn_params("Write-Output 'ps-fail'\ncmd /c exit 3", 15);
        failing.shell = Some("powershell".to_string());
        let result = tools
            .spawn_job_with_cwd(failing, Some(temp.path()), None)
            .await;
        assert_eq!(result.is_error, Some(true), "{}", first_text(&result));
        assert!(
            first_text(&result).contains("ps-fail"),
            "{}",
            first_text(&result)
        );
        assert!(
            first_text(&result).contains("exited with code 3"),
            "{}",
            first_text(&result)
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn system_status_queries_scheduled_tasks_when_filtered() {
        let (_temp, tools) = test_tools();
        let result = tools
            .system_status(SystemStatusParams {
                task_filter: Some("Microsoft".to_string()),
                ..status_params()
            })
            .await;
        assert_eq!(result.is_error, Some(false), "{}", first_text(&result));
        let text = first_text(&result);
        assert!(text.contains("Scheduled tasks"), "{text}");
    }

    #[tokio::test]
    async fn system_status_unknown_job_id_is_an_error() {
        let (_temp, tools) = test_tools();
        let result = tools
            .system_status(SystemStatusParams {
                job_id: Some("no-such-job".to_string()),
                ..status_params()
            })
            .await;
        assert_eq!(result.is_error, Some(true));
        assert!(first_text(&result).contains("No job found with id 'no-such-job'"));
    }

    #[test]
    fn sanitize_job_names() {
        assert_eq!(sanitize_job_name("My Test Job!"), "my-test-job");
        assert_eq!(sanitize_job_name("   "), "");
        assert_eq!(sanitize_job_name("a_b/c"), "a-b-c");
        assert!(sanitize_job_name(&"x".repeat(80)).len() <= 32);
    }

    #[test]
    fn parse_schtasks_csv_handles_quotes_commas_and_duplicates() {
        let sample = "\"\\Alpha Task\",\"N/A\",\"Ready\"\n\
                      \"\\Task, with comma\",\"15.12.2026 6:00:00\",\"Running\"\n\
                      \"\\Alpha Task\",\"N/A\",\"Ready\"\n\
                      \"\\Task with \"\"quotes\"\"\",\"N/A\",\"Disabled\"\n";
        let tasks = parse_schtasks_csv(sample);
        assert_eq!(tasks.len(), 3);
        assert_eq!(tasks[0].name, "\\Alpha Task");
        assert_eq!(tasks[1].name, "\\Task, with comma");
        assert_eq!(tasks[2].name, "\\Task with \"quotes\"");
        assert_eq!(tasks[1].next_run, "15.12.2026 6:00:00");
    }

    #[test]
    fn parse_nvidia_smi_output_reads_all_fields() {
        let gpus = parse_nvidia_smi_output(
            "0, NVIDIA GeForce RTX 4070, 90, 11375, 12282, 71\n1, NVIDIA A100, 5, 100, 40960, 42\n",
        );
        assert_eq!(gpus.len(), 2);
        assert_eq!(gpus[0].name, "NVIDIA GeForce RTX 4070");
        assert_eq!(gpus[0].memory_total, "12282");
        assert_eq!(gpus[0].temperature, "71");
        assert_eq!(gpus[1].index, "1");
    }

    #[test]
    fn parse_ps_output_reads_processes() {
        let processes = parse_ps_output("  10   1  2048 bash\n  20  10  1024 python3\n");
        assert_eq!(processes.len(), 2);
        assert_eq!(processes[0].pid, 10);
        assert_eq!(processes[0].ppid, 1);
        assert_eq!(processes[0].name, "bash");
        assert_eq!(processes[1].memory_bytes, 1024 * 1024);
    }

    #[test]
    fn read_log_tail_limits_lines_and_bytes() {
        let temp = TempDir::new().unwrap();
        let log = temp.path().join("big.log");
        let content: String = (1..=100).map(|n| format!("line {n}\n")).collect();
        fs::write(&log, content).unwrap();
        let tail = read_log_tail(log.to_str().unwrap());
        assert!(tail.contains("line 100"));
        assert!(!tail.contains("line 1\n"));
        assert!(tail.contains("earlier output omitted"));

        let tiny = temp.path().join("tiny.log");
        fs::write(&tiny, "only-line\n").unwrap();
        assert_eq!(read_log_tail(tiny.to_str().unwrap()), "only-line\n");
        assert_eq!(
            read_log_tail(temp.path().join("missing.log").to_str().unwrap()),
            ""
        );
    }
}
