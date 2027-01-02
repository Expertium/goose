//! Windows `cmd.exe` command-line preparation and failure hints.
//!
//! `cmd.exe /C` stops at the first newline: it silently runs only the first
//! line. When the command is a multi-line `python -c "..."` or
//! `powershell -Command "..."`, it can be rewritten safely (a temporary Python
//! file, or PowerShell's UTF-16LE `-EncodedCommand`). Anything else is rejected
//! before execution with a message that names the working alternatives.

use std::path::Path;

use base64::Engine;
use tempfile::NamedTempFile;

pub(super) struct PreparedCommand {
    pub command_line: String,
    /// Keeps temporary scripts alive until the command has finished.
    pub _script_files: Vec<NamedTempFile>,
}

/// Prepare a raw command line for the shell named by `shell_name` (the file
/// stem of the executable, lowercase). Trailing newlines are always trimmed.
pub(super) fn prepare_for_shell(
    command_line: &str,
    temp_dir: &Path,
    shell_name: &str,
) -> Result<PreparedCommand, String> {
    let trimmed = command_line.trim_end_matches(['\r', '\n']);
    if shell_name != "cmd" || !trimmed.contains(['\n', '\r']) {
        return Ok(PreparedCommand {
            command_line: trimmed.to_string(),
            _script_files: Vec::new(),
        });
    }

    let (rewritten, files) = rewrite_cmd_multiline(trimmed, temp_dir)?;
    if rewritten.contains(['\n', '\r']) {
        return Err(multiline_rejection_message());
    }
    Ok(PreparedCommand {
        command_line: rewritten,
        _script_files: files,
    })
}

fn multiline_rejection_message() -> String {
    "cmd.exe silently truncates commands at the first newline — only the first line executes, \
     with exit code 0. Multi-line `python -c \"...\"` and `powershell -Command \"...\"` commands \
     are rewritten automatically. For other multi-line commands, use `&` to chain commands on \
     one line (e.g. `echo a & echo b`), put the script in a file (e.g. `python script.py`), or \
     set GOOSE_SHELL=powershell."
        .to_string()
}

struct CmdToken {
    value: String,
    raw_start: usize,
    raw_end: usize,
    separator: bool,
}

fn tokenize_cmd_line(line: &str) -> Vec<CmdToken> {
    let chars: Vec<(usize, char)> = line.char_indices().collect();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let (_, ch) = chars[i];
        if ch.is_whitespace() {
            i += 1;
            continue;
        }
        if ch == '&' || ch == '|' {
            let start = chars[i].0;
            let mut end = start;
            while i < chars.len() && matches!(chars[i].1, '&' | '|') {
                end = chars[i].0 + chars[i].1.len_utf8();
                i += 1;
            }
            tokens.push(CmdToken {
                value: String::new(),
                raw_start: start,
                raw_end: end,
                separator: true,
            });
            continue;
        }

        let start = chars[i].0;
        let mut end = start;
        let mut value = String::new();
        let mut in_quotes = false;
        while i < chars.len() {
            let (byte, ch) = chars[i];
            if ch == '"' {
                in_quotes = !in_quotes;
                end = byte + 1;
                i += 1;
                continue;
            }
            if !in_quotes && ch.is_whitespace() {
                break;
            }
            if !in_quotes && matches!(ch, '&' | '|') {
                break;
            }
            if ch == '\\' {
                let mut slash_count = 0;
                while i < chars.len() && chars[i].1 == '\\' {
                    slash_count += 1;
                    i += 1;
                }
                let last_slash_end = chars[i - 1].0 + 1;
                if i < chars.len() && chars[i].1 == '"' {
                    for _ in 0..(slash_count / 2) {
                        value.push('\\');
                    }
                    let quote_byte = chars[i].0;
                    if slash_count % 2 == 1 {
                        value.push('"');
                    } else {
                        in_quotes = !in_quotes;
                    }
                    end = quote_byte + 1;
                    i += 1;
                } else {
                    for _ in 0..slash_count {
                        value.push('\\');
                    }
                    end = last_slash_end;
                }
                continue;
            }
            value.push(ch);
            end = byte + ch.len_utf8();
            i += 1;
        }
        tokens.push(CmdToken {
            value,
            raw_start: start,
            raw_end: end,
            separator: false,
        });
    }
    tokens
}

fn executable_stem(value: &str) -> String {
    let name = value.rsplit(['\\', '/']).next().unwrap_or(value);
    let name = name.to_lowercase();
    name.strip_suffix(".exe").unwrap_or(&name).to_string()
}

fn is_python_shell_command(stem: &str) -> bool {
    stem == "py"
        || stem == "python"
        || stem == "pythonw"
        || stem.starts_with("python2")
        || stem.starts_with("python3")
}

fn is_powershell_command(stem: &str) -> bool {
    stem == "powershell" || stem == "pwsh"
}

fn python_string_literal(text: &str) -> String {
    let mut out = String::from("'");
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out.push('\'');
    out
}

fn write_python_script(temp_dir: &Path, script: &str) -> Result<(NamedTempFile, String), String> {
    let mut file = tempfile::Builder::new()
        .prefix("goose-command-")
        .suffix(".py")
        .tempfile_in(temp_dir)
        .map_err(|error| format!("Failed to create temporary script: {error}"))?;
    std::io::Write::write_all(&mut file, script.as_bytes())
        .map_err(|error| format!("Failed to write temporary script: {error}"))?;
    let path = file
        .path()
        .to_str()
        .ok_or_else(|| "Temporary script path is not valid UTF-8".to_string())?
        .to_string();
    Ok((file, path))
}

fn rewrite_cmd_multiline(
    line: &str,
    temp_dir: &Path,
) -> Result<(String, Vec<NamedTempFile>), String> {
    let tokens = tokenize_cmd_line(line);
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    let mut files: Vec<NamedTempFile> = Vec::new();
    let mut i = 0;
    let mut command_position = true;

    while i < tokens.len() {
        let token = &tokens[i];
        if token.separator {
            command_position = true;
            i += 1;
            continue;
        }
        if !command_position {
            i += 1;
            continue;
        }
        let stem = executable_stem(&token.value);
        if stem == "call" {
            i += 1;
            continue;
        }
        command_position = false;

        if is_python_shell_command(&stem) {
            let mut j = i + 1;
            while j + 1 < tokens.len() && !tokens[j].separator {
                if tokens[j].value == "-c" && !tokens[j + 1].separator {
                    let script_token = &tokens[j + 1];
                    if script_token.value.contains(['\n', '\r']) {
                        let (file, path) = write_python_script(temp_dir, &script_token.value)?;
                        let literal = python_string_literal(&path);
                        let code = format!(
                            "exec(compile(open({literal}, encoding='utf-8').read(), {literal}, 'exec'))"
                        );
                        let replacement = format!("\"{}\"", code.replace('"', "\\\""));
                        edits.push((script_token.raw_start, script_token.raw_end, replacement));
                        files.push(file);
                    }
                    break;
                }
                j += 1;
            }
        } else if is_powershell_command(&stem) {
            let mut j = i + 1;
            while j + 1 < tokens.len() && !tokens[j].separator {
                let flag = tokens[j].value.to_ascii_lowercase();
                if flag == "-command" || flag == "-c" {
                    let script_token = &tokens[j + 1];
                    let is_last_in_command = j + 2 >= tokens.len() || tokens[j + 2].separator;
                    if script_token.value.contains(['\n', '\r']) && is_last_in_command {
                        let utf16le: Vec<u8> = script_token
                            .value
                            .encode_utf16()
                            .flat_map(u16::to_le_bytes)
                            .collect();
                        let encoded = base64::prelude::BASE64_STANDARD.encode(utf16le);
                        edits.push((
                            tokens[j].raw_start,
                            tokens[j].raw_end,
                            "-EncodedCommand".to_string(),
                        ));
                        edits.push((script_token.raw_start, script_token.raw_end, encoded));
                    }
                    break;
                }
                j += 1;
            }
        }
        i += 1;
    }

    let mut rewritten = line.to_string();
    edits.sort_by_key(|(start, _, _)| *start);
    for (start, end, replacement) in edits.into_iter().rev() {
        if start <= end && end <= rewritten.len() {
            rewritten.replace_range(start..end, &replacement);
        }
    }
    Ok((rewritten, files))
}

const POWERSHELL_VERBS: &[&str] = &[
    "add",
    "clear",
    "copy",
    "convertfrom",
    "convertto",
    "disable",
    "enable",
    "expand",
    "export",
    "foreach",
    "format",
    "get",
    "import",
    "invoke",
    "join",
    "measure",
    "move",
    "new",
    "out",
    "register",
    "remove",
    "rename",
    "restart",
    "resume",
    "select",
    "set",
    "sort",
    "split",
    "start",
    "stop",
    "test",
    "unregister",
    "update",
    "wait",
    "where",
    "write",
];

fn posix_tool_hint(name: &str) -> Option<&'static str> {
    match name {
        "cat" => Some("use the read_file tool, or `type` in cmd.exe"),
        "head" | "tail" => Some("use the read_file tool with start_line and end_line"),
        "grep" | "egrep" | "fgrep" | "rg" => Some("use the grep tool (or `findstr` in cmd.exe)"),
        "sed" | "awk" | "jq" | "cut" | "tr" | "uniq" | "xargs" => {
            Some("use a Python script or PowerShell for text processing")
        }
        "ls" => Some("use `dir` or the tree tool"),
        "find" => Some("use the tree tool, the grep tool, or `dir /s /b`"),
        "wc" => Some("use a Python script or PowerShell"),
        "which" => Some("use `where`"),
        "pwd" => Some("use `cd`"),
        "touch" => Some("use the write tool or `type nul > file`"),
        "rm" => Some("use `del` or `rmdir`"),
        "cp" => Some("use `copy` or `xcopy`"),
        "mv" => Some("use `move`"),
        "ps" => Some("use the system_status tool or `tasklist`"),
        "kill" => Some("use `taskkill /PID <pid> /F`"),
        "diff" => Some("use `fc` or Python"),
        "stat" => Some("use `dir`"),
        _ => None,
    }
}

fn extract_unrecognized_command(line: &str) -> Option<String> {
    let lower = line.to_ascii_lowercase();
    let marker = "is not recognized as an internal or external command";
    let marker_start = lower.find(marker)?;
    let before = line.get(..marker_start).unwrap_or("");
    let close_quote = before.rfind('\'')?;
    let open_quote = before.get(..close_quote).unwrap_or("").rfind('\'')?;
    let name = before.get(open_quote + 1..close_quote).unwrap_or("").trim();
    (!name.is_empty()).then(|| name.to_string())
}

/// Returns a suggestion appended to a failed cmd.exe result when it reports an
/// unrecognized command (a PowerShell cmdlet or a POSIX utility typed into cmd).
pub(super) fn missing_command_hint(shell_name: &str, stdout: &str, stderr: &str) -> Option<String> {
    if shell_name != "cmd" {
        return None;
    }
    let combined = format!("{stdout}\n{stderr}");
    for line in combined.lines() {
        let Some(raw_name) = extract_unrecognized_command(line) else {
            continue;
        };
        let lower = raw_name.to_ascii_lowercase();
        let stem = lower.strip_suffix(".exe").unwrap_or(&lower);
        if let Some(advice) = posix_tool_hint(stem) {
            return Some(format!(
                "`{raw_name}` is a POSIX utility that cmd.exe does not provide. {advice}. \
                 You can also set GOOSE_SHELL=powershell."
            ));
        }
        if let Some((verb, _)) = stem.split_once('-') {
            if POWERSHELL_VERBS.contains(&verb) {
                return Some(format!(
                    "`{raw_name}` is a PowerShell command, not a cmd.exe command. Run it as \
                     `powershell -NoProfile -Command \"...\"`, use the system_status, read_file, \
                     grep, or tree tools when they cover the task, or set GOOSE_SHELL=powershell."
                ));
            }
        }
        return Some(format!(
            "`{raw_name}` was not found as a cmd.exe builtin or executable on PATH. \
             Check the name/spelling, or use PowerShell with GOOSE_SHELL=powershell."
        ));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_utf16le_base64(encoded: &str) -> String {
        let bytes = base64::prelude::BASE64_STANDARD
            .decode(encoded)
            .expect("valid base64");
        let units: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .collect();
        String::from_utf16(&units).expect("valid UTF-16LE")
    }

    #[test]
    fn rewrites_multiline_python_c_to_temp_script() {
        let dir = tempfile::tempdir().unwrap();
        let command = "cd /d C:\\work && python -u -c \"print('a')\nprint('b')\" arg1";
        let prepared = prepare_for_shell(command, dir.path(), "cmd").unwrap();

        assert!(!prepared.command_line.contains('\n'));
        assert!(prepared
            .command_line
            .starts_with("cd /d C:\\work && python -u -c "));
        assert!(prepared.command_line.ends_with(" arg1"));
        assert!(prepared.command_line.contains("exec(compile(open("));
        assert_eq!(prepared._script_files.len(), 1);
        let script = std::fs::read_to_string(prepared._script_files[0].path()).unwrap();
        assert_eq!(script, "print('a')\nprint('b')");
    }

    #[test]
    fn python_c_keeps_escaped_quotes_in_script() {
        let dir = tempfile::tempdir().unwrap();
        let command = "python -c \"print(\\\"a\\\")\nprint(\\\"b\\\")\"";
        let prepared = prepare_for_shell(command, dir.path(), "cmd").unwrap();
        let script = std::fs::read_to_string(prepared._script_files[0].path()).unwrap();
        assert_eq!(script, "print(\"a\")\nprint(\"b\")");
        assert!(!prepared.command_line.contains('\n'));
    }

    #[test]
    fn rewrites_multiline_powershell_command_to_encoded_command() {
        let dir = tempfile::tempdir().unwrap();
        let script = "Write-Output 'a'\nWrite-Output 'b'";
        let command = format!("powershell -NoProfile -Command \"{script}\"");
        let prepared = prepare_for_shell(&command, dir.path(), "cmd").unwrap();

        assert!(!prepared.command_line.contains('\n'));
        assert!(prepared
            .command_line
            .starts_with("powershell -NoProfile -EncodedCommand "));
        let encoded = prepared.command_line.split_whitespace().last().unwrap();
        assert_eq!(decode_utf16le_base64(encoded), script);
        assert!(prepared._script_files.is_empty());
    }

    #[test]
    fn rejects_other_multiline_cmd_commands_with_clear_hint() {
        let dir = tempfile::tempdir().unwrap();
        let error = prepare_for_shell("echo a\necho b", dir.path(), "cmd")
            .err()
            .unwrap();
        assert!(error.contains("cmd.exe"));
        assert!(error.contains("python script.py"));
    }

    #[test]
    fn missing_command_hint_covers_only_cmd_unrecognized_commands() {
        let unrecognized = |name: &str| {
            format!(
                "'{name}' is not recognized as an internal or external command, \
                 operable program or batch file."
            )
        };
        let posix =
            missing_command_hint("cmd", "", &unrecognized("cat")).expect("posix utility hint");
        assert!(posix.contains("cat"));
        assert!(posix.contains("POSIX"), "{posix}");
        let powershell =
            missing_command_hint("cmd", "", &unrecognized("Get-ChildItem")).expect("cmdlet hint");
        assert!(powershell.contains("Get-ChildItem"));
        assert!(powershell.contains("PowerShell command"), "{powershell}");
        assert!(!powershell.contains("POSIX"), "{powershell}");
        let unknown =
            missing_command_hint("cmd", "", &unrecognized("frobnicate")).expect("unknown hint");
        assert!(unknown.contains("frobnicate"));
        assert!(unknown.contains("not found"), "{unknown}");
        assert!(!unknown.contains("POSIX"), "{unknown}");
        assert_ne!(posix, powershell);
        assert_ne!(posix, unknown);
        assert_ne!(powershell, unknown);

        assert!(missing_command_hint("bash", "", &unrecognized("cat")).is_none());
        assert!(missing_command_hint("pwsh", "", &unrecognized("cat")).is_none());
        assert!(missing_command_hint("cmd", "", "error: something else").is_none());
    }

    #[test]
    fn trims_trailing_newlines_and_leaves_other_shells_alone() {
        let dir = tempfile::tempdir().unwrap();
        let single = prepare_for_shell("echo hi\r\n", dir.path(), "cmd").unwrap();
        assert_eq!(single.command_line, "echo hi");

        let powershell =
            prepare_for_shell("Write-Output a\nWrite-Output b", dir.path(), "pwsh").unwrap();
        assert_eq!(powershell.command_line, "Write-Output a\nWrite-Output b");
    }
}
