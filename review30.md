## Goose agent review (Extensive)

## Findings

### 1. High — Context footer reports raw session usage instead of the effective context usage
**Location:** `crates/goose/src/agents/context_footer.rs:8-14`, used by `crates/goose/src/acp/server.rs:2147-2161`, `crates/goose/src/gateway/handler.rs:782-790`, and `crates/goose-cli/src/session/mod.rs:1610-1616`.

`format_session_context_footer` always formats `session.usage.total_tokens`. The ACP usage update immediately before it computes `used` differently in `build_usage_updates` (`crates/goose/src/acp/server.rs:829-868`): it prefers the local estimate when `usage_estimated` is true, falls back to the local estimate when `total_tokens` is `None` or `<= 0`, and adds `unreported_tool_tokens` when provider usage is present.

**Trigger:** A local/estimated-usage session has `usage_estimated == true` and `total_tokens == Some(0)` or `None`, or a turn has unreported trailing tool tokens. The `UsageUpdate` reports the estimated/effective value, while the footer reports `0 tokens`, `usage unknown`, or an undercount.

**Impact:** The new footer can directly contradict the usage update sent in the same turn, and the CLI/gateway paths have the same raw-read behavior.

**Fix:** Compute the effective used-token count once using the same fallback logic as `build_usage_updates` and pass it into the footer formatter for ACP, CLI, and gateway.

### 2. Medium — Gateway appends the context footer to error responses
**Location:** `crates/goose/src/gateway/handler.rs:587-589` and `782-790`.

The gateway treats `MessageContent::Error` as ordinary text pushed into `pending_text`. After the stream ends normally, the new footer code unconditionally appends the context footer.

**Trigger:** The agent emits an assistant `MessageContent::Error` and the stream ends without an `Err` event.

**Impact:** Users receive the error text followed by `Context window: ...`, making a failed turn look completed. CLI suppresses the footer on terminal errors, and ACP returns an error before sending the footer.

**Fix:** Track whether an error message was emitted and skip the footer in that case, matching CLI/ACP behavior.

### 3. Low — Gateway footer replaces the “(No response)” fallback
**Location:** `crates/goose/src/gateway/handler.rs:782-798`.

When `pending_text` is empty, the new code sets `pending_text = footer`. The later `else if !sent_any` branch that sends `"(No response)"` is then skipped.

**Trigger:** A turn completes with no assistant text or tool output, and `services.context_footer(session_id)` returns `Some(...)`.

**Impact:** The user receives only the context footer instead of the previous “(No response)” message.

**Fix:** Preserve the no-response fallback when no assistant output was produced, and send/append the footer separately or after the fallback.

### 4. Low — CLI footer suppression does not work in interactive mode
**Location:** `crates/goose-cli/src/session/mod.rs:1610-1616` and `2824-2832`.

The footer is gated on `terminal_error.is_none()`, but `headless_run_error` returns `None` unconditionally when `interactive` is true. Therefore interactive stream errors and cancellations still have `terminal_error == None`.

**Trigger:** An interactive CLI turn fails with a stream error or is cancelled with Ctrl+C.

**Impact:** The context footer is rendered after a failed or cancelled turn, despite the apparent intent to suppress it on terminal errors.

**Fix:** Gate the footer on the actual failure/cancellation state (`failed`, `stream_error`, or cancellation) rather than only `terminal_error`.

### 5. Low — Interactive CLI prints context usage twice per turn
**Location:** `crates/goose-cli/src/session/mod.rs:660` and `1610-1616`.

`run_interactive` already calls `display_context_usage()` before every prompt. The new footer is printed at the end of `process_agent_response`, so after each turn the user sees the footer and then the existing pre-prompt context display again.

**Trigger:** Any interactive CLI turn.

**Impact:** Redundant context output on every interactive turn.

**Fix:** Skip the new footer in interactive mode, or remove/replace the pre-prompt `display_context_usage()` call.

### 6. Low — New gateway, CLI, provider-filter, and resumed-turn paths lack coverage
**Location:** `crates/goose/tests/acp_server_test.rs:1758-1827` is the only new test.

The new test covers the ACP happy path, but not the gateway footer append/error/no-response branches, CLI footer rendering and suppression, the ACP provider `goose.contextFooter` filter, or the resumed ACP turn footer path in `load_session.rs`.

**Impact:** Regressions in these changed paths—including the issues above—would not be caught.

**Fix:** Add focused tests for gateway normal/error/no-response behavior, CLI footer suppression, provider filtering of footer chunks, and resumed-turn footer delivery.

---
Automated review; comment only, not approval.
<!-- goose-pr-review -->
