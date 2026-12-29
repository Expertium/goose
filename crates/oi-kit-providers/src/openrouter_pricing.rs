use chrono::{Datelike, Timelike, Utc};
use serde_json::Value;

#[derive(Clone, Debug)]
pub struct EndpointOption {
    pub tag: String,
    pub provider_name: String,
    pub quantization: Option<String>,
    pub prompt: f64,
    pub completion: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    /// Advertised discount from OpenRouter; billed usage uses the listed rates.
    pub discount: f64,
    pub context_length: Option<u64>,
    pub max_prompt_tokens: Option<u64>,
    pub max_completion_tokens: Option<u64>,
    pub status: i64,
    pub overrides: Vec<Value>,
}

#[derive(Clone, Copy, Debug)]
pub struct Rates {
    pub prompt: f64,
    pub completion: f64,
    pub cache_read: f64,
    pub cache_write: f64,
}

pub fn parse_endpoints(value: &Value) -> Vec<EndpointOption> {
    let data = value.get("data").unwrap_or(value);
    let list = data
        .get("endpoints")
        .and_then(Value::as_array)
        .or_else(|| data.as_array());
    list.map(|endpoints| endpoints.iter().filter_map(parse_endpoint).collect())
        .unwrap_or_default()
}

pub const QUANTIZATION_EXCEPTION_TAGS: &[&str] = &["fireworks/spot/flex", "cloudflare", "baidu"];

fn is_unknown_quantization(endpoint: &EndpointOption) -> bool {
    endpoint
        .quantization
        .as_deref()
        .map(str::trim)
        .is_none_or(|quantization| {
            quantization.is_empty() || quantization.eq_ignore_ascii_case("unknown")
        })
}

pub fn is_quantization_exception(endpoint: &EndpointOption) -> bool {
    is_unknown_quantization(endpoint)
        && QUANTIZATION_EXCEPTION_TAGS
            .iter()
            .any(|tag| endpoint.tag.eq_ignore_ascii_case(tag))
}

pub(crate) fn has_allowed_quantization(
    endpoint: &EndpointOption,
    quantizations: &[String],
) -> bool {
    let quantization = effective_quantization(endpoint);
    quantizations
        .iter()
        .any(|allowed| allowed.trim().eq_ignore_ascii_case(quantization))
}

pub(crate) fn effective_quantization(endpoint: &EndpointOption) -> &str {
    endpoint
        .quantization
        .as_deref()
        .map(str::trim)
        .filter(|quantization| !quantization.is_empty())
        .unwrap_or("unknown")
}

pub fn filter_endpoints<'a>(
    endpoints: &'a [EndpointOption],
    prompt_tokens: Option<u64>,
    quantizations: &[String],
) -> (Vec<&'a EndpointOption>, bool) {
    let available: Vec<&EndpointOption> = endpoints
        .iter()
        .filter(|endpoint| {
            if endpoint.status != 0 {
                return false;
            }
            if let Some(prompt_tokens) = prompt_tokens {
                if endpoint
                    .context_length
                    .is_some_and(|context| prompt_tokens >= context)
                {
                    return false;
                }
                if endpoint
                    .max_prompt_tokens
                    .is_some_and(|max| prompt_tokens > max)
                {
                    return false;
                }
            }
            true
        })
        .collect();

    if available.is_empty() {
        return (Vec::new(), false);
    }
    let has_known_quantization = endpoints
        .iter()
        .any(|endpoint| !is_unknown_quantization(endpoint))
        || available
            .iter()
            .any(|endpoint| is_quantization_exception(endpoint));
    let quantization_matches: Vec<&EndpointOption> = available
        .iter()
        .copied()
        .filter(|endpoint| {
            is_quantization_exception(endpoint) || has_allowed_quantization(endpoint, quantizations)
        })
        .collect();
    if has_known_quantization && !quantization_matches.is_empty() {
        (quantization_matches, true)
    } else {
        (available, false)
    }
}

pub fn rates_for(
    endpoint: &EndpointOption,
    prompt_tokens: u64,
    now: &chrono::DateTime<Utc>,
) -> Rates {
    let mut rates = Rates {
        prompt: endpoint.prompt,
        completion: endpoint.completion,
        cache_read: endpoint.cache_read,
        cache_write: endpoint.cache_write,
    };
    // prices used are the charged rates, not (1 - discount) * listed price
    for override_value in &endpoint.overrides {
        if let Some(min_prompt_tokens) = override_value
            .get("min_prompt_tokens")
            .and_then(Value::as_u64)
        {
            if prompt_tokens < min_prompt_tokens {
                continue;
            }
        }
        if !utc_override_matches(override_value, now) {
            continue;
        }
        if let Some(price) = override_value.get("prompt").and_then(price_from_value) {
            rates.prompt = price;
        }
        if let Some(price) = override_value.get("completion").and_then(price_from_value) {
            rates.completion = price;
        }
        if let Some(price) = override_value
            .get("input_cache_read")
            .and_then(price_from_value)
        {
            rates.cache_read = price;
        }
        if let Some(price) = override_value
            .get("input_cache_write")
            .and_then(price_from_value)
        {
            rates.cache_write = price;
        }
    }
    // OpenRouter's endpoint `pricing.discount` is advertised, but it is not
    // reflected in billed costs: actual usage.cost and /generation
    // cost_details equal the listed prompt/completion/cache rates (verified
    // live for discount-bearing endpoints including StepFun 0.75, Parasail
    // 0.5, Nex AGI 0.45 and Alchemy 0.7). Applying (1 - discount) here made
    // StepFun/StreamLake look 4x cheaper than they bill and kept routing
    // pinned to them. Route on the rates actually charged.
    rates
}

pub fn effective_cost_per_token(
    endpoint: &EndpointOption,
    prompt_tokens: u64,
    hit_rate: f64,
    output_input_fraction: f64,
    cache_write_every: f64,
    now: &chrono::DateTime<Utc>,
) -> f64 {
    let rates = rates_for(endpoint, prompt_tokens, now);
    effective_input_rate(rates, hit_rate, cache_write_every)
        + rates.completion * output_input_fraction
}

pub fn cold_switch_penalty(
    endpoint: &EndpointOption,
    prompt_tokens: f64,
    hit_rate: f64,
    now: &chrono::DateTime<Utc>,
) -> f64 {
    let rates = rates_for(endpoint, prompt_tokens.max(0.0) as u64, now);
    prompt_tokens * hit_rate * (rates.prompt - rates.cache_read).max(0.0)
}

fn price_from_value(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse::<f64>().ok(),
        _ => None,
    }
    .filter(|price| price.is_finite() && *price >= 0.0)
}

fn parse_endpoint(value: &Value) -> Option<EndpointOption> {
    let tag = value
        .get("tag")
        .or_else(|| value.get("name"))
        .and_then(Value::as_str)?
        .to_string();
    let pricing = value.get("pricing")?;
    let prompt = price_from_value(pricing.get("prompt")?)?;
    let completion = price_from_value(pricing.get("completion")?)?;
    let cache_read = pricing
        .get("input_cache_read")
        .and_then(price_from_value)
        .unwrap_or(prompt);
    let cache_write = pricing
        .get("input_cache_write")
        .and_then(price_from_value)
        .unwrap_or(0.0);
    let discount = pricing
        .get("discount")
        .and_then(price_from_value)
        .or_else(|| value.get("discount").and_then(price_from_value))
        .unwrap_or(0.0)
        .clamp(0.0, 1.0);
    let overrides = pricing
        .get("overrides")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Some(EndpointOption {
        tag,
        provider_name: value
            .get("provider_name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        quantization: value
            .get("quantization")
            .and_then(Value::as_str)
            .map(|quantization| quantization.trim().to_ascii_lowercase()),
        prompt,
        completion,
        cache_read,
        cache_write,
        discount,
        context_length: value.get("context_length").and_then(Value::as_u64),
        max_prompt_tokens: value.get("max_prompt_tokens").and_then(Value::as_u64),
        max_completion_tokens: value.get("max_completion_tokens").and_then(Value::as_u64),
        status: value.get("status").and_then(Value::as_i64).unwrap_or(0),
        overrides,
    })
}

fn utc_override_matches(override_value: &Value, now: &chrono::DateTime<Utc>) -> bool {
    let has_utc_fields = override_value.get("utc_days").is_some()
        || override_value.get("utc_start").is_some()
        || override_value.get("utc_end").is_some();
    if !has_utc_fields {
        return true;
    }

    if let Some(days_value) = override_value.get("utc_days") {
        let Some(days) = days_value.as_array() else {
            return false;
        };
        let weekday = match now.weekday() {
            chrono::Weekday::Mon => "monday",
            chrono::Weekday::Tue => "tuesday",
            chrono::Weekday::Wed => "wednesday",
            chrono::Weekday::Thu => "thursday",
            chrono::Weekday::Fri => "friday",
            chrono::Weekday::Sat => "saturday",
            chrono::Weekday::Sun => "sunday",
        };
        let matches_day = days.iter().any(|day| {
            day.as_str()
                .is_some_and(|day| day.eq_ignore_ascii_case(weekday))
        });
        if !matches_day {
            return false;
        }
    }

    let has_start = override_value.get("utc_start").is_some();
    let has_end = override_value.get("utc_end").is_some();
    if has_start || has_end {
        let start = override_value
            .get("utc_start")
            .and_then(price_from_value)
            .and_then(parse_utc_hour);
        let end = override_value
            .get("utc_end")
            .and_then(price_from_value)
            .and_then(parse_utc_hour);
        let (Some(start), Some(end)) = (start, end) else {
            return false;
        };
        let hour = now.hour() as f64 + now.minute() as f64 / 60.0;
        let matches_time = if (start - end).abs() < f64::EPSILON {
            false
        } else if start < end {
            hour >= start && hour < end
        } else {
            hour >= start || hour < end
        };
        if !matches_time {
            return false;
        }
    }
    true
}

fn parse_utc_hour(value: f64) -> Option<f64> {
    if !(0.0..=2400.0).contains(&value) {
        return None;
    }
    if value <= 24.0 {
        return Some(value);
    }
    let hours = (value / 100.0).floor();
    let minutes = value - hours * 100.0;
    if hours > 24.0 || minutes >= 60.0 {
        return None;
    }
    Some(hours + minutes / 60.0)
}

fn effective_input_rate(rates: Rates, hit_rate: f64, cache_write_every: f64) -> f64 {
    (1.0 - hit_rate) * rates.prompt
        + hit_rate * rates.cache_read
        + rates.cache_write / cache_write_every.max(1.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn endpoint(
        tag: &str,
        provider: &str,
        prompt: f64,
        cache_read: f64,
        completion: f64,
    ) -> EndpointOption {
        EndpointOption {
            tag: tag.to_string(),
            provider_name: provider.to_string(),
            quantization: Some("fp8".to_string()),
            prompt,
            completion,
            cache_read,
            cache_write: 0.0,
            discount: 0.0,
            context_length: Some(1_000_000),
            max_prompt_tokens: None,
            max_completion_tokens: None,
            status: 0,
            overrides: Vec::new(),
        }
    }

    fn fixed_time() -> chrono::DateTime<Utc> {
        chrono::DateTime::parse_from_rfc3339("2026-12-16T15:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    #[test]
    fn effective_cost_prefers_low_cache_read_at_high_hit_rate() {
        let expensive_cache = endpoint("expensive-cache", "A", 50.0e-9, 3.0e-9, 200.0e-9);
        let cheap_cache = endpoint("cheap-cache", "B", 62.0e-9, 1.0e-9, 300.0e-9);
        let now = fixed_time();
        let expensive_cost =
            effective_cost_per_token(&expensive_cache, 100_000, 0.96, 0.01, 80.0, &now);
        let cheap_cost = effective_cost_per_token(&cheap_cache, 100_000, 0.96, 0.01, 80.0, &now);
        assert!(cheap_cost < expensive_cost);
    }

    #[test]
    fn filter_respects_context_status_and_quantization() {
        let mut good = endpoint("good", "Good", 50.0e-9, 3.0e-9, 200.0e-9);
        good.context_length = Some(200_000);
        let mut wrong_quantization = endpoint("bad", "Bad", 10.0e-9, 1.0e-9, 100.0e-9);
        wrong_quantization.quantization = Some("fp16".to_string());
        let mut too_small = endpoint("small", "Small", 10.0e-9, 1.0e-9, 100.0e-9);
        too_small.context_length = Some(64_000);
        let endpoints = vec![good, wrong_quantization, too_small];
        let allowed = vec!["fp8".to_string()];
        let (filtered, use_quantization_filter) =
            filter_endpoints(&endpoints, Some(100_000), &allowed);
        assert!(use_quantization_filter);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].tag, "good");
    }

    #[test]
    fn filter_includes_quantization_exception_tags_with_unknown_precision() {
        assert_eq!(
            QUANTIZATION_EXCEPTION_TAGS,
            &["fireworks/spot/flex", "cloudflare", "baidu"]
        );
        let mut allowed = endpoint("allowed/fp8", "Allowed", 90.0e-9, 3.0e-9, 300.0e-9);
        allowed.quantization = Some("fp8".to_string());
        let mut relace = endpoint("relace/prime", "Relace", 20.0e-9, 0.0, 100.0e-9);
        relace.quantization = Some("unknown".to_string());
        let mut other_fireworks = endpoint("fireworks/spot", "Fireworks", 10.0e-9, 0.0, 100.0e-9);
        other_fireworks.quantization = Some("unknown".to_string());
        let mut spot_flex = endpoint("fireworks/spot/flex", "Fireworks", 37.5e-9, 0.0, 300.0e-9);
        spot_flex.quantization = Some("unknown".to_string());
        let mut cloudflare = endpoint("cloudflare", "Cloudflare", 75.0e-9, 0.1e-9, 300.0e-9);
        cloudflare.quantization = None;
        let mut cloudflare_fp16 = endpoint("cloudflare", "Cloudflare", 75.0e-9, 0.1e-9, 300.0e-9);
        cloudflare_fp16.quantization = Some("fp16".to_string());
        let mut baidu = endpoint("baidu", "Baidu", 15.0e-9, 0.3e-9, 60.0e-9);
        baidu.quantization = Some("unknown".to_string());
        let endpoints = vec![
            allowed,
            relace,
            other_fireworks,
            spot_flex,
            cloudflare,
            cloudflare_fp16,
            baidu,
        ];
        let allowed_quantizations = vec!["fp8".to_string()];
        let (filtered, use_quantization_filter) =
            filter_endpoints(&endpoints, Some(100_000), &allowed_quantizations);
        assert!(use_quantization_filter);
        let tags: Vec<&str> = filtered
            .iter()
            .map(|endpoint| endpoint.tag.as_str())
            .collect();
        assert_eq!(
            tags,
            vec!["allowed/fp8", "fireworks/spot/flex", "cloudflare", "baidu"]
        );
    }

    #[test]
    fn filter_allows_unknown_when_explicitly_configured() {
        let mut cloudflare = endpoint("cloudflare", "Cloudflare", 75.0e-9, 0.1e-9, 300.0e-9);
        cloudflare.quantization = None;
        let mut relace = endpoint("relace/prime", "Relace", 80.0e-9, 0.0, 300.0e-9);
        relace.quantization = Some("   ".to_string());
        let allowed = vec!["unknown".to_string()];
        let endpoints = [cloudflare, relace];
        let (filtered, use_quantization_filter) =
            filter_endpoints(&endpoints, Some(100_000), &allowed);
        assert!(use_quantization_filter);
        assert_eq!(
            filtered
                .iter()
                .map(|endpoint| endpoint.tag.as_str())
                .collect::<Vec<_>>(),
            vec!["cloudflare", "relace/prime"]
        );
    }

    #[test]
    fn filter_keeps_unknown_when_known_endpoint_is_unavailable() {
        let mut known = endpoint("known/fp8", "Known", 10.0e-9, 0.0, 300.0e-9);
        known.quantization = Some("fp8".to_string());
        known.status = -1;
        let mut relace = endpoint("relace/prime", "Relace", 80.0e-9, 0.0, 300.0e-9);
        relace.quantization = None;
        let allowed = vec!["unknown".to_string()];
        let endpoints = [known, relace];
        let (filtered, use_quantization_filter) =
            filter_endpoints(&endpoints, Some(100_000), &allowed);
        assert!(use_quantization_filter);
        assert_eq!(filtered[0].tag, "relace/prime");
    }
    #[test]
    fn parses_endpoint_pricing_and_overrides() {
        let value = json!({
            "data": {
                "endpoints": [
                    {
                        "tag": "a/fp8",
                        "provider_name": "A",
                        "quantization": " fp8 ",
                        "status": 0,
                        "pricing": {
                            "prompt": "0.00000005",
                            "completion": "0.0000002",
                            "input_cache_read": "0.000000001",
                            "overrides": [
                                {
                                    "utc_start": 100,
                                    "utc_end": 400,
                                    "prompt": "0.00000015"
                                }
                            ]
                        }
                    }
                ]
            }
        });
        let parsed = parse_endpoints(&value);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].quantization.as_deref(), Some("fp8"));
        let at_utc_midnight = chrono::DateTime::parse_from_rfc3339("2026-12-16T02:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let rates = rates_for(&parsed[0], 10_000, &at_utc_midnight);
        assert!((rates.prompt - 150e-9).abs() < 1e-18);
        let later = chrono::DateTime::parse_from_rfc3339("2026-12-16T05:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let rates = rates_for(&parsed[0], 10_000, &later);
        assert!((rates.prompt - 50e-9).abs() < 1e-18);
    }

    #[test]
    fn filter_returns_empty_when_no_endpoint_is_eligible() {
        let mut down = endpoint("down", "Down", 10.0e-9, 1.0e-9, 20.0e-9);
        down.status = -1;
        let mut small = endpoint("small", "Small", 10.0e-9, 1.0e-9, 20.0e-9);
        small.context_length = Some(1_000);
        let endpoints = vec![down, small];
        let allowed = vec!["fp8".to_string()];
        let (filtered, applied) = filter_endpoints(&endpoints, Some(100_000), &allowed);
        assert!(filtered.is_empty());
        assert!(!applied);
    }

    #[test]
    fn endpoint_discount_does_not_change_billed_rates() {
        let endpoint = &parse_endpoints(&json!({
            "data": {
                "endpoints": [{
                    "tag": "discount/test",
                    "provider_name": "Discounted",
                    "pricing": {
                        "prompt": "0.0000001",
                        "completion": "0.0000002",
                        "input_cache_read": "0.00000005",
                        "discount": 0.5
                    }
                }]
            }
        }))[0];
        assert_eq!(endpoint.discount, 0.5);
        let rates = rates_for(endpoint, 10_000, &fixed_time());
        assert!((rates.prompt - 100e-9).abs() < 1e-18);
        assert!((rates.completion - 200e-9).abs() < 1e-18);
        assert!((rates.cache_read - 50e-9).abs() < 1e-18);
    }

    #[test]
    fn utc_override_parses_hhmm_and_rejects_zero_length_window() {
        let at = |timestamp: &str| {
            chrono::DateTime::parse_from_rfc3339(timestamp)
                .unwrap()
                .with_timezone(&Utc)
        };
        let window = json!({"utc_start": 130, "utc_end": 230});
        assert!(utc_override_matches(&window, &at("2026-01-01T01:45:00Z")));
        assert!(!utc_override_matches(&window, &at("2026-01-01T02:45:00Z")));
        let zero_length = json!({"utc_start": 100, "utc_end": 100});
        assert!(!utc_override_matches(
            &zero_length,
            &at("2026-01-01T01:30:00Z")
        ));
    }

    #[test]
    fn malformed_utc_override_constraints_do_not_match() {
        let at = chrono::DateTime::parse_from_rfc3339("2026-01-01T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        for override_value in [
            json!({"utc_start": 100}),
            json!({"utc_end": 400}),
            json!({"utc_start": 100, "utc_end": 2360}),
            json!({"utc_days": "monday"}),
            json!({"utc_days": ["monday"], "utc_start": 100}),
        ] {
            assert!(!utc_override_matches(&override_value, &at));
        }
    }
}
