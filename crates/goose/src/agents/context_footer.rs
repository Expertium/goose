use std::sync::Arc;

use anyhow::Result;
use oi_kit_providers::model::ModelConfig;

use super::StateMachineServices;
use crate::context_mgmt::auto_compact_threshold;
use crate::session::Session;

pub(crate) fn format_session_context_footer(used_tokens: u64, context_limit: usize) -> String {
    format_context_footer(
        used_tokens,
        context_limit,
        auto_compact_threshold(context_limit),
    )
}

pub(crate) fn format_context_footer(
    used_tokens: u64,
    context_limit: usize,
    compaction_threshold: f64,
) -> String {
    match effective_context_limit(context_limit, compaction_threshold) {
        Some((limit, label)) => {
            let remaining = (limit as u64).saturating_sub(used_tokens);
            format!(
                "Context window: {} tokens out of {} ({}; ~{} remaining)",
                format_token_count(used_tokens),
                format_token_count(limit as u64),
                label,
                format_token_count(remaining),
            )
        }
        None => format!(
            "Context window: {} tokens (limit unknown)",
            format_token_count(used_tokens)
        ),
    }
}

pub(crate) fn effective_used_tokens(
    session: &Session,
    unreported_tool_tokens: u64,
    local_request_tokens: Option<u64>,
) -> u64 {
    match session.usage.total_tokens {
        _ if session.usage_estimated && local_request_tokens.is_some() => {
            local_request_tokens.unwrap_or(0)
        }
        Some(tokens) if tokens > 0 => (tokens as u64).saturating_add(unreported_tool_tokens),
        Some(_) if local_request_tokens.is_none() => unreported_tool_tokens,
        _ => local_request_tokens.unwrap_or(0),
    }
}

fn effective_context_limit(
    context_limit: usize,
    compaction_threshold: f64,
) -> Option<(usize, &'static str)> {
    if context_limit == 0 {
        return None;
    }
    if compaction_threshold > 0.0 && compaction_threshold < 1.0 {
        let threshold = (context_limit as f64 * compaction_threshold).floor() as usize;
        if threshold > 0 {
            return Some((threshold, "compaction threshold"));
        }
    }
    Some((context_limit, "context limit"))
}

pub(crate) fn format_token_count(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        let tenths = (tokens + 50_000) / 100_000;
        let whole = tenths / 10;
        let fraction = tenths % 10;
        if fraction == 0 {
            format!("{whole}M")
        } else {
            format!("{whole}.{fraction}M")
        }
    } else if tokens >= 1_000 {
        let thousands = (tokens + 500) / 1_000;
        if thousands >= 1_000 {
            "1M".to_string()
        } else {
            format!("{thousands}k")
        }
    } else {
        tokens.to_string()
    }
}

impl StateMachineServices {
    pub async fn context_footer(self: &Arc<Self>, session_id: &str) -> Option<String> {
        match self.load_context_footer(session_id).await {
            Ok(footer) => Some(footer),
            Err(error) => {
                tracing::debug!(session_id, %error, "Unable to build context footer");
                None
            }
        }
    }

    async fn load_context_footer(self: &Arc<Self>, session_id: &str) -> Result<String> {
        let session = self.session_manager.get_session(session_id, false).await?;
        let used_tokens = self.effective_session_used_tokens(&session).await;
        let model_config = session
            .model_config
            .clone()
            .unwrap_or_else(|| ModelConfig::new("unknown"));
        let context_limit = match self.provider(session_id).await {
            Ok(provider) => {
                match crate::context_limit::get_context_limit(
                    provider.as_ref(),
                    &model_config.model_name,
                )
                .await
                {
                    Ok(limit) => limit,
                    Err(_) => model_config.context_limit(),
                }
            }
            Err(_) => model_config.context_limit(),
        };
        Ok(format_session_context_footer(used_tokens, context_limit))
    }

    async fn effective_session_used_tokens(self: &Arc<Self>, session: &Session) -> u64 {
        let use_local = session.usage_estimated || session.usage.total_tokens.unwrap_or(0) <= 0;
        let unreported_tool_tokens = if use_local {
            0
        } else {
            crate::context_mgmt::estimate_session_unreported_tool_tokens(
                &self.session_manager,
                &session.id,
            )
            .await
        };
        let local_request_tokens = if use_local {
            self.estimate_context_tokens(&session.id).await
        } else {
            None
        };
        effective_used_tokens(session, unreported_tool_tokens, local_request_tokens)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use oi_kit_providers::conversation::token_usage::Usage;

    fn session_with_usage(total_tokens: Option<i64>, usage_estimated: bool) -> Session {
        Session {
            usage: Usage {
                total_tokens,
                ..Default::default()
            },
            usage_estimated,
            ..Default::default()
        }
    }

    #[test]
    fn formats_usage_against_compaction_threshold() {
        assert_eq!(
            format_context_footer(70_000, 312_500, 0.8),
            "Context window: 70k tokens out of 250k (compaction threshold; ~180k remaining)"
        );
    }

    #[test]
    fn clamps_remaining_to_zero_when_over_threshold() {
        assert_eq!(
            format_context_footer(320_000, 312_500, 0.8),
            "Context window: 320k tokens out of 250k (compaction threshold; ~0 remaining)"
        );
    }

    #[test]
    fn falls_back_to_context_limit_when_compaction_is_disabled() {
        assert_eq!(
            format_context_footer(70_000, 200_000, 1.0),
            "Context window: 70k tokens out of 200k (context limit; ~130k remaining)"
        );
        assert_eq!(
            format_context_footer(70_000, 200_000, 0.0),
            "Context window: 70k tokens out of 200k (context limit; ~130k remaining)"
        );
    }

    #[test]
    fn handles_zero_usage_and_unknown_limits() {
        assert_eq!(
            format_context_footer(0, 200_000, 0.8),
            "Context window: 0 tokens out of 160k (compaction threshold; ~160k remaining)"
        );
        assert_eq!(
            format_context_footer(70_000, 0, 0.8),
            "Context window: 70k tokens (limit unknown)"
        );
        assert_eq!(
            format_context_footer(0, 0, 0.8),
            "Context window: 0 tokens (limit unknown)"
        );
    }

    #[test]
    fn effective_usage_prefers_local_estimate_for_estimated_sessions() {
        let session = session_with_usage(Some(500), true);
        assert_eq!(effective_used_tokens(&session, 0, Some(900)), 900);
    }

    #[test]
    fn effective_usage_uses_local_estimate_when_provider_usage_is_missing() {
        let session = session_with_usage(None, false);
        assert_eq!(effective_used_tokens(&session, 0, Some(700)), 700);

        let session = session_with_usage(Some(0), false);
        assert_eq!(effective_used_tokens(&session, 0, Some(700)), 700);
    }

    #[test]
    fn effective_usage_adds_unreported_tool_tokens_to_provider_usage() {
        let session = session_with_usage(Some(500), false);
        assert_eq!(effective_used_tokens(&session, 40, None), 540);
    }

    #[test]
    fn effective_usage_falls_back_to_zero_when_no_usage_is_available() {
        let session = session_with_usage(None, false);
        assert_eq!(effective_used_tokens(&session, 0, None), 0);
    }

    #[test]
    fn formats_token_counts_compactly() {
        assert_eq!(format_token_count(0), "0");
        assert_eq!(format_token_count(999), "999");
        assert_eq!(format_token_count(1_000), "1k");
        assert_eq!(format_token_count(70_000), "70k");
        assert_eq!(format_token_count(250_000), "250k");
        assert_eq!(format_token_count(999_600), "1M");
        assert_eq!(format_token_count(1_000_000), "1M");
        assert_eq!(format_token_count(1_250_000), "1.3M");
        assert_eq!(format_token_count(2_000_000), "2M");
    }
}
