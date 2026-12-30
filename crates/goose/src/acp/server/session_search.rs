use super::*;
use crate::conversation::message::MessageContent;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Mutex;

const DEFAULT_SEARCH_LIMIT: usize = 50;
const MAX_SEARCH_LIMIT: usize = 200;
const MAX_QUERY_CHARS: usize = 512;
const SNIPPET_CONTEXT_CHARS: usize = 60;
const SEARCH_CURSOR_VERSION: u8 = 1;

#[derive(Debug, Serialize, Deserialize)]
struct SearchCursorPayload {
    v: u8,
    h: String,
    t: i64,
    i: i64,
}

impl AcpConnection {
    pub(super) async fn on_search_session_messages(
        &self,
        request: SearchSessionMessagesRequest,
    ) -> std::result::Result<SearchSessionMessagesResponse, agent_client_protocol::Error> {
        search_session_messages(&self.services.session_manager, request).await
    }
}

async fn search_session_messages(
    session_manager: &SessionManager,
    request: SearchSessionMessagesRequest,
) -> std::result::Result<SearchSessionMessagesResponse, agent_client_protocol::Error> {
    let query = sanitize_unicode_tags(request.query.trim());
    if query.is_empty() {
        return Err(invalid_search_params("query must not be empty"));
    }
    if query.chars().count() > MAX_QUERY_CHARS {
        return Err(invalid_search_params(
            "query is too long (max 512 characters)",
        ));
    }
    let case_sensitive = request.case_sensitive.unwrap_or(false);
    let limit = request
        .limit
        .unwrap_or(DEFAULT_SEARCH_LIMIT as u32)
        .min(MAX_SEARCH_LIMIT as u32) as usize;
    let cursor_hash = search_cursor_fingerprint(&request.session_id, &query, case_sensitive);
    let scan_after = request
        .cursor
        .as_deref()
        .map(|cursor| decode_search_cursor(cursor, &cursor_hash))
        .transpose()?;
    let matched = Mutex::new(HashMap::new());
    let matcher = |message: &crate::conversation::message::Message, cursor: (i64, i64)| {
        let Some(found) = match_from_message(message, &query, case_sensitive) else {
            return false;
        };
        if limit > 0 && scan_after.is_none_or(|after| cursor > after) {
            let mut matched = matched.lock().expect("match cache lock");
            if matched.len() < limit + 1 {
                matched.insert(cursor, found);
            }
        }
        true
    };
    let batch = session_manager
        .search_session_messages(
            &request.session_id,
            &query,
            case_sensitive,
            limit,
            scan_after,
            &matcher,
        )
        .await
        .map_err(|error| {
            agent_client_protocol::Error::internal_error()
                .data(format!("Failed to search session messages: {error}"))
        })?;
    let matches = batch
        .hits
        .iter()
        .filter_map(|hit| {
            let matched = matched.lock().expect("match cache lock");
            matched.get(&hit.cursor).cloned()
        })
        .collect();
    let next_cursor = if batch.has_more {
        batch.next_cursor.map(|cursor| {
            encode_search_cursor(&cursor_hash, cursor)
                .expect("search cursor payload serializes to JSON")
        })
    } else {
        None
    };
    Ok(SearchSessionMessagesResponse {
        matches,
        total_matches: u32::try_from(batch.total_matches).unwrap_or(u32::MAX),
        has_more: next_cursor.is_some(),
        next_cursor,
    })
}

fn invalid_search_params(message: &str) -> agent_client_protocol::Error {
    agent_client_protocol::Error::invalid_params().data(message)
}

fn search_cursor_fingerprint(session_id: &str, query: &str, case_sensitive: bool) -> String {
    let mut hasher = Sha256::new();
    hasher.update(session_id.as_bytes());
    hasher.update([0]);
    hasher.update(query.as_bytes());
    hasher.update([0, u8::from(case_sensitive)]);
    URL_SAFE_NO_PAD.encode(hasher.finalize())
}

fn encode_search_cursor(
    fingerprint: &str,
    cursor: (i64, i64),
) -> std::result::Result<String, serde_json::Error> {
    let payload = SearchCursorPayload {
        v: SEARCH_CURSOR_VERSION,
        h: fingerprint.to_string(),
        t: cursor.0,
        i: cursor.1,
    };
    let json = serde_json::to_vec(&payload)?;
    Ok(URL_SAFE_NO_PAD.encode(json))
}

fn decode_search_cursor(
    cursor: &str,
    expected_fingerprint: &str,
) -> std::result::Result<(i64, i64), agent_client_protocol::Error> {
    let invalid = || invalid_search_params("invalid search cursor");
    let bytes = URL_SAFE_NO_PAD.decode(cursor).map_err(|_| invalid())?;
    let payload: SearchCursorPayload = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    if payload.v != SEARCH_CURSOR_VERSION || payload.h != expected_fingerprint {
        return Err(invalid());
    }
    Ok((payload.t, payload.i))
}

fn match_from_message(
    message: &crate::conversation::message::Message,
    query: &str,
    case_sensitive: bool,
) -> Option<SessionMessageMatch> {
    if !message.is_user_visible() || message.is_turn_context() {
        return None;
    }
    let message_id = message.id.clone()?;
    let role = match message.role {
        Role::User => SessionMessageRole::User,
        Role::Assistant => SessionMessageRole::Assistant,
    };
    let text = message_search_text(message)?;
    let (start, len) = find_match(&text, query, case_sensitive)?;
    let (snippet, match_start, match_len) = build_snippet(&text, start, len);
    Some(SessionMessageMatch {
        message_id,
        role,
        snippet,
        match_start: u32::try_from(match_start).unwrap_or(u32::MAX),
        match_length: u32::try_from(match_len).unwrap_or(u32::MAX),
    })
}

fn message_search_text(message: &crate::conversation::message::Message) -> Option<String> {
    let mut raw = String::new();
    let mut agent = None;
    for block in &message.content {
        match block.user_visible_content() {
            Some(MessageContent::AgentMessage(a)) if agent.is_none() && !a.body.is_empty() => {
                agent = Some(a.body)
            }
            Some(MessageContent::Text(t)) if agent.is_none() => raw.push_str(&t.text),
            Some(MessageContent::Error(e)) if agent.is_none() => raw.push_str(&e.message),
            _ => {}
        }
    }
    let text = agent.unwrap_or(raw);
    (!text.is_empty()).then(|| markdown_to_search_text(&text))
}
fn markdown_to_search_text(markdown: &str) -> String {
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_MATH;
    let mut text = String::new();
    let mut destinations = Vec::new();
    for event in Parser::new_ext(markdown, options) {
        match event {
            Event::Start(Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. }) => {
                destinations.push(dest_url.to_string());
            }
            Event::End(TagEnd::Link | TagEnd::Image) => {
                if let Some(destination) = destinations.pop() {
                    if !destination.is_empty() {
                        if !text.is_empty() && !text.ends_with('\n') && !text.ends_with(' ') {
                            text.push(' ');
                        }
                        text.push_str(&destination);
                    }
                }
            }
            Event::Text(v) | Event::Code(v) | Event::Html(v) | Event::InlineHtml(v) => {
                text.push_str(&v)
            }
            Event::InlineMath(v) => text.push_str(&format!("${v}$")),
            Event::DisplayMath(v) => text.push_str(&format!("$${v}$$")),
            Event::SoftBreak | Event::HardBreak => text.push(' '),
            Event::End(TagEnd::CodeBlock) => {
                if text.ends_with('\n') {
                    text.pop();
                }
                if !text.is_empty() && !text.ends_with('\n') {
                    text.push('\n');
                }
            }
            Event::End(
                TagEnd::Paragraph
                | TagEnd::Heading(_)
                | TagEnd::Item
                | TagEnd::BlockQuote(_)
                | TagEnd::TableCell
                | TagEnd::TableRow,
            ) if !text.is_empty() && !text.ends_with('\n') => {
                text.push('\n');
            }
            _ => {}
        }
    }
    while text.ends_with('\n') {
        text.pop();
    }
    text
}
fn fold_char(ch: char) -> std::char::ToLowercase {
    if ch == 'ς' { 'σ' } else { ch }.to_lowercase()
}
fn find_match(text: &str, query: &str, case_sensitive: bool) -> Option<(usize, usize)> {
    if case_sensitive {
        return text.find(query).map(|start| (start, query.len()));
    }
    let (folded, starts, ends) = fold_with_offsets(text);
    let query: String = query.chars().flat_map(fold_char).collect();
    let start = folded.find(&query)?;
    let last = start + query.len().checked_sub(1)?;
    let original_start = starts[start];
    let original_end = ends[last];
    Some((original_start, original_end - original_start))
}
fn fold_with_offsets(text: &str) -> (String, Vec<usize>, Vec<usize>) {
    let mut folded = String::new();
    let mut starts = Vec::new();
    let mut ends = Vec::new();
    for (index, ch) in text.char_indices() {
        let start = folded.len();
        folded.extend(fold_char(ch));
        let length = folded.len() - start;
        starts.extend(std::iter::repeat_n(index, length));
        ends.extend(std::iter::repeat_n(index + ch.len_utf8(), length));
    }
    (folded, starts, ends)
}

fn build_snippet(text: &str, match_start: usize, match_len: usize) -> (String, usize, usize) {
    let match_end = match_start + match_len;
    let before = text.get(..match_start).unwrap_or_default();
    let after = text.get(match_end..).unwrap_or_default();
    let before_start = before
        .char_indices()
        .rev()
        .nth(SNIPPET_CONTEXT_CHARS - 1)
        .map(|(index, _)| index)
        .unwrap_or(0);
    let after_end = after
        .char_indices()
        .nth(SNIPPET_CONTEXT_CHARS)
        .map(|(index, _)| match_end + index)
        .unwrap_or(text.len());
    let matched = text.get(match_start..match_end).unwrap_or_default();
    let mut snippet = String::new();
    if before_start > 0 {
        snippet.push('…');
    }
    snippet.push_str(text.get(before_start..match_start).unwrap_or_default());
    let match_start_utf16 = snippet.encode_utf16().count();
    snippet.push_str(matched);
    snippet.push_str(text.get(match_end..after_end).unwrap_or_default());
    if after_end < text.len() {
        snippet.push('…');
    }
    let match_len_utf16 = matched.encode_utf16().count();
    (snippet, match_start_utf16, match_len_utf16)
}

#[cfg(test)]
mod tests {
    #[test]
    fn markdown_separates_code_blocks_from_following_text() {
        assert_eq!(
            markdown_to_search_text("```\nline1\n```\n\nafter"),
            "line1\nafter"
        );
    }

    #[test]
    fn markdown_separates_table_cells() {
        assert_eq!(
            markdown_to_search_text("| alpha | beta |\n| --- | --- |\n| gamma | delta |"),
            "alpha\nbeta\ngamma\ndelta"
        );
    }

    use super::*;
    use crate::config::GooseMode;
    use crate::conversation::message::{
        AgentMessageContent, ErrorContent, Message, MessageErrorKind,
    };
    use crate::session::session_manager::SessionManager;
    use crate::session::SessionType;

    fn request(query: &str) -> SearchSessionMessagesRequest {
        SearchSessionMessagesRequest {
            session_id: "s1".to_string(),
            query: query.to_string(),
            case_sensitive: None,
            limit: None,
            cursor: None,
        }
    }

    async fn manager_with_messages() -> (tempfile::TempDir, SessionManager) {
        let dir = tempfile::tempdir().unwrap();
        let manager = SessionManager::new(dir.path().to_path_buf());
        let working_dir = dir.path().to_path_buf();
        manager
            .create_session_with_id(
                "s1",
                working_dir,
                "Test".to_string(),
                SessionType::User,
                GooseMode::Auto,
            )
            .await
            .unwrap();
        let mut user = crate::conversation::message::Message::user()
            .with_text("Hello Needle world, needle appears twice");
        user = user.with_id("m-user");
        manager.add_message("s1", &user).await.unwrap();
        let assistant = crate::conversation::message::Message::assistant()
            .with_text("Assistant says NEEDLE")
            .with_id("m-assistant");
        manager.add_message("s1", &assistant).await.unwrap();
        let peer = crate::conversation::message::Message::user()
            .with_content(MessageContent::AgentMessage(Box::new(
                AgentMessageContent {
                    from_session_id: "other".to_string(),
                    from_title: "Other".to_string(),
                    body: "peer needle message".to_string(),
                },
            )))
            .with_text("$$zebra$$")
            .with_id("m-peer");
        manager.add_message("s1", &peer).await.unwrap();
        let mut hidden = crate::conversation::message::Message::user()
            .with_text("hidden needle")
            .with_id("m-hidden");
        hidden.metadata.user_visible = false;
        manager.add_message("s1", &hidden).await.unwrap();
        let mut context = crate::conversation::message::Message::user()
            .with_text("context needle")
            .with_id("m-context");
        context.metadata.turn_context = true;
        manager.add_message("s1", &context).await.unwrap();
        let split = crate::conversation::message::Message::user()
            .with_text("foo")
            .with_text("bar")
            .with_id("m-split");
        manager.add_message("s1", &split).await.unwrap();
        let accent = crate::conversation::message::Message::user()
            .with_text("Café")
            .with_id("m-accent");
        manager.add_message("s1", &accent).await.unwrap();
        let upper_accent = crate::conversation::message::Message::user()
            .with_text("CAFÉ")
            .with_id("m-upper-accent");
        manager.add_message("s1", &upper_accent).await.unwrap();
        let table = crate::conversation::message::Message::user()
            .with_text("| alpha | beta |\n| --- | --- |\n| gamma | delta |")
            .with_id("m-table");
        manager.add_message("s1", &table).await.unwrap();
        (dir, manager)
    }

    #[tokio::test]
    async fn matches_individual_table_cells_without_concatenating_them() {
        let (_dir, manager) = manager_with_messages().await;
        let cell = search_session_messages(&manager, request("beta"))
            .await
            .unwrap();
        assert_eq!(cell.matches.len(), 1);
        assert_eq!(cell.matches[0].message_id, "m-table");
        let joined = search_session_messages(&manager, request("alphabeta"))
            .await
            .unwrap();
        assert_eq!(joined.total_matches, 0);
    }

    #[tokio::test]
    async fn searches_visible_text_and_agent_messages_in_order_with_pagination() {
        let (_dir, manager) = manager_with_messages().await;
        let response = search_session_messages(&manager, request("needle"))
            .await
            .unwrap();
        assert_eq!(response.total_matches, 3);
        assert!(!response.has_more);
        let ids: Vec<_> = response
            .matches
            .iter()
            .map(|m| m.message_id.as_str())
            .collect();
        assert_eq!(ids, vec!["m-user", "m-assistant", "m-peer"]);
        assert_eq!(response.matches[0].role, SessionMessageRole::User);
        assert_eq!(response.matches[1].role, SessionMessageRole::Assistant);
        assert_eq!(response.matches[2].role, SessionMessageRole::User);
        let user_match = &response.matches[0];
        assert_eq!(
            user_match.snippet.get(
                user_match.match_start as usize
                    ..user_match.match_start as usize + user_match.match_length as usize
            ),
            Some("Needle")
        );

        let mut page_request = request("needle");
        page_request.limit = Some(2);
        let page = search_session_messages(&manager, page_request)
            .await
            .unwrap();
        assert_eq!(page.matches.len(), 2);
        assert!(page.has_more);
        assert_eq!(page.total_matches, 3);
        let cursor = page.next_cursor.clone().unwrap();
        let mut next_request = request("needle");
        next_request.cursor = Some(cursor);
        let second = search_session_messages(&manager, next_request)
            .await
            .unwrap();
        assert_eq!(second.matches.len(), 1);
        assert!(!second.has_more);
        assert_eq!(second.matches[0].message_id, "m-peer");
    }

    #[tokio::test]
    async fn matches_inside_single_blocks_and_supports_zero_limit_and_ascii_folding() {
        let (_dir, manager) = manager_with_messages().await;
        let search = |query: &str| search_session_messages(&manager, request(query));
        let single = search("bar").await.unwrap();
        assert_eq!(single.matches.len(), 1);
        assert_eq!(single.matches[0].message_id, "m-split");
        assert_eq!(single.matches[0].snippet, "foobar");
        assert_eq!(single.matches[0].match_start, 3);
        let joined = search("foobar").await.unwrap();
        assert_eq!(joined.total_matches, 1);

        let mut zero_request = request("needle");
        zero_request.limit = Some(0);
        let zero = search_session_messages(&manager, zero_request)
            .await
            .unwrap();
        assert!(zero.matches.is_empty());
        assert_eq!(zero.total_matches, 3);
        assert!(!zero.has_more);
        assert!(zero.next_cursor.is_none());

        let accented = search_session_messages(&manager, request("café"))
            .await
            .unwrap();
        assert_eq!(accented.matches.len(), 2);
        assert_eq!(accented.total_matches, 2);
        assert_eq!(search("zebra").await.unwrap().total_matches, 0);
    }

    #[tokio::test]
    async fn search_matches_canonical_sanitized_legacy_and_null_audience_messages() {
        let (_dir, manager) = manager_with_messages().await;
        let pool = manager.storage().pool().await.unwrap();
        let metadata = r#"{"userVisible":true,"agentVisible":true}"#;
        let tagged =
            serde_json::to_string(&serde_json::json!([{"type":"text","text":"tag\u{E0041}ged"}]))
                .unwrap();
        let legacy_content =
            serde_json::to_string(&serde_json::json!([{"type":"text","text":"unrelated"}]))
                .unwrap();
        let legacy_metadata = r#"{"userVisible":true,"agentVisible":true,"agentMessage":{"fromSessionId":"other","fromTitle":"Other","body":"legacy needle body"}}"#;
        let null_audience = serde_json::to_string(&serde_json::json!([{
            "type":"text","text":"audience needle","annotations":{"audience":null}
        }]))
        .unwrap();
        let malformed = r#"[{"type":"text","text":"malformed needle"}]"#;
        let bad = r#"[{"type":"text","text":"marker"}]"#;
        let bad_meta = r#"{"userVisible":true,"agentVisible":true,"agentMessage":{}}"#;
        let good = r#"[{"type":"text","text":"good marker"}]"#;
        for (created, (message_id, content_json, metadata_json)) in [
            ("m-tag", tagged.as_str(), metadata),
            ("m-legacy", legacy_content.as_str(), legacy_metadata),
            ("m-null-audience", null_audience.as_str(), metadata),
            ("m-malformed", malformed, "{not json"),
            ("m-bad-legacy", bad, bad_meta),
            ("m-good-marker", good, metadata),
        ]
        .into_iter()
        .enumerate()
        {
            sqlx::query(
                "INSERT INTO messages (message_id, session_id, role, content_json, created_timestamp, metadata_json) VALUES (?, 's1', 'user', ?, ?, ?)",
            )
            .bind(message_id)
            .bind(content_json)
            .bind(100 + created as i64)
            .bind(metadata_json)
            .execute(pool)
            .await
            .unwrap();
        }
        for (query, message_id, snippet) in [
            ("tagged", "m-tag", "tagged"),
            ("tag\u{E0041}ged", "m-tag", "tagged"),
            ("legacy needle", "m-legacy", "legacy needle body"),
            ("audience needle", "m-null-audience", "audience needle"),
            ("malformed needle", "m-malformed", "malformed needle"),
            ("marker", "m-good-marker", "good marker"),
        ] {
            let response = search_session_messages(&manager, request(query))
                .await
                .unwrap();
            assert_eq!(response.total_matches, 1, "{query}");
            assert_eq!(response.matches.len(), 1, "{query}");
            assert_eq!(response.matches[0].message_id, message_id, "{query}");
            assert_eq!(response.matches[0].snippet, snippet, "{query}");
        }
        let error = Message::assistant()
            .with_content(MessageContent::Error(ErrorContent {
                kind: MessageErrorKind::Other,
                message: "wrapped*needle*".to_string(),
            }))
            .with_id("m-error");
        manager.add_message("s1", &error).await.unwrap();
        let response = search_session_messages(&manager, request("wrappedneedle"))
            .await
            .unwrap();
        assert_eq!(response.total_matches, 1);
    }

    #[tokio::test]
    async fn falls_back_to_text_blocks_when_agent_message_body_is_empty() {
        let (_dir, manager) = manager_with_messages().await;
        let empty_peer = Message::user()
            .with_content(MessageContent::AgentMessage(Box::new(
                AgentMessageContent {
                    from_session_id: "other".to_string(),
                    from_title: "Other".to_string(),
                    body: String::new(),
                },
            )))
            .with_text("visible fallbacktoken")
            .with_id("m-empty-peer");
        manager.add_message("s1", &empty_peer).await.unwrap();
        let response = search_session_messages(&manager, request("fallbacktoken"))
            .await
            .unwrap();
        assert_eq!(response.total_matches, 1);
        assert_eq!(response.matches[0].message_id, "m-empty-peer");
    }

    #[tokio::test]
    async fn search_handles_quoted_and_math_markup_terms() {
        let (_dir, manager) = manager_with_messages().await;
        let quoted = Message::user()
            .with_text("say \"hello\"")
            .with_id("m-quote");
        manager.add_message("s1", &quoted).await.unwrap();
        let math = Message::user().with_text("foo$alpha$bar").with_id("m-math");
        manager.add_message("s1", &math).await.unwrap();
        let quote_response = search_session_messages(&manager, request("\"hello\""))
            .await
            .unwrap();
        assert_eq!(quote_response.total_matches, 1);
        assert_eq!(quote_response.matches[0].message_id, "m-quote");
        let math_response = search_session_messages(&manager, request("foo$alpha$bar"))
            .await
            .unwrap();
        assert_eq!(math_response.total_matches, 1);
        assert_eq!(math_response.matches[0].message_id, "m-math");
        let escaped = Message::user()
            .with_text("hello\\.world")
            .with_id("m-escape");
        manager.add_message("s1", &escaped).await.unwrap();
        let escape_response = search_session_messages(&manager, request("hello.world"))
            .await
            .unwrap();
        assert_eq!(escape_response.total_matches, 1);
        assert_eq!(escape_response.matches[0].message_id, "m-escape");
        let blocks = Message::user()
            .with_text("hello\n\nworld")
            .with_id("m-blocks");
        manager.add_message("s1", &blocks).await.unwrap();
        let joined_response = search_session_messages(&manager, request("helloworld"))
            .await
            .unwrap();
        assert_eq!(joined_response.total_matches, 0);
        let block_response = search_session_messages(&manager, request("hello\nworld"))
            .await
            .unwrap();
        assert_eq!(block_response.total_matches, 1);
        assert_eq!(block_response.matches[0].message_id, "m-blocks");
        let controls = Message::user()
            .with_text("tab\tum back\u{8}space form\u{c}feed")
            .with_id("m-controls");
        manager.add_message("s1", &controls).await.unwrap();
        for query in ["tab\tum", "back\u{8}space", "form\u{c}feed"] {
            let response = search_session_messages(&manager, request(query))
                .await
                .unwrap();
            assert_eq!(response.total_matches, 1, "{query:?}");
            assert_eq!(response.matches[0].message_id, "m-controls", "{query:?}");
        }
    }

    #[tokio::test]
    async fn searches_literal_markdown_punctuation_and_quotes() {
        let (_dir, manager) = manager_with_messages().await;
        for (id, text) in [
            ("m-dash-list", "- dashonly"),
            ("m-quoted", "say \"quoteonly\""),
            ("m-kelvin", "kelvinonly"),
        ] {
            let message = Message::user().with_text(text).with_id(id);
            manager.add_message("s1", &message).await.unwrap();
        }
        for (query, id) in [
            ("dashonly", "m-dash-list"),
            ("say \"quoteonly\"", "m-quoted"),
            ("\u{212A}elvinonly", "m-kelvin"),
        ] {
            let response = search_session_messages(&manager, request(query))
                .await
                .unwrap();
            assert_eq!(response.total_matches, 1, "{query}");
            assert_eq!(response.matches[0].message_id, id, "{query}");
        }
    }

    #[tokio::test]
    async fn searches_display_math_image_alt_and_link_destinations() {
        let (_dir, manager) = manager_with_messages().await;
        for (id, text) in [
            ("m-display-math", "$$displaymath$$"),
            ("m-image-alt", "![altneedle](https://img.example/pic.png)"),
            ("m-link-dest", "[linklabel](https://link.example/page)"),
        ] {
            let message = Message::user().with_text(text).with_id(id);
            manager.add_message("s1", &message).await.unwrap();
        }
        for (query, id) in [
            ("$$displaymath$$", "m-display-math"),
            ("altneedle", "m-image-alt"),
            ("https://img.example/pic.png", "m-image-alt"),
            ("linklabel", "m-link-dest"),
            ("https://link.example/page", "m-link-dest"),
        ] {
            let response = search_session_messages(&manager, request(query))
                .await
                .unwrap();
            assert_eq!(response.total_matches, 1, "{query}");
            assert_eq!(response.matches[0].message_id, id, "{query}");
        }
    }

    #[tokio::test]
    async fn respects_case_sensitivity_and_rejects_bad_queries_and_cursors() {
        let (_dir, manager) = manager_with_messages().await;
        let mut case_request = request("NEEDLE");
        case_request.case_sensitive = Some(true);
        let case_response = search_session_messages(&manager, case_request)
            .await
            .unwrap();
        assert_eq!(case_response.total_matches, 1);
        assert_eq!(case_response.matches[0].message_id, "m-assistant");

        let err = search_session_messages(&manager, request("   "))
            .await
            .unwrap_err();
        assert_eq!(
            err.data.as_ref().and_then(serde_json::Value::as_str),
            Some("query must not be empty")
        );

        let mut cursor_request = request("needle");
        cursor_request.cursor = Some("not-a-cursor".to_string());
        let err = search_session_messages(&manager, cursor_request)
            .await
            .unwrap_err();
        assert_eq!(
            err.data.as_ref().and_then(serde_json::Value::as_str),
            Some("invalid search cursor")
        );

        let mut first_request = request("needle");
        first_request.limit = Some(1);
        let first = search_session_messages(&manager, first_request)
            .await
            .unwrap();
        let mut mismatch_request = request("other");
        mismatch_request.cursor = first.next_cursor;
        let mismatch = search_session_messages(&manager, mismatch_request)
            .await
            .unwrap_err();
        assert_eq!(
            mismatch.data.as_ref().and_then(serde_json::Value::as_str),
            Some("invalid search cursor")
        );
    }
}
