use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use rmcp::model::{Annotations, CallToolResult, ContentBlock, TextContent};
use schemars::JsonSchema;
use serde::Deserialize;

const NO_MATCH_PREVIEW_LINES: usize = 20;
const MAX_SUGGESTION_LINES: usize = 20;
const MAX_MATCH_CONTEXT_LINES: usize = 8;
const MAX_DISPLAYED_MATCHES: usize = 5;
const MAX_SUGGESTION_LINE_CHARS: usize = 300;
const MATCH_SEARCH_BUDGET: usize = 300_000;

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FileWriteParams {
    #[serde(alias = "file_path", alias = "filePath", alias = "filename")]
    pub path: String,
    pub content: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FileEditParams {
    #[serde(alias = "file_path", alias = "filePath", alias = "filename")]
    pub path: String,
    #[serde(
        alias = "old_string",
        alias = "old_str",
        alias = "old_text",
        alias = "oldText",
        alias = "old",
        alias = "search",
        alias = "find",
        alias = "target"
    )]
    pub before: String,
    #[serde(
        alias = "new_string",
        alias = "new_str",
        alias = "new_text",
        alias = "newText",
        alias = "new",
        alias = "replacement",
        alias = "replace",
        alias = "with"
    )]
    pub after: String,
    /// 1-based index of the occurrence to replace when before matches more than once.
    #[serde(default, alias = "occurrence_index", alias = "index", alias = "nth")]
    pub occurrence: Option<usize>,
    /// Restrict matching to this inclusive 1-based line range, as [first_line, last_line].
    #[serde(default, alias = "line_range", alias = "lines")]
    pub line_range: Option<[usize; 2]>,
    /// Replace every match instead of requiring a unique one.
    #[serde(default, alias = "all")]
    pub replace_all: bool,
}

pub struct EditTools;

fn visible_text(text: impl Into<String>) -> ContentBlock {
    ContentBlock::Text(
        TextContent::new(text).with_annotations(Annotations::default().with_priority(0.0)),
    )
}

impl EditTools {
    pub fn new() -> Self {
        Self
    }

    #[cfg(test)]
    fn file_write(&self, params: FileWriteParams) -> CallToolResult {
        self.file_write_with_cwd(params, None)
    }

    pub fn file_write_with_cwd(
        &self,
        params: FileWriteParams,
        working_dir: Option<&Path>,
    ) -> CallToolResult {
        let path = resolve_path(&params.path, working_dir);

        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() && !parent.exists() {
                if let Err(error) = fs::create_dir_all(parent) {
                    return CallToolResult::error(vec![visible_text(format!(
                        "Failed to create directory {}: {}",
                        parent.display(),
                        error
                    ))]);
                }
            }
        }

        let is_new = !path.exists();

        match fs::write(path, &params.content) {
            Ok(()) => {
                let line_count = params.content.lines().count();
                let action = if is_new { "Created" } else { "Wrote" };
                CallToolResult::success(vec![visible_text(format!(
                    "{} {} ({} lines)",
                    action, params.path, line_count
                ))])
            }
            Err(error) => CallToolResult::error(vec![visible_text(format!(
                "Failed to write {}: {}",
                params.path, error
            ))]),
        }
    }

    #[cfg(test)]
    fn file_edit(&self, params: FileEditParams) -> CallToolResult {
        self.file_edit_with_cwd(params, None)
    }

    pub fn file_edit_with_cwd(
        &self,
        params: FileEditParams,
        working_dir: Option<&Path>,
    ) -> CallToolResult {
        let path = resolve_path(&params.path, working_dir);

        let content = match fs::read_to_string(&path) {
            Ok(content) => content,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return CallToolResult::error(vec![visible_text(format!(
                    "Failed to read {}: {}. Create the file with write first.",
                    params.path, error
                ))]);
            }
            Err(error) => {
                return CallToolResult::error(vec![visible_text(format!(
                    "Failed to read {}: {}",
                    params.path, error
                ))]);
            }
        };

        match apply_edit(&content, &params) {
            Ok(EditOutcome::Unchanged(detail)) => CallToolResult::success(vec![visible_text(
                format!("No change needed for {}: {detail}", params.path),
            )]),
            Ok(EditOutcome::Changed { content, detail }) => match fs::write(&path, &content) {
                Ok(()) => CallToolResult::success(vec![visible_text(format!(
                    "Edited {}: {detail}",
                    params.path
                ))]),
                Err(error) => CallToolResult::error(vec![visible_text(format!(
                    "Failed to write {}: {}",
                    params.path, error
                ))]),
            },
            Err(message) => CallToolResult::error(vec![visible_text(message)]),
        }
    }
}

impl Default for EditTools {
    fn default() -> Self {
        Self::new()
    }
}

enum EditOutcome {
    Unchanged(String),
    Changed { content: String, detail: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MatchTolerance {
    Exact,
    LineEndings,
    TrailingWhitespace,
    Whitespace,
}

impl MatchTolerance {
    fn note(self) -> &'static str {
        match self {
            MatchTolerance::Exact => "",
            MatchTolerance::LineEndings => " (matched ignoring line-ending differences)",
            MatchTolerance::TrailingWhitespace => " (matched ignoring trailing whitespace)",
            MatchTolerance::Whitespace => " (matched ignoring leading and trailing whitespace)",
        }
    }
}

#[derive(Clone, Debug)]
struct MatchSpan {
    start: usize,
    end: usize,
}

struct NormalizedText {
    text: String,
    byte_starts: Vec<usize>,
    orig_spans: Vec<(usize, usize)>,
}

impl NormalizedText {
    fn new() -> Self {
        Self {
            text: String::new(),
            byte_starts: Vec::new(),
            orig_spans: Vec::new(),
        }
    }

    fn push_char(&mut self, ch: char, span: (usize, usize)) {
        self.byte_starts.push(self.text.len());
        self.orig_spans.push(span);
        self.text.push(ch);
    }
}

fn normalize_for_match(input: &str, tolerance: MatchTolerance) -> NormalizedText {
    let mut out = NormalizedText::new();
    let mut cursor = 0;
    while cursor < input.len() {
        let newline_pos = input
            .get(cursor..)
            .and_then(|rest| rest.find('\n'))
            .map(|offset| cursor + offset);
        let (content_end, next_cursor) = match newline_pos {
            Some(newline_pos) => {
                let content_end =
                    if newline_pos > cursor && input.as_bytes()[newline_pos - 1] == b'\r' {
                        newline_pos - 1
                    } else {
                        newline_pos
                    };
                (content_end, newline_pos + 1)
            }
            None => (input.len(), input.len()),
        };
        let line = input.get(cursor..content_end).unwrap_or("");
        let (kept, kept_offset) = match tolerance {
            MatchTolerance::Exact | MatchTolerance::LineEndings => (line, cursor),
            MatchTolerance::TrailingWhitespace => (line.trim_end(), cursor),
            MatchTolerance::Whitespace => {
                let trimmed_start = line.trim_start();
                let leading = line.len() - trimmed_start.len();
                (trimmed_start.trim_end(), cursor + leading)
            }
        };
        for (relative, ch) in kept.char_indices() {
            let start = kept_offset + relative;
            out.push_char(ch, (start, start + ch.len_utf8()));
        }
        if newline_pos.is_some() {
            out.push_char('\n', (content_end, next_cursor));
        }
        cursor = next_cursor;
    }
    out
}

fn map_span(normalized: &NormalizedText, start: usize, end: usize) -> MatchSpan {
    let first = normalized.byte_starts.partition_point(|byte| *byte < start);
    let last_exclusive = normalized.byte_starts.partition_point(|byte| *byte < end);
    let last = last_exclusive
        .saturating_sub(1)
        .max(first)
        .min(normalized.orig_spans.len() - 1);
    MatchSpan {
        start: normalized.orig_spans[first].0,
        end: normalized.orig_spans[last].1,
    }
}

fn expand_match_span(content: &str, span: MatchSpan, tolerance: MatchTolerance) -> MatchSpan {
    if !matches!(
        tolerance,
        MatchTolerance::TrailingWhitespace | MatchTolerance::Whitespace
    ) {
        return span;
    }
    let mut start = span.start;
    let mut end = span.end;

    if tolerance == MatchTolerance::Whitespace && start > 0 {
        let line_start = content
            .get(..start)
            .unwrap_or("")
            .rfind('\n')
            .map(|index| index + 1)
            .unwrap_or(0);
        if start > line_start
            && content
                .get(line_start..start)
                .unwrap_or("")
                .chars()
                .all(char::is_whitespace)
        {
            start = line_start;
        }
    }

    if !content.get(..end).unwrap_or("").ends_with('\n') {
        let line_end = content
            .get(end..)
            .unwrap_or("")
            .find('\n')
            .map(|offset| end + offset)
            .unwrap_or(content.len());
        let tail = content.get(end..line_end).unwrap_or("");
        if !tail.is_empty() && tail.chars().all(char::is_whitespace) {
            end = line_end;
        }
    }

    MatchSpan { start, end }
}

fn find_best_matches(content: &str, before: &str) -> (MatchTolerance, Vec<MatchSpan>) {
    let exact: Vec<MatchSpan> = content
        .match_indices(before)
        .map(|(start, _)| MatchSpan {
            start,
            end: start + before.len(),
        })
        .collect();
    if !exact.is_empty() {
        return (MatchTolerance::Exact, exact);
    }

    for tolerance in [
        MatchTolerance::LineEndings,
        MatchTolerance::TrailingWhitespace,
        MatchTolerance::Whitespace,
    ] {
        let normalized_content = normalize_for_match(content, tolerance);
        let normalized_before = normalize_for_match(before, tolerance);
        if normalized_before.text.is_empty() {
            continue;
        }
        let matches: Vec<MatchSpan> = normalized_content
            .text
            .match_indices(&normalized_before.text)
            .map(|(offset, _)| {
                let mapped = map_span(
                    &normalized_content,
                    offset,
                    offset + normalized_before.text.len(),
                );
                expand_match_span(content, mapped, tolerance)
            })
            .collect();
        if !matches.is_empty() {
            return (tolerance, matches);
        }
    }

    (MatchTolerance::Exact, Vec::new())
}

fn adapt_replacement(after: &str, uses_crlf: bool) -> String {
    if !uses_crlf {
        return after.to_string();
    }
    after.replace("\r\n", "\n").replace('\n', "\r\n")
}

fn apply_edit(content: &str, params: &FileEditParams) -> Result<EditOutcome, String> {
    if params.before.is_empty() {
        return Err(
            "before text cannot be empty; pass the text to replace (use an empty after to delete text)"
                .to_string(),
        );
    }
    if params.occurrence == Some(0) {
        return Err("occurrence is 1-based; use 1 for the first match".to_string());
    }
    if params.replace_all && params.occurrence.is_some() {
        return Err(
            "replace_all cannot be combined with occurrence; use one or the other".to_string(),
        );
    }

    let total_lines = content.lines().count();
    let scoped_range = match params.line_range {
        Some([start, end]) => {
            if start == 0 || end == 0 {
                return Err(format!(
                    "line_range [{start}, {end}] is 1-based; use first_line >= 1"
                ));
            }
            if end < start {
                return Err(format!(
                    "line_range end ({end}) must be greater than or equal to start ({start})"
                ));
            }
            if start > total_lines {
                return Err(format!(
                    "line_range starts at line {start} but the file has {total_lines} line(s)"
                ));
            }
            Some((start, end.min(total_lines)))
        }
        None => None,
    };

    let (tolerance, all_matches) = find_best_matches(content, &params.before);
    if all_matches.is_empty() {
        return Err(no_match_message(content, &params.before, params.line_range));
    }

    let scoped_matches: Vec<MatchSpan> = match scoped_range {
        Some((first, last)) => all_matches
            .iter()
            .filter(|span| {
                match_lines(content, span).0 >= first && match_lines(content, span).1 <= last
            })
            .cloned()
            .collect(),
        None => all_matches.clone(),
    };

    if scoped_matches.is_empty() {
        let lines: Vec<String> = all_matches
            .iter()
            .map(|span| match_lines(content, span).0.to_string())
            .collect();
        let [start, end] = params.line_range.unwrap();
        return Err(format!(
            "No match found within line_range [{start}, {end}]. {} match(es) exist at line(s): {}. Adjust line_range or remove it.",
            all_matches.len(),
            lines.join(", ")
        ));
    }

    let uses_crlf = content.contains("\r\n");
    let replacement = adapt_replacement(&params.after, uses_crlf);

    if params.before == params.after {
        return Ok(EditOutcome::Unchanged(
            "before and after are identical; file left unchanged".to_string(),
        ));
    }

    let selected: Vec<MatchSpan> = if params.replace_all {
        scoped_matches.clone()
    } else if let Some(occurrence) = params.occurrence {
        if occurrence > scoped_matches.len() {
            let lines: Vec<String> = scoped_matches
                .iter()
                .map(|span| match_lines(content, span).0.to_string())
                .collect();
            return Err(format!(
                "occurrence {occurrence} is out of range: found only {} match(es) at line(s): {}",
                scoped_matches.len(),
                lines.join(", ")
            ));
        }
        vec![scoped_matches[occurrence - 1].clone()]
    } else if scoped_matches.len() == 1 {
        scoped_matches.clone()
    } else {
        return Err(multiple_matches_message(
            content,
            &scoped_matches,
            tolerance,
        ));
    };

    let all_already_replaced = selected
        .iter()
        .all(|span| content.get(span.start..span.end).unwrap_or("") == replacement);
    if all_already_replaced {
        let line = match_lines(content, &selected[0]).0;
        return Ok(EditOutcome::Unchanged(format!(
            "the matched text at line {line} already equals after; file left unchanged"
        )));
    }

    let mut new_content = content.to_string();
    for span in selected.iter().rev() {
        new_content.replace_range(span.start..span.end, &replacement);
    }

    let details = if params.replace_all {
        format!(
            "replaced {} match(es) starting at line {}{}",
            selected.len(),
            match_lines(content, &selected[0]).0,
            tolerance.note()
        )
    } else {
        format!(
            "replaced 1 match at line {}{}",
            match_lines(content, &selected[0]).0,
            tolerance.note()
        )
    };
    let new_line_count = new_content.lines().count();
    let line_change = if new_line_count == total_lines {
        format!("{total_lines} lines")
    } else {
        format!("{total_lines} -> {new_line_count} lines")
    };
    Ok(EditOutcome::Changed {
        content: new_content,
        detail: format!("{details} ({line_change})"),
    })
}

pub(super) fn resolve_path(path: &str, working_dir: Option<&Path>) -> PathBuf {
    let path = PathBuf::from(path);
    if path.is_absolute() {
        path
    } else {
        working_dir
            .map(Path::to_path_buf)
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."))
            .join(path)
    }
}

fn count_lines_before(content: &str, byte_pos: usize) -> usize {
    content
        .char_indices()
        .take_while(|(index, _)| *index < byte_pos)
        .filter(|(_, character)| *character == '\n')
        .count()
        + 1
}

fn match_lines(content: &str, span: &MatchSpan) -> (usize, usize) {
    let start_line = count_lines_before(content, span.start);
    let end_line = count_lines_before(content, span.end.saturating_sub(1)).max(start_line);
    (start_line, end_line)
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let kept: String = text.chars().take(max_chars).collect();
    format!("{kept} ... [truncated]")
}

fn numbered_lines(content: &str, first: usize, last: usize, max_lines: usize) -> String {
    let lines: Vec<&str> = content.lines().collect();
    if lines.is_empty() {
        return "(file is empty)".to_string();
    }
    let total = lines.len();
    let first = first.clamp(1, total);
    let last = last.clamp(first, total);
    let width = (total.to_string().len() + 2).max(4);
    let shown_end = last.min(first + max_lines - 1);
    let mut rendered = (first..=shown_end)
        .map(|number| {
            format!(
                "{number:>width$}: {}",
                truncate_chars(lines[number - 1], MAX_SUGGESTION_LINE_CHARS)
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    if shown_end < last {
        rendered.push_str(&format!(
            "\n... ({} more lines; use read_file to inspect)",
            last - shown_end
        ));
    }
    rendered
}

fn char_bigrams(text: &str) -> Vec<(char, char)> {
    let chars: Vec<char> = text.chars().collect();
    chars.windows(2).map(|pair| (pair[0], pair[1])).collect()
}

fn line_similarity(left: &str, right: &str) -> f64 {
    if left == right {
        return 1.0;
    }
    if left.is_empty() || right.is_empty() {
        return 0.0;
    }
    if left.contains(right) || right.contains(left) {
        return 0.8;
    }
    let left_bigrams = char_bigrams(left);
    let right_bigrams = char_bigrams(right);
    if left_bigrams.is_empty() || right_bigrams.is_empty() {
        return 0.0;
    }
    let mut counts: HashMap<(char, char), i32> = HashMap::new();
    for bigram in &left_bigrams {
        *counts.entry(*bigram).or_insert(0) += 1;
    }
    let mut overlap = 0usize;
    for bigram in &right_bigrams {
        if let Some(count) = counts.get_mut(bigram) {
            if *count > 0 {
                *count -= 1;
                overlap += 1;
            }
        }
    }
    2.0 * overlap as f64 / (left_bigrams.len() + right_bigrams.len()) as f64
}

struct SimilarBlock {
    start_line: usize,
    end_line: usize,
    score: f64,
}

fn window_score(search_lines: &[&str], content_lines: &[&str], start: usize) -> f64 {
    search_lines
        .iter()
        .zip(&content_lines[start..start + search_lines.len()])
        .map(|(search_line, content_line)| line_similarity(search_line, content_line))
        .sum::<f64>()
        / search_lines.len() as f64
}

fn find_nearest_block(content: &str, search: &str) -> Option<SimilarBlock> {
    let search_lines: Vec<&str> = search.lines().map(str::trim).collect();
    let search_len = search_lines.iter().rposition(|line| !line.is_empty())? + 1;
    let search_lines = &search_lines[..search_len];
    let content_lines: Vec<&str> = content.lines().map(str::trim).collect();
    if content_lines.is_empty() {
        return None;
    }
    let window_len = search_lines.len().min(content_lines.len());
    let search_lines = &search_lines[..window_len];

    let mut best: Option<SimilarBlock> = None;
    let candidate_starts: Vec<usize> =
        if content_lines.len() * search_lines.len() <= MATCH_SEARCH_BUDGET {
            (0..=content_lines.len() - window_len).collect()
        } else {
            let anchor = search_lines.iter().find(|line| !line.is_empty())?;
            content_lines
                .iter()
                .enumerate()
                .filter_map(|(index, line)| {
                    let related = line.contains(anchor)
                        || anchor.contains(*line)
                        || line_similarity(anchor, line) >= 0.8;
                    let start = index.saturating_sub(window_len / 2);
                    (related && start + window_len <= content_lines.len()).then_some(start)
                })
                .collect()
        };

    for start in candidate_starts {
        let score = window_score(search_lines, &content_lines, start);
        if best.as_ref().is_none_or(|current| score > current.score) {
            best = Some(SimilarBlock {
                start_line: start + 1,
                end_line: start + window_len,
                score,
            });
        }
    }

    best.filter(|block| block.score >= 0.25)
}

fn no_match_message(content: &str, before: &str, line_range: Option<[usize; 2]>) -> String {
    let total = content.lines().count();
    let mut message = String::from("No match found for the specified text");
    if let Some([start, end]) = line_range {
        message.push_str(&format!(" within line_range [{start}, {end}]"));
    }
    message.push_str(&format!(
        " (tried exact, CRLF, trailing-whitespace and whitespace-insensitive matching). File has {total} line(s).\n"
    ));

    if total > 0 && total <= NO_MATCH_PREVIEW_LINES {
        message.push_str(&format!(
            "\nFile preview (lines 1-{total} of {total}):\n```\n{}\n```",
            numbered_lines(content, 1, total, NO_MATCH_PREVIEW_LINES)
        ));
    } else if let Some(block) = find_nearest_block(content, before) {
        let percent = (block.score * 100.0).round() as u32;
        let first = block.start_line.saturating_sub(2).max(1);
        let last = (block.end_line + 2).min(total);
        message.push_str(&format!(
            "\nNearest matching block around line {} ({}% similar):\n```\n{}\n```",
            block.start_line,
            percent,
            numbered_lines(content, first, last, MAX_SUGGESTION_LINES)
        ));
    } else if total > 0 {
        let preview_end = total.min(NO_MATCH_PREVIEW_LINES);
        message.push_str(&format!(
            "\nFile preview (lines 1-{preview_end} of {total}):\n```\n{}\n```",
            numbered_lines(content, 1, preview_end, NO_MATCH_PREVIEW_LINES)
        ));
    }

    message.push_str("\nUse read_file(path, start_line, end_line) to inspect the current file.");
    message
}

fn multiple_matches_message(
    content: &str,
    matches: &[MatchSpan],
    tolerance: MatchTolerance,
) -> String {
    let total = content.lines().count();
    let mut message = format!(
        "Found {} matches{}. Disambiguate with occurrence: <n> (1-based), line_range: [first, last], or replace_all: true.\n",
        matches.len(),
        tolerance.note()
    );
    for (index, span) in matches.iter().take(MAX_DISPLAYED_MATCHES).enumerate() {
        let (start_line, end_line) = match_lines(content, span);
        let first = start_line.saturating_sub(1).max(1);
        let last = (end_line + 1).min(total);
        let location = if start_line == end_line {
            format!("line {start_line}")
        } else {
            format!("lines {start_line}-{end_line}")
        };
        message.push_str(&format!(
            "\nMatch {} ({location}):\n```\n{}\n```",
            index + 1,
            numbered_lines(content, first, last, MAX_MATCH_CONTEXT_LINES)
        ));
    }
    if matches.len() > MAX_DISPLAYED_MATCHES {
        message.push_str(&format!(
            "\n...and {} more",
            matches.len() - MAX_DISPLAYED_MATCHES
        ));
    }
    message
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::model::ContentBlock;
    use std::fs;
    use tempfile::TempDir;

    fn setup() -> TempDir {
        tempfile::tempdir().unwrap()
    }

    fn extract_text(result: &CallToolResult) -> &str {
        match &result.content[0] {
            ContentBlock::Text(text) => &text.text,
            _ => panic!("expected text"),
        }
    }

    fn edit_params(path: &Path, before: &str, after: &str) -> FileEditParams {
        FileEditParams {
            path: path.to_string_lossy().to_string(),
            before: before.to_string(),
            after: after.to_string(),
            occurrence: None,
            line_range: None,
            replace_all: false,
        }
    }

    #[test]
    fn test_file_write_new() {
        let dir = setup();
        let path = dir.path().join("new_file.txt");
        let tools = EditTools::new();

        let result = tools.file_write(FileWriteParams {
            path: path.to_string_lossy().to_string(),
            content: "Hello, world!\nLine 2".to_string(),
        });

        assert!(!result.is_error.unwrap_or(false));
        assert!(path.exists());
        assert_eq!(fs::read_to_string(&path).unwrap(), "Hello, world!\nLine 2");
    }

    #[test]
    fn test_file_write_overwrite() {
        let dir = setup();
        let path = dir.path().join("existing.txt");
        fs::write(&path, "old content").unwrap();
        let tools = EditTools::new();

        let result = tools.file_write(FileWriteParams {
            path: path.to_string_lossy().to_string(),
            content: "new content".to_string(),
        });

        assert!(!result.is_error.unwrap_or(false));
        assert_eq!(fs::read_to_string(&path).unwrap(), "new content");
    }

    #[test]
    fn test_file_write_creates_dirs() {
        let dir = setup();
        let path = dir.path().join("a/b/c/file.txt");
        let tools = EditTools::new();

        let result = tools.file_write(FileWriteParams {
            path: path.to_string_lossy().to_string(),
            content: "nested".to_string(),
        });

        assert!(!result.is_error.unwrap_or(false));
        assert!(path.exists());
    }

    #[test]
    fn test_file_edit_single_match() {
        let dir = setup();
        let path = dir.path().join("edit.txt");
        fs::write(&path, "fn foo() {\n    println!(\"hello\");\n}").unwrap();
        let tools = EditTools::new();

        let result = tools.file_edit(edit_params(
            &path,
            "println!(\"hello\");",
            "println!(\"world\");",
        ));

        assert!(!result.is_error.unwrap_or(false));
        let content = fs::read_to_string(&path).unwrap();
        assert!(content.contains("println!(\"world\");"));
        assert!(!content.contains("println!(\"hello\");"));
    }

    #[test]
    fn test_file_edit_no_match() {
        let dir = setup();
        let path = dir.path().join("edit.txt");
        fs::write(&path, "some content").unwrap();
        let tools = EditTools::new();

        let result = tools.file_edit(edit_params(&path, "nonexistent", "replacement"));

        assert!(result.is_error.unwrap_or(false));
        let text = extract_text(&result);
        assert!(text.contains("No match found"));
        assert!(text.contains("File preview"));
        assert!(text.contains("some content"));
    }

    #[test]
    fn test_file_edit_multiple_matches() {
        let dir = setup();
        let path = dir.path().join("edit.txt");
        fs::write(&path, "foo\nbar\nfoo\nbaz").unwrap();
        let tools = EditTools::new();

        let result = tools.file_edit(edit_params(&path, "foo", "qux"));

        assert!(result.is_error.unwrap_or(false));
        let text = extract_text(&result);
        assert!(text.contains("Found 2 matches"), "{text}");
        assert!(text.contains("occurrence"), "{text}");
        assert!(text.contains("line_range"), "{text}");
        assert!(text.contains("replace_all"), "{text}");
        assert!(text.contains("line 1"), "{text}");
        assert!(text.contains("line 3"), "{text}");
        assert_eq!(fs::read_to_string(&path).unwrap(), "foo\nbar\nfoo\nbaz");
    }

    #[test]
    fn test_file_edit_delete() {
        let dir = setup();
        let path = dir.path().join("edit.txt");
        fs::write(&path, "keep\ndelete me\nkeep").unwrap();
        let tools = EditTools::new();

        let result = tools.file_edit(edit_params(&path, "\ndelete me", ""));

        assert!(!result.is_error.unwrap_or(false));
        assert_eq!(fs::read_to_string(&path).unwrap(), "keep\nkeep");
    }

    #[test]
    fn test_file_write_resolves_relative_paths_from_working_dir() {
        let dir = setup();
        let tools = EditTools::new();

        let result = tools.file_write_with_cwd(
            FileWriteParams {
                path: "relative.txt".to_string(),
                content: "relative write".to_string(),
            },
            Some(dir.path()),
        );

        assert!(!result.is_error.unwrap_or(false));
        assert_eq!(
            fs::read_to_string(dir.path().join("relative.txt")).unwrap(),
            "relative write"
        );
    }

    #[test]
    fn test_file_edit_identical_before_after_is_success() {
        let dir = setup();
        let path = dir.path().join("edit.txt");
        let original = "hello world\n";
        fs::write(&path, original).unwrap();
        let tools = EditTools::new();

        let result = tools.file_edit(edit_params(&path, "hello", "hello"));

        assert_eq!(
            result.is_error,
            Some(false),
            "expected a successful no-op, got: {}",
            extract_text(&result)
        );
        assert!(extract_text(&result).contains("No change needed"));
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn test_file_edit_already_replaced_is_success() {
        let dir = setup();
        let path = dir.path().join("edit.txt");
        fs::write(&path, "new text\n").unwrap();
        let tools = EditTools::new();

        let params = FileEditParams {
            occurrence: None,
            line_range: None,
            replace_all: false,
            ..edit_params(&path, "new text", "new text")
        };
        let result = tools.file_edit(params);

        assert_eq!(result.is_error, Some(false));
        assert!(extract_text(&result).contains("No change needed"));
    }

    #[test]
    fn test_file_edit_resolves_relative_paths_from_working_dir() {
        let dir = setup();
        fs::write(dir.path().join("relative-edit.txt"), "before").unwrap();
        let tools = EditTools::new();

        let result = tools.file_edit_with_cwd(
            FileEditParams {
                path: "relative-edit.txt".to_string(),
                before: "before".to_string(),
                after: "after".to_string(),
                occurrence: None,
                line_range: None,
                replace_all: false,
            },
            Some(dir.path()),
        );

        assert!(!result.is_error.unwrap_or(false));
        assert_eq!(
            fs::read_to_string(dir.path().join("relative-edit.txt")).unwrap(),
            "after"
        );
    }

    #[test]
    fn test_file_edit_missing_file_mentions_write() {
        let dir = setup();
        let path = dir.path().join("missing.txt");
        let tools = EditTools::new();

        let result = tools.file_edit(edit_params(&path, "a", "b"));

        assert!(result.is_error.unwrap_or(false));
        assert!(extract_text(&result).contains("write"));
    }

    #[test]
    fn crlf_and_lf_match_and_replacement_keeps_crlf() {
        let dir = setup();
        let path = dir.path().join("crlf.txt");
        fs::write(&path, "line1\r\nline2\r\nline3\r\n").unwrap();
        let tools = EditTools::new();

        let result = tools.file_edit(edit_params(&path, "line1\nline2", "A\nB"));

        assert!(
            !result.is_error.unwrap_or(false),
            "{}",
            extract_text(&result)
        );
        assert!(extract_text(&result).contains("ignoring line-ending"));
        assert_eq!(fs::read_to_string(&path).unwrap(), "A\r\nB\r\nline3\r\n");
    }

    #[test]
    fn trailing_whitespace_difference_matches() {
        let dir = setup();
        let path = dir.path().join("ws.txt");
        fs::write(&path, "foo   \nbar\n").unwrap();
        let tools = EditTools::new();

        let result = tools.file_edit(edit_params(&path, "foo\nbar\n", "baz\n"));

        assert!(
            !result.is_error.unwrap_or(false),
            "{}",
            extract_text(&result)
        );
        assert!(extract_text(&result).contains("trailing whitespace"));
        assert_eq!(fs::read_to_string(&path).unwrap(), "baz\n");
    }

    #[test]
    fn leading_whitespace_difference_matches() {
        let dir = setup();
        let path = dir.path().join("indent.txt");
        fs::write(&path, "    foo\n    bar\n    tail\n").unwrap();
        let tools = EditTools::new();

        let result = tools.file_edit(edit_params(&path, "  foo\n  bar", "baz"));

        assert!(
            !result.is_error.unwrap_or(false),
            "{}",
            extract_text(&result)
        );
        assert!(extract_text(&result).contains("whitespace"));
        assert_eq!(fs::read_to_string(&path).unwrap(), "baz\n    tail\n");
    }

    #[test]
    fn occurrence_replaces_one_match() {
        let dir = setup();
        let path = dir.path().join("occ.txt");
        fs::write(&path, "foo\nbar\nfoo\nbar\n").unwrap();
        let tools = EditTools::new();

        let result = tools.file_edit(FileEditParams {
            occurrence: Some(2),
            line_range: None,
            replace_all: false,
            ..edit_params(&path, "foo", "X")
        });

        assert!(
            !result.is_error.unwrap_or(false),
            "{}",
            extract_text(&result)
        );
        assert!(extract_text(&result).contains("line 3"));
        assert_eq!(fs::read_to_string(&path).unwrap(), "foo\nbar\nX\nbar\n");
    }

    #[test]
    fn occurrence_out_of_range_is_reported_with_lines() {
        let dir = setup();
        let path = dir.path().join("occ.txt");
        fs::write(&path, "foo\nbar\nfoo\n").unwrap();
        let tools = EditTools::new();

        let result = tools.file_edit(FileEditParams {
            occurrence: Some(3),
            line_range: None,
            replace_all: false,
            ..edit_params(&path, "foo", "X")
        });

        assert!(result.is_error.unwrap_or(false));
        let text = extract_text(&result);
        assert!(text.contains("occurrence 3 is out of range"), "{text}");
        assert!(text.contains("line(s): 1, 3"), "{text}");
        assert_eq!(fs::read_to_string(&path).unwrap(), "foo\nbar\nfoo\n");
    }

    #[test]
    fn replace_all_replaces_every_match() {
        let dir = setup();
        let path = dir.path().join("all.txt");
        fs::write(&path, "foo\nbar\nfoo\n").unwrap();
        let tools = EditTools::new();

        let result = tools.file_edit(FileEditParams {
            occurrence: None,
            line_range: None,
            replace_all: true,
            ..edit_params(&path, "foo", "X")
        });

        assert!(
            !result.is_error.unwrap_or(false),
            "{}",
            extract_text(&result)
        );
        assert!(extract_text(&result).contains("replaced 2 match"));
        assert_eq!(fs::read_to_string(&path).unwrap(), "X\nbar\nX\n");
    }

    #[test]
    fn line_range_scopes_matching() {
        let dir = setup();
        let path = dir.path().join("range.txt");
        fs::write(&path, "foo\nbar\nfoo\nbaz\nfoo\n").unwrap();
        let tools = EditTools::new();

        let result = tools.file_edit(FileEditParams {
            occurrence: None,
            line_range: Some([3, 4]),
            replace_all: false,
            ..edit_params(&path, "foo", "X")
        });

        assert!(
            !result.is_error.unwrap_or(false),
            "{}",
            extract_text(&result)
        );
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "foo\nbar\nX\nbaz\nfoo\n"
        );

        let outside = tools.file_edit(FileEditParams {
            occurrence: None,
            line_range: Some([2, 2]),
            replace_all: false,
            ..edit_params(&path, "foo", "Y")
        });
        assert!(outside.is_error.unwrap_or(false));
        let text = extract_text(&outside);
        assert!(text.contains("within line_range [2, 2]"), "{text}");
        assert!(text.contains("exist at line(s): 1, 5"), "{text}");
    }

    #[test]
    fn replace_all_with_occurrence_is_rejected() {
        let dir = setup();
        let path = dir.path().join("both.txt");
        fs::write(&path, "foo\n").unwrap();
        let tools = EditTools::new();

        let result = tools.file_edit(FileEditParams {
            occurrence: Some(1),
            line_range: None,
            replace_all: true,
            ..edit_params(&path, "foo", "bar")
        });

        assert!(result.is_error.unwrap_or(false));
        assert!(extract_text(&result).contains("cannot be combined"));
    }

    #[test]
    fn no_match_shows_nearest_block_with_line_numbers() {
        let dir = setup();
        let path = dir.path().join("large.txt");
        let content: String = (1..=100)
            .map(|index| format!("let value_{index} = compute({index});\n"))
            .collect();
        fs::write(&path, content).unwrap();
        let tools = EditTools::new();

        let result = tools.file_edit(edit_params(
            &path,
            "let value_50 = compute(50);\nlet value_51 = compute(51);\nlet value_52 = compute(52x);",
            "replacement",
        ));

        assert!(result.is_error.unwrap_or(false));
        let text = extract_text(&result);
        assert!(
            text.contains("Nearest matching block around line 50"),
            "{text}"
        );
        assert!(text.contains("  50: let value_50 = compute(50);"), "{text}");
        assert!(text.contains("  51: let value_51 = compute(51);"), "{text}");
    }

    #[test]
    fn edit_params_accept_common_aliases() {
        let params: FileEditParams = serde_json::from_value(serde_json::json!({
            "file_path": "a.txt",
            "old_string": "old",
            "new_string": "new",
            "occurrence_index": 2,
            "all": false
        }))
        .unwrap();

        assert_eq!(params.path, "a.txt");
        assert_eq!(params.before, "old");
        assert_eq!(params.after, "new");
        assert_eq!(params.occurrence, Some(2));
        assert!(!params.replace_all);
    }

    #[test]
    fn edit_params_reject_unknown_fields() {
        let error = serde_json::from_value::<FileEditParams>(serde_json::json!({
            "path": "a.txt",
            "before": "old",
            "after": "new",
            "mystery": true
        }))
        .unwrap_err();

        assert!(error.to_string().contains("mystery"), "{error}");
    }
}
