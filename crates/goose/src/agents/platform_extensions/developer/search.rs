use std::fs;
use std::path::Path;

use ignore::overrides::OverrideBuilder;
use ignore::WalkBuilder;
use regex::RegexBuilder;
use rmcp::model::{Annotations, CallToolResult, ContentBlock, TextContent};
use schemars::JsonSchema;
use serde::Deserialize;

use super::edit::resolve_path;

const MAX_READ_LINES: usize = 2000;
const MAX_READ_BYTES: usize = 50_000;
const MAX_READ_LINE_CHARS: usize = 4000;
const MAX_GREP_MATCHES: usize = 200;
const MAX_GREP_BYTES: usize = 40_000;
const MAX_GREP_LINE_CHARS: usize = 1000;
const MAX_GREP_FILE_BYTES: u64 = 10 * 1024 * 1024;
const BINARY_PROBE_BYTES: usize = 8192;

fn visible_text(text: impl Into<String>) -> ContentBlock {
    ContentBlock::Text(
        TextContent::new(text).with_annotations(Annotations::default().with_priority(0.0)),
    )
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReadFileParams {
    /// File path, absolute or relative to the session working directory.
    #[serde(alias = "file_path", alias = "filePath", alias = "file")]
    pub path: String,
    /// First line to show (1-based, inclusive). Defaults to 1.
    #[serde(default, alias = "start", alias = "startLine", alias = "line_start")]
    pub start_line: Option<usize>,
    /// Last line to show (1-based, inclusive). Defaults to the end of the file, bounded by the output limit.
    #[serde(default, alias = "end", alias = "endLine", alias = "line_end")]
    pub end_line: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GrepParams {
    /// Regular expression to search for, matched against one line at a time.
    pub pattern: String,
    /// File or directory to search. Relative paths resolve against the session working directory. Defaults to the working directory.
    #[serde(default, alias = "file_path", alias = "filePath")]
    pub path: Option<String>,
    /// Optional glob filter for files under a directory path, for example "*.rs" or "**/*.ts".
    #[serde(default)]
    pub glob: Option<String>,
    /// Search without regard to letter case. Defaults to false.
    #[serde(default, alias = "ignoreCase")]
    pub ignore_case: bool,
}

pub struct SearchTools;

impl SearchTools {
    pub fn new() -> Self {
        Self
    }

    pub fn read_file_with_cwd(
        &self,
        params: ReadFileParams,
        working_dir: Option<&Path>,
    ) -> CallToolResult {
        match read_file_text(&params, working_dir) {
            Ok(text) => CallToolResult::success(vec![visible_text(text)]),
            Err(error) => CallToolResult::error(vec![visible_text(format!("Error: {error}"))]),
        }
    }

    pub fn grep_with_cwd(&self, params: GrepParams, working_dir: Option<&Path>) -> CallToolResult {
        match grep_text(&params, working_dir) {
            Ok(text) => CallToolResult::success(vec![visible_text(text)]),
            Err(error) => CallToolResult::error(vec![visible_text(format!("Error: {error}"))]),
        }
    }
}

impl Default for SearchTools {
    fn default() -> Self {
        Self::new()
    }
}

fn display_path(path: &Path, working_dir: Option<&Path>) -> String {
    if let Some(base) = working_dir {
        if let Ok(relative) = path.strip_prefix(base) {
            if !relative.as_os_str().is_empty() {
                return relative.display().to_string();
            }
        }
    }
    path.display().to_string()
}

fn truncate_chars(text: &str, max_chars: usize) -> (String, bool) {
    if text.chars().count() <= max_chars {
        return (text.to_string(), false);
    }
    let kept: String = text.chars().take(max_chars).collect();
    (format!("{kept} ... [line truncated]"), true)
}

fn read_file_text(params: &ReadFileParams, working_dir: Option<&Path>) -> Result<String, String> {
    if params.path.trim().is_empty() {
        return Err("path cannot be empty".to_string());
    }

    let resolved = resolve_path(&params.path, working_dir);
    let display = display_path(&resolved, working_dir);

    if !resolved.exists() {
        return Err(format!(
            "File not found: {display}. Use tree to list files, or grep to search."
        ));
    }

    if resolved.is_dir() {
        return Err(format!(
            "Path is a directory: {display}. Use tree to list its files, or grep with a path and glob."
        ));
    }

    let bytes =
        fs::read(&resolved).map_err(|error| format!("Failed to read {display}: {error}"))?;

    if bytes.iter().take(BINARY_PROBE_BYTES).any(|byte| *byte == 0) {
        return Err(format!(
            "Failed to read {display}: this is a binary file, not a UTF-8 text file. Use read_image for images."
        ));
    }

    let text = String::from_utf8(bytes).map_err(|_| {
        format!(
            "Failed to read {display}: file is not valid UTF-8 text. read_file supports UTF-8 text files only."
        )
    })?;
    let content = text.strip_prefix('\u{feff}').unwrap_or(&text);

    let lines: Vec<&str> = content.lines().collect();
    let total = lines.len();

    if total == 0 {
        return Ok(format!("{display} (empty file)"));
    }

    let start = params.start_line.unwrap_or(1);
    if start == 0 {
        return Err("start_line is 1-based; use 1 or greater".to_string());
    }
    if params.end_line == Some(0) {
        return Err("end_line is 1-based; use 1 or greater".to_string());
    }
    if let Some(end) = params.end_line {
        if end < start {
            return Err(format!(
                "end_line ({end}) must be greater than or equal to start_line ({start})"
            ));
        }
    }
    let requested_end = params.end_line.unwrap_or(total.max(start));

    if start > total {
        return Ok(format!(
            "{display} ({total} lines)\nNo lines in the requested range: start_line {start} is past the last line. Use start_line between 1 and {total}."
        ));
    }

    let range_end = requested_end.min(total);
    let range_len = range_end - start + 1;
    let line_limit_end = start + MAX_READ_LINES - 1;
    let capped_end = range_end.min(line_limit_end);
    let width = (total.to_string().len() + 2).max(4);

    let mut output = format!("{display} ({total} lines)\n");
    let mut last_shown = start - 1;
    let mut output_bytes = output.len();
    let mut lines_truncated = false;
    let mut stopped_by_bytes = false;

    for line_number in start..=capped_end {
        let (text, truncated) = truncate_chars(lines[line_number - 1], MAX_READ_LINE_CHARS);
        let formatted = format!("{:>width$}: {}\n", line_number, text);
        if output_bytes + formatted.len() > MAX_READ_BYTES {
            stopped_by_bytes = true;
            break;
        }
        lines_truncated |= truncated;
        output.push_str(&formatted);
        output_bytes += formatted.len();
        last_shown = line_number;
    }

    if last_shown < start {
        output.push_str("(No lines fit in the output limit.)");
        return Ok(output);
    }

    let requested_truncated = capped_end < range_end;
    let output_truncated = last_shown < range_end;
    if output_truncated {
        let reason = if stopped_by_bytes {
            "output byte limit"
        } else if requested_truncated && range_len > MAX_READ_LINES {
            "line limit"
        } else {
            "output limit"
        };
        output.push_str(&format!(
            "\n(Showing lines {start}-{last_shown} of {total}; stopped at the {reason}. Use start_line={} to read the next page.)",
            last_shown + 1
        ));
    } else if requested_end > total {
        output.push_str(&format!(
            "\n(Requested end_line {requested_end} is past the last line; the file has {total} lines.)"
        ));
    }

    if lines_truncated {
        output.push_str(&format!(
            "\n(Some long lines were truncated to {MAX_READ_LINE_CHARS} characters.)"
        ));
    }

    Ok(output)
}

fn grep_text(params: &GrepParams, working_dir: Option<&Path>) -> Result<String, String> {
    if params.pattern.is_empty() {
        return Err("pattern cannot be empty".to_string());
    }

    let regex = RegexBuilder::new(&params.pattern)
        .case_insensitive(params.ignore_case)
        .build()
        .map_err(|error| format!("Invalid regular expression: {error}"))?;

    let root_arg = params.path.as_deref().unwrap_or(".");
    let root = resolve_path(root_arg, working_dir);
    let root_display = display_path(&root, working_dir);

    if !root.exists() {
        return Err(format!(
            "Path does not exist: {root_display}. Use tree to inspect directories."
        ));
    }

    let mut results = Vec::new();
    let mut output_bytes = 0usize;
    let mut searched_files = 0usize;
    let mut skipped_binary = 0usize;
    let mut skipped_large = 0usize;
    let mut truncation_notice: Option<&'static str> = None;

    if root.is_file() {
        searched_files = 1;
        match scan_grep_file(
            &root,
            &root_display,
            &regex,
            &mut results,
            &mut output_bytes,
            &mut skipped_binary,
            &mut skipped_large,
        ) {
            ScanOutcome::Completed => {}
            ScanOutcome::MatchLimit => {
                results.truncate(MAX_GREP_MATCHES);
                truncation_notice = Some("match limit reached");
            }
            ScanOutcome::ByteLimit => truncation_notice = Some("byte limit reached"),
        }
    } else {
        let mut builder = WalkBuilder::new(&root);
        builder
            .git_ignore(true)
            .git_exclude(true)
            .git_global(true)
            .require_git(false)
            .ignore(true)
            .hidden(true);

        if let Some(glob) = params.glob.as_deref().filter(|glob| !glob.is_empty()) {
            let mut overrides = OverrideBuilder::new(&root);
            overrides
                .add(glob)
                .map_err(|error| format!("Invalid glob {glob:?}: {error}"))?;
            let overrides = overrides
                .build()
                .map_err(|error| format!("Invalid glob {glob:?}: {error}"))?;
            builder.overrides(overrides);
        }

        for entry in builder.build().flatten() {
            if truncation_notice.is_some() {
                break;
            }
            let path = entry.path();
            if path == root {
                continue;
            }
            let Some(file_type) = entry.file_type() else {
                continue;
            };
            if !file_type.is_file() {
                continue;
            }
            searched_files += 1;
            let display = display_path(path, working_dir);
            let outcome = scan_grep_file(
                path,
                &display,
                &regex,
                &mut results,
                &mut output_bytes,
                &mut skipped_binary,
                &mut skipped_large,
            );
            match outcome {
                ScanOutcome::Completed => {}
                ScanOutcome::MatchLimit => {
                    // One extra match beyond the cap means output is truncated.
                    results.truncate(MAX_GREP_MATCHES);
                    truncation_notice = Some("match limit reached");
                }
                ScanOutcome::ByteLimit => truncation_notice = Some("byte limit reached"),
            }
        }
    }

    let skipped_note = if skipped_binary > 0 || skipped_large > 0 {
        let mut notes = Vec::new();
        if skipped_binary > 0 {
            notes.push(format!(
                "{skipped_binary} binary or non-UTF-8 files skipped"
            ));
        }
        if skipped_large > 0 {
            notes.push(format!("{skipped_large} files over the size limit skipped"));
        }
        format!(" ({})", notes.join(", "))
    } else {
        String::new()
    };
    let summary = format!("Searched {searched_files} file(s){skipped_note}.");

    if results.is_empty() {
        return Ok(format!(
            "No matches for {:?} in {root_display}. {summary}",
            params.pattern
        ));
    }

    let mut output = results.join("\n");
    if let Some(reason) = truncation_notice {
        output.push_str(&format!(
            "\n\n[{reason}: showing {} matches in {root_display}. Narrow path or glob, or refine the pattern.]",
            results.len()
        ));
    }
    output.push_str(&format!("\n\n{summary}"));
    Ok(output)
}

#[derive(PartialEq, Eq)]
enum ScanOutcome {
    Completed,
    MatchLimit,
    ByteLimit,
}

#[allow(clippy::too_many_arguments)]
fn scan_grep_file(
    path: &Path,
    display: &str,
    regex: &regex::Regex,
    results: &mut Vec<String>,
    output_bytes: &mut usize,
    skipped_binary: &mut usize,
    skipped_large: &mut usize,
) -> ScanOutcome {
    let Ok(metadata) = fs::metadata(path) else {
        return ScanOutcome::Completed;
    };
    if metadata.len() > MAX_GREP_FILE_BYTES {
        *skipped_large += 1;
        return ScanOutcome::Completed;
    }
    let Ok(bytes) = fs::read(path) else {
        return ScanOutcome::Completed;
    };
    if bytes.len() as u64 > MAX_GREP_FILE_BYTES {
        *skipped_large += 1;
        return ScanOutcome::Completed;
    }
    if bytes.iter().take(BINARY_PROBE_BYTES).any(|byte| *byte == 0) {
        *skipped_binary += 1;
        return ScanOutcome::Completed;
    }
    let Ok(content) = String::from_utf8(bytes) else {
        *skipped_binary += 1;
        return ScanOutcome::Completed;
    };

    for (index, line) in content.lines().enumerate() {
        if !regex.is_match(line) {
            continue;
        }
        if results.len() >= MAX_GREP_MATCHES {
            return ScanOutcome::MatchLimit;
        }
        let (preview, _) = truncate_chars(line, MAX_GREP_LINE_CHARS);
        let entry = format!("{display}:{}: {preview}", index + 1);
        let added = entry.len() + 1;
        if *output_bytes + added > MAX_GREP_BYTES {
            return ScanOutcome::ByteLimit;
        }
        *output_bytes += added;
        results.push(entry);
    }

    ScanOutcome::Completed
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn first_text(result: &CallToolResult) -> &str {
        match &result.content[0] {
            ContentBlock::Text(text) => &text.text,
            _ => panic!("expected text content"),
        }
    }

    fn read(dir: &Path, params: ReadFileParams) -> CallToolResult {
        SearchTools::new().read_file_with_cwd(params, Some(dir))
    }

    fn grep(dir: &Path, params: GrepParams) -> CallToolResult {
        SearchTools::new().grep_with_cwd(params, Some(dir))
    }

    fn read_params(path: &str, start: Option<usize>, end: Option<usize>) -> ReadFileParams {
        ReadFileParams {
            path: path.to_string(),
            start_line: start,
            end_line: end,
        }
    }

    fn grep_params(pattern: &str, path: Option<&str>, glob: Option<&str>) -> GrepParams {
        GrepParams {
            pattern: pattern.to_string(),
            path: path.map(str::to_string),
            glob: glob.map(str::to_string),
            ignore_case: false,
        }
    }

    #[test]
    fn read_file_returns_numbered_lines_and_range() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("demo.txt"), "alpha\nbeta\ngamma\ndelta\n").unwrap();

        let result = read(dir.path(), read_params("demo.txt", Some(2), Some(3)));
        assert_eq!(result.is_error, Some(false));
        let text = first_text(&result);
        assert!(text.starts_with("demo.txt (4 lines)"), "{text}");
        assert!(text.contains("   2: beta"), "{text}");
        assert!(text.contains("   3: gamma"), "{text}");
        assert!(!text.contains("alpha"), "{text}");
        assert!(!text.contains("delta"), "{text}");
    }

    #[test]
    fn read_file_strips_crlf_and_bom() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("crlf.txt"), "\u{feff}one\r\ntwo\r\n").unwrap();

        let result = read(dir.path(), read_params("crlf.txt", None, None));
        let text = first_text(&result);
        assert!(text.contains("   1: one\n"), "{text}");
        assert!(text.contains("   2: two\n"), "{text}");
        assert!(!text.contains('\r'));
    }

    #[test]
    fn read_file_default_shows_whole_small_file() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("small.txt"), "a\nb\n").unwrap();

        let text = first_text(&read(dir.path(), read_params("small.txt", None, None))).to_string();
        assert!(text.contains("   1: a"));
        assert!(text.contains("   2: b"));
    }

    #[test]
    fn read_file_rejects_bad_ranges_and_paths_clearly() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("small.txt"), "a\nb\n").unwrap();

        let zero = read(dir.path(), read_params("small.txt", Some(0), None));
        assert_eq!(zero.is_error, Some(true));
        assert!(first_text(&zero).contains("1-based"));

        let reversed = read(dir.path(), read_params("small.txt", Some(3), Some(2)));
        assert_eq!(reversed.is_error, Some(true));
        assert!(first_text(&reversed).contains("greater than or equal"));

        let past = read(dir.path(), read_params("small.txt", Some(10), None));
        assert_eq!(past.is_error, Some(false));
        assert!(first_text(&past).contains("past the last line"));

        let missing = read(dir.path(), read_params("missing.txt", None, None));
        assert_eq!(missing.is_error, Some(true));
        assert!(
            first_text(&missing).contains("File not found")
                || first_text(&missing).contains("Failed to read missing.txt")
        );

        let directory = read(dir.path(), read_params(".", None, None));
        assert_eq!(directory.is_error, Some(true));
        assert!(first_text(&directory).contains("directory"));
    }

    #[test]
    fn read_file_rejects_binary_and_non_utf8_files() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("bin.dat"), b"ab\0cd").unwrap();
        fs::write(dir.path().join("latin.txt"), b"caf\xe9").unwrap();

        let binary = read(dir.path(), read_params("bin.dat", None, None));
        assert_eq!(binary.is_error, Some(true));
        assert!(first_text(&binary).contains("binary file"));

        let latin = read(dir.path(), read_params("latin.txt", None, None));
        assert_eq!(latin.is_error, Some(true));
        assert!(first_text(&latin).contains("UTF-8"));
    }

    #[test]
    fn read_file_pages_by_line_and_byte_limits() {
        let dir = TempDir::new().unwrap();
        let many: String = (1..=2500).map(|i| format!("line {i}\n")).collect();
        fs::write(dir.path().join("many.txt"), many).unwrap();

        let text = first_text(&read(dir.path(), read_params("many.txt", None, None))).to_string();
        assert!(text.contains("  2000: line 2000"), "{text}");
        assert!(!text.contains("line 2001:"));
        assert!(text.contains("Showing lines 1-2000 of 2500"));
        assert!(text.contains("Use start_line=2001"));

        let big_line = format!("{}\n", "x".repeat(5000));
        let big = (1..=100).map(|_| big_line.clone()).collect::<String>();
        fs::write(dir.path().join("big.txt"), big).unwrap();
        let text = first_text(&read(dir.path(), read_params("big.txt", None, None))).to_string();
        assert!(text.contains("output byte limit"), "{text}");
        assert!(text.contains("line truncated"));
    }

    #[test]
    fn grep_reports_matches_with_line_numbers_and_glob() {
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(dir.path().join("src/a.rs"), "fn alpha() {}\nfn beta() {}\n").unwrap();
        fs::write(dir.path().join("src/b.py"), "alpha = 1\n").unwrap();
        fs::write(dir.path().join("ignored.txt"), "alpha\n").unwrap();

        let result = grep(dir.path(), grep_params("alpha", Some("src"), Some("*.rs")));
        assert_eq!(result.is_error, Some(false));
        let text = first_text(&result);
        assert!(
            text.contains("src\\a.rs:1: fn alpha() {}")
                || text.contains("src/a.rs:1: fn alpha() {}"),
            "{text}"
        );
        assert!(!text.contains("b.py"), "{text}");
        assert!(
            text.contains("Searched 1 file(s)") || text.contains("Searched 2 file(s)"),
            "{text}"
        );
    }

    #[test]
    fn grep_respects_gitignore_and_skips_binary() {
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join(".git")).unwrap();
        fs::write(dir.path().join(".gitignore"), "ignored.txt\n").unwrap();
        fs::write(dir.path().join("ignored.txt"), "needle\n").unwrap();
        fs::write(dir.path().join("keep.txt"), "needle\n").unwrap();
        fs::write(dir.path().join("bin.dat"), b"needle\0").unwrap();

        let text = first_text(&grep(dir.path(), grep_params("needle", None, None))).to_string();
        assert!(text.contains("keep.txt:1: needle"), "{text}");
        assert!(!text.contains("ignored.txt:"), "{text}");
        assert!(
            text.contains("1 binary or non-UTF-8 files skipped"),
            "{text}"
        );
    }

    #[test]
    fn grep_supports_single_file_case_insensitive_and_no_matches() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("a.txt"), "Alpha\nbeta\n").unwrap();

        let case_sensitive = grep(dir.path(), grep_params("alpha", Some("a.txt"), None));
        assert!(first_text(&case_sensitive).contains("No matches"));

        let mut params = grep_params("alpha", Some("a.txt"), None);
        params.ignore_case = true;
        let insensitive = grep(dir.path(), params);
        assert_eq!(insensitive.is_error, Some(false));
        assert!(first_text(&insensitive).contains("a.txt:1: Alpha"));
    }

    #[test]
    fn grep_reports_invalid_regex_and_missing_path() {
        let dir = TempDir::new().unwrap();
        let bad = grep(dir.path(), grep_params("(", None, None));
        assert_eq!(bad.is_error, Some(true));
        assert!(first_text(&bad).contains("Invalid regular expression"));

        let missing = grep(dir.path(), grep_params("x", Some("missing_dir"), None));
        assert_eq!(missing.is_error, Some(true));
        assert!(first_text(&missing).contains("Path does not exist"));
    }

    #[test]
    fn grep_truncates_to_match_limit() {
        let dir = TempDir::new().unwrap();
        let content: String = (1..=300).map(|_| "hit\n").collect();
        fs::write(dir.path().join("hits.txt"), content).unwrap();

        let result = grep(dir.path(), grep_params("hit", Some("hits.txt"), None));
        assert_eq!(result.is_error, Some(false));
        let text = first_text(&result);
        assert!(text.contains("hits.txt:200: hit"), "{text}");
        assert!(!text.contains("hits.txt:201:"), "{text}");
        assert!(text.contains("match limit reached"), "{text}");
    }
}
