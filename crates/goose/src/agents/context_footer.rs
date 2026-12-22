use anyhow::Result;
use oi_kit_providers::model::ModelConfig;

use super::StateMachineServices;
use crate::context_mgmt::auto_compact_threshold;
use crate::session::Session;

pub(crate) fn format_session_context_footer(session: &Session, context_limit: usize) -> String {
    format_context_footer(
        session.usage.total_tokens,
        context_limit,
        auto_compact_threshold(context_limit),
    )
}

pub(crate) fn format_context_footer(
    used_tokens: Option<i64>,
    context_limit: usize,
    compaction_threshold: f64,
) -> String {
    let effective = effective_context_limit(context_limit, compaction_threshold);
    match (used_tokens, effective) {
        (Some(used), Some((limit, label))) => {
            let used = used.max(0) as u64;
            let remaining = (limit as u64).saturating_sub(used);
            format!(
                "Context window: {} tokens out of {} ({}; ~{} remaining)",
                format_token_count(used),
                format_token_count(limit as u64),
                label,
                format_token_count(remaining),
            )
        }
        (Some(used), None) => format!(
            "Context window: {} tokens (limit unknown)",
            format_token_count(used.max(0) as u64)
        ),
        (None, Some((limit, label))) => format!(
            "Context window: usage unknown ({}: {})",
            label,
            format_token_count(limit as u64)
        ),
        (None, None) => "Context window: unavailable".to_string(),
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
    pub async fn context_footer(&self, session_id: &str) -> Option<String> {
        match self.load_context_footer(session_id).await {
            Ok(footer) => Some(footer),
            Err(error) => {
                tracing::debug!(session_id, %error, "Unable to build context footer");
                None
            }
        }
    }

    async fn load_context_footer(&self, session_id: &str) -> Result<String> {
        let session = self.session_manager.get_session(session_id, false).await?;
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
        Ok(format_session_context_footer(&session, context_limit))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_usage_against_compaction_threshold() {
        assert_eq!(
            format_context_footer(Some(70_000), 312_500, 0.8),
            "Context window: 70k tokens out of 250k (compaction threshold; ~180k remaining)"
        );
    }

    #[test]
    fn clamps_remaining_to_zero_when_over_threshold() {
        assert_eq!(
            format_context_footer(Some(320_000), 312_500, 0.8),
            "Context window: 320k tokens out of 250k (compaction threshold; ~0 remaining)"
        );
    }

    #[test]
    fn falls_back_to_context_limit_when_compaction_is_disabled() {
        assert_eq!(
            format_context_footer(Some(70_000), 200_000, 1.0),
            "Context window: 70k tokens out of 200k (context limit; ~130k remaining)"
        );
        assert_eq!(
            format_context_footer(Some(70_000), 200_000, 0.0),
            "Context window: 70k tokens out of 200k (context limit; ~130k remaining)"
        );
    }

    #[test]
    fn handles_unknown_usage_and_limits() {
        assert_eq!(
            format_context_footer(None, 200_000, 0.8),
            "Context window: usage unknown (compaction threshold: 160k)"
        );
        assert_eq!(
            format_context_footer(Some(70_000), 0, 0.8),
            "Context window: 70k tokens (limit unknown)"
        );
        assert_eq!(
            format_context_footer(None, 0, 0.8),
            "Context window: unavailable"
        );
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
