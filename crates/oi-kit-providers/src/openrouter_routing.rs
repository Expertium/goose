use crate::openrouter_state_store::{read_private_file, write_private_atomic};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::api_client::ApiClient;
use crate::conversation::token_usage::ProviderUsage;
use crate::openrouter_pricing::{
    cold_switch_penalty, effective_cost_per_token, effective_quantization, filter_endpoints,
    has_allowed_quantization, is_quantization_exception, parse_endpoints, EndpointOption,
};

pub const DEFAULT_HIT_RATE: f64 = 0.96;
pub const DEFAULT_OUTPUT_INPUT_FRACTION: f64 = 0.01;
pub const DEFAULT_CACHE_WRITE_EVERY: f64 = 80.0;
pub const DEFAULT_PROMPT_TOKENS: u64 = 100_000;
pub const DEFAULT_REMAINING_REQUESTS: f64 = 20.0;
pub const DEFAULT_SWITCH_SAFETY_FACTOR: f64 = 1.5;
pub const DEFAULT_MIN_RELATIVE_GAIN: f64 = 0.05;
pub const DEFAULT_SWITCH_COOLDOWN_SECS: u64 = 900;
pub const DEFAULT_PRICE_TTL_SECS: u64 = 600;
pub const DEFAULT_IDLE_RESET_SECS: u64 = 3600;
pub const DEFAULT_DEGRADED_SECS: u64 = 600;
pub const DEFAULT_FALLBACK_THRESHOLD: u32 = 2;
pub const DEFAULT_MAX_ORDER_ENDPOINTS: usize = 5;
pub const DEFAULT_MAX_COMPLETION_TOKENS_CAP: u64 = 32_768;
pub const SESSION_RETENTION_SECS: u64 = 7 * 24 * 60 * 60;

static PERSIST_FILE_LOCK: Mutex<()> = Mutex::new(());
static NEXT_ATTEMPT_ID: AtomicU64 = AtomicU64::new(1);
const NEGATIVE_ENDPOINT_TTL_SECS: u64 = 60;
const USAGE_PERSIST_INTERVAL_SECS: u64 = 1;
const ALLOWED_QUANTIZATIONS: &[&str] = &["fp4", "mxfp4", "nvfp4", "fp6", "fp8", "mxfp8", "int8"];

pub fn routing_enabled_from_env() -> bool {
    match std::env::var("OPENROUTER_ROUTING") {
        Ok(value) => !matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "disabled" | "no"
        ),
        Err(_) => true,
    }
}

fn env_f64(name: &str, default: f64) -> f64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value >= 0.0)
        .unwrap_or(default)
}

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(default)
}

fn env_usize(name: &str, default: usize) -> usize {
    env_u64(name, default as u64) as usize
}

#[derive(Clone, Debug)]
pub struct OpenRouterRoutingConfig {
    pub default_hit_rate: f64,
    pub default_output_input_fraction: f64,
    pub cache_write_every: f64,
    pub default_prompt_tokens: u64,
    pub expected_remaining_requests: f64,
    pub switch_safety_factor: f64,
    pub min_relative_gain: f64,
    pub switch_cooldown_secs: u64,
    pub price_ttl_secs: u64,
    pub idle_reset_secs: u64,
    pub degraded_secs: u64,
    pub fallback_threshold: u32,
    pub max_order_endpoints: usize,
    pub quantizations: Vec<String>,
    pub max_completion_tokens_cap: Option<u64>,
}

impl Default for OpenRouterRoutingConfig {
    fn default() -> Self {
        Self {
            default_hit_rate: DEFAULT_HIT_RATE,
            default_output_input_fraction: DEFAULT_OUTPUT_INPUT_FRACTION,
            cache_write_every: DEFAULT_CACHE_WRITE_EVERY,
            default_prompt_tokens: DEFAULT_PROMPT_TOKENS,
            expected_remaining_requests: DEFAULT_REMAINING_REQUESTS,
            switch_safety_factor: DEFAULT_SWITCH_SAFETY_FACTOR,
            min_relative_gain: DEFAULT_MIN_RELATIVE_GAIN,
            switch_cooldown_secs: DEFAULT_SWITCH_COOLDOWN_SECS,
            price_ttl_secs: DEFAULT_PRICE_TTL_SECS,
            idle_reset_secs: DEFAULT_IDLE_RESET_SECS,
            degraded_secs: DEFAULT_DEGRADED_SECS,
            fallback_threshold: DEFAULT_FALLBACK_THRESHOLD,
            max_order_endpoints: DEFAULT_MAX_ORDER_ENDPOINTS,
            max_completion_tokens_cap: Some(DEFAULT_MAX_COMPLETION_TOKENS_CAP),
            quantizations: ALLOWED_QUANTIZATIONS
                .iter()
                .map(|value| value.to_string())
                .collect(),
        }
    }
}

impl OpenRouterRoutingConfig {
    pub fn from_env() -> Self {
        let mut config = Self::default();
        config.default_hit_rate =
            env_f64("OPENROUTER_ROUTING_HIT_RATE", config.default_hit_rate).clamp(0.0, 0.999);
        config.default_output_input_fraction = env_f64(
            "OPENROUTER_ROUTING_OUTPUT_INPUT_FRACTION",
            config.default_output_input_fraction,
        )
        .clamp(0.0001, 0.5);
        config.expected_remaining_requests = env_f64(
            "OPENROUTER_ROUTING_HORIZON",
            config.expected_remaining_requests,
        )
        .max(1.0);
        config.switch_safety_factor = env_f64(
            "OPENROUTER_ROUTING_SAFETY_FACTOR",
            config.switch_safety_factor,
        )
        .max(1.0);
        config.min_relative_gain = env_f64(
            "OPENROUTER_ROUTING_MIN_RELATIVE_GAIN",
            config.min_relative_gain,
        )
        .clamp(0.0, 1.0);
        config.switch_cooldown_secs = env_u64(
            "OPENROUTER_ROUTING_COOLDOWN_SECS",
            config.switch_cooldown_secs,
        );
        config.price_ttl_secs =
            env_u64("OPENROUTER_ROUTING_PRICE_TTL_SECS", config.price_ttl_secs).max(1);
        config.idle_reset_secs =
            env_u64("OPENROUTER_ROUTING_IDLE_RESET_SECS", config.idle_reset_secs);
        config.degraded_secs = env_u64("OPENROUTER_ROUTING_DEGRADED_SECS", config.degraded_secs);
        config.fallback_threshold = env_u64(
            "OPENROUTER_ROUTING_FALLBACK_THRESHOLD",
            config.fallback_threshold as u64,
        )
        .max(1) as u32;
        config.max_order_endpoints = env_usize(
            "OPENROUTER_ROUTING_MAX_ORDER_ENDPOINTS",
            config.max_order_endpoints,
        )
        .max(1);
        let configured_cap = env_u64(
            "OPENROUTER_ROUTING_MAX_COMPLETION_TOKENS",
            DEFAULT_MAX_COMPLETION_TOKENS_CAP,
        );
        config.max_completion_tokens_cap = (configured_cap > 0).then_some(configured_cap);
        if let Ok(raw) = std::env::var("OPENROUTER_ROUTING_QUANTIZATIONS") {
            let parsed: Vec<String> = raw
                .split(',')
                .map(|value| value.trim().to_ascii_lowercase())
                .filter(|value| !value.is_empty())
                .collect();
            if !parsed.is_empty() {
                config.quantizations = parsed;
            }
        }
        config
    }
}

#[derive(Clone, Debug)]
pub struct ProviderRoutingDecision {
    pub provider: Value,
    pub max_completion_tokens: Option<u64>,
    pub attempt_id: Option<u64>,
}

#[derive(Clone, Debug)]
struct PendingMissedSavings {
    candidate: String,
    amount: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
struct SessionRoute {
    home_tag: Option<String>,
    home_provider: Option<String>,
    chosen_at: u64,
    last_request_at: u64,
    last_switch_at: u64,
    requests: u64,
    last_prompt_tokens: Option<u64>,
    observed_hit_rate: Option<f64>,
    observed_output_fraction: Option<f64>,
    last_served_provider: Option<String>,
    fallback_count: u32,
    failures: u32,
    #[serde(default)]
    missed_savings: f64,
    #[serde(default)]
    missed_savings_candidate: Option<String>,
    #[serde(skip)]
    pending_missed_savings: BTreeMap<u64, PendingMissedSavings>,
    #[serde(default)]
    degraded_until: HashMap<String, u64>,
    #[serde(default)]
    last_decision: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
struct RoutingState {
    sessions: HashMap<String, SessionRoute>,
}

#[derive(Clone, Debug)]
struct CachedEndpoints {
    fetched_at: u64,
    endpoints: Vec<EndpointOption>,
    failed: bool,
}

pub struct OpenRouterRouting {
    config: OpenRouterRoutingConfig,
    state: Mutex<RoutingState>,
    last_usage_persist_at: AtomicU64,
    state_path: Option<PathBuf>,
    endpoints_cache: tokio::sync::Mutex<HashMap<String, CachedEndpoints>>,
}

impl OpenRouterRouting {
    pub fn new(config: OpenRouterRoutingConfig, state_path: Option<PathBuf>) -> Self {
        let state = state_path
            .as_deref()
            .and_then(read_private_file)
            .and_then(|text| serde_json::from_str::<RoutingState>(&text).ok())
            .unwrap_or_default();
        Self {
            config,
            state: Mutex::new(state),
            last_usage_persist_at: AtomicU64::new(0),
            state_path,
            endpoints_cache: tokio::sync::Mutex::new(HashMap::new()),
        }
    }

    pub fn config(&self) -> &OpenRouterRoutingConfig {
        &self.config
    }

    pub async fn provider_block(
        &self,
        api_client: &ApiClient,
        model_name: &str,
        session_id: &str,
        existing_provider: Option<&Value>,
    ) -> Option<ProviderRoutingDecision> {
        if session_id.is_empty()
            || model_name.is_empty()
            || model_name.ends_with(":free")
            || has_explicit_provider_constraints(existing_provider)
        {
            return None;
        }

        let endpoints = match tokio::time::timeout(
            Duration::from_secs(5),
            self.fetch_endpoints(api_client, model_name),
        )
        .await
        {
            Ok(Ok(endpoints)) if !endpoints.is_empty() => endpoints,
            Ok(Ok(_)) => return None,
            _ => {
                let now = now_secs();
                let mut cache = self.endpoints_cache.lock().await;
                match cache.get(model_name).cloned() {
                    Some(mut cached) if !cached.endpoints.is_empty() => {
                        cached.fetched_at = now;
                        cached.failed = true;
                        let endpoints = cached.endpoints.clone();
                        cache.insert(model_name.to_string(), cached);
                        endpoints
                    }
                    _ => {
                        cache.insert(
                            model_name.to_string(),
                            CachedEndpoints {
                                fetched_at: now,
                                endpoints: Vec::new(),
                                failed: true,
                            },
                        );
                        return None;
                    }
                }
            }
        };

        self.decide_provider_block(
            session_id,
            model_name,
            &endpoints,
            existing_provider,
            Utc::now(),
        )
    }

    async fn fetch_endpoints(
        &self,
        api_client: &ApiClient,
        model_name: &str,
    ) -> anyhow::Result<Vec<EndpointOption>> {
        let now = now_secs();
        let cached = self.endpoints_cache.lock().await.get(model_name).cloned();
        if let Some(cached) = &cached {
            let ttl = if cached.failed {
                self.config.price_ttl_secs.min(NEGATIVE_ENDPOINT_TTL_SECS)
            } else {
                self.config.price_ttl_secs
            };
            if now.saturating_sub(cached.fetched_at) < ttl {
                return Ok(cached.endpoints.clone());
            }
        }

        let base_model = model_name.split(':').next().unwrap_or(model_name);
        let path = format!("api/v1/models/{base_model}/endpoints");
        let response = api_client.request(&path).response_get().await;
        let endpoints = match response {
            Ok(response) => response
                .json::<Value>()
                .await
                .map(|value| parse_endpoints(&value))
                .unwrap_or_default(),
            Err(_) => Vec::new(),
        };

        if !endpoints.is_empty() {
            self.endpoints_cache.lock().await.insert(
                model_name.to_string(),
                CachedEndpoints {
                    fetched_at: now,
                    endpoints: endpoints.clone(),
                    failed: false,
                },
            );
            return Ok(endpoints);
        }

        if let Some(mut cached) = cached {
            cached.fetched_at = now;
            cached.failed = true;
            let endpoints = cached.endpoints.clone();
            self.endpoints_cache
                .lock()
                .await
                .insert(model_name.to_string(), cached);
            return Ok(endpoints);
        }
        self.endpoints_cache.lock().await.insert(
            model_name.to_string(),
            CachedEndpoints {
                fetched_at: now,
                endpoints: Vec::new(),
                failed: true,
            },
        );
        Ok(Vec::new())
    }

    fn candidate_delta(&self, home_cost_per_token: f64, candidate_cost: f64) -> Option<f64> {
        let per_token_delta = home_cost_per_token - candidate_cost;
        if per_token_delta <= 0.0 {
            return None;
        }
        let relative_gain = if home_cost_per_token > 0.0 {
            per_token_delta / home_cost_per_token
        } else {
            1.0
        };
        (relative_gain >= self.config.min_relative_gain).then_some(per_token_delta)
    }

    #[allow(clippy::too_many_arguments)]
    fn should_switch(
        &self,
        candidate: &EndpointOption,
        per_token_delta: f64,
        prompt_tokens: u64,
        hit_rate: f64,
        now: &chrono::DateTime<Utc>,
        last_switch_at: u64,
        now_s: u64,
        missed_savings: f64,
    ) -> bool {
        let cooldown_ok = last_switch_at == 0
            || now_s.saturating_sub(last_switch_at) >= self.config.switch_cooldown_secs;
        if !cooldown_ok {
            return false;
        }
        let tokens = (prompt_tokens as f64).max(1.0);
        let benefit = self.config.expected_remaining_requests * per_token_delta * tokens;
        let penalty = cold_switch_penalty(candidate, tokens, hit_rate, now)
            * self.config.switch_safety_factor;
        benefit >= penalty || missed_savings >= penalty
    }

    fn decide_provider_block(
        &self,
        session_id: &str,
        model_name: &str,
        endpoints: &[EndpointOption],
        existing_provider: Option<&Value>,
        now: chrono::DateTime<Utc>,
    ) -> Option<ProviderRoutingDecision> {
        if has_explicit_provider_constraints(existing_provider) {
            return None;
        }
        let now_s = now.timestamp().max(0) as u64;
        let key = route_key(session_id, model_name);
        let mut state = self.state.lock().expect("routing state mutex poisoned");
        state.sessions.retain(|candidate, route| {
            candidate == &key
                || now_s.saturating_sub(route.last_request_at) <= SESSION_RETENTION_SECS
        });

        let prompt_tokens = state
            .sessions
            .get(&key)
            .and_then(|route| route.last_prompt_tokens)
            .unwrap_or(self.config.default_prompt_tokens);
        let (pool, use_quantization_filter) =
            filter_endpoints(endpoints, Some(prompt_tokens), &self.config.quantizations);

        let route = state.sessions.entry(key).or_default();
        route
            .degraded_until
            .retain(|_, degraded_until| *degraded_until > now_s);

        if route.home_tag.is_some()
            && route.last_request_at > 0
            && now_s.saturating_sub(route.last_request_at) > self.config.idle_reset_secs
        {
            route.home_tag = None;
            route.home_provider = None;
            route.fallback_count = 0;
            route.failures = 0;
            clear_missed_savings(route);
            route.degraded_until.clear();
        }

        let hit_rate = route
            .observed_hit_rate
            .unwrap_or(self.config.default_hit_rate)
            .clamp(0.0, 0.995);
        let output_fraction = route
            .observed_output_fraction
            .unwrap_or(self.config.default_output_input_fraction)
            .clamp(0.0001, 0.5);

        let mut ranked: Vec<(&EndpointOption, f64)> = pool
            .iter()
            .filter_map(|endpoint| {
                let cost = effective_cost_per_token(
                    endpoint,
                    prompt_tokens,
                    hit_rate,
                    output_fraction,
                    self.config.cache_write_every,
                    &now,
                );
                cost.is_finite().then_some((*endpoint, cost))
            })
            .collect();
        ranked.sort_by(|a, b| {
            a.1.partial_cmp(&b.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.tag.cmp(&b.0.tag))
        });
        let fallback = *ranked.first()?;

        let degraded: Vec<String> = route.degraded_until.keys().cloned().collect();
        let is_degraded = |tag: &str| degraded.iter().any(|candidate| candidate == tag);
        let best_healthy = ranked
            .iter()
            .find(|(endpoint, _)| !is_degraded(&endpoint.tag))
            .copied()
            .unwrap_or(fallback);

        let home_snapshot = route.home_tag.as_ref().and_then(|home_tag| {
            ranked
                .iter()
                .find(|(endpoint, _)| &endpoint.tag == home_tag)
                .map(|(endpoint, cost)| (*endpoint, *cost))
        });

        let (decision, pending_missed_savings) = match (route.home_tag.clone(), home_snapshot) {
            (None, _) => (Some(("new_session", best_healthy)), None),
            (Some(tag), None) if tag != best_healthy.0.tag => {
                (Some(("home_missing", best_healthy)), None)
            }
            (Some(tag), Some(_)) if is_degraded(&tag) && tag != best_healthy.0.tag => {
                (Some(("home_degraded", best_healthy)), None)
            }
            (Some(tag), Some((_, home_cost))) if tag != best_healthy.0.tag => {
                match self.candidate_delta(home_cost, best_healthy.1) {
                    Some(per_token_delta) => {
                        if route.missed_savings_candidate.as_deref()
                            != Some(best_healthy.0.tag.as_str())
                        {
                            route.missed_savings = 0.0;
                            route.pending_missed_savings.clear();
                            route.missed_savings_candidate = Some(best_healthy.0.tag.clone());
                        }
                        let tokens = (prompt_tokens as f64).max(1.0);
                        let switch = self.should_switch(
                            best_healthy.0,
                            per_token_delta,
                            prompt_tokens,
                            hit_rate,
                            &now,
                            route.last_switch_at,
                            now_s,
                            route.missed_savings,
                        );
                        let pending = (!switch).then(|| PendingMissedSavings {
                            candidate: best_healthy.0.tag.clone(),
                            amount: per_token_delta * tokens,
                        });
                        (switch.then_some(("cheaper", best_healthy)), pending)
                    }
                    None => {
                        clear_missed_savings(route);
                        (None, None)
                    }
                }
            }
            _ => {
                clear_missed_savings(route);
                (None, None)
            }
        };
        let reason = match decision {
            Some((reason, (endpoint, _))) => {
                set_home(route, endpoint, now_s);
                reason
            }
            None => "stay",
        };
        let attempt_id = pending_missed_savings.map(|pending| {
            if route.pending_missed_savings.len() >= 64 {
                if let Some(oldest) = route.pending_missed_savings.keys().next().copied() {
                    route.pending_missed_savings.remove(&oldest);
                }
            }
            let id = NEXT_ATTEMPT_ID.fetch_add(1, Ordering::Relaxed);
            route.pending_missed_savings.insert(id, pending);
            id
        });

        route.last_request_at = now_s;
        let home_tag = route
            .home_tag
            .clone()
            .unwrap_or_else(|| fallback.0.tag.clone());
        let home_provider = route
            .home_provider
            .clone()
            .unwrap_or_else(|| fallback.0.provider_name.clone());

        let home_endpoint = ranked
            .iter()
            .find(|(endpoint, _)| endpoint.tag == home_tag)
            .map(|(endpoint, _)| *endpoint)
            .unwrap_or(fallback.0);
        let mut ordered_tags = Vec::new();
        ordered_tags.push(home_endpoint.tag.clone());
        for (endpoint, _) in ranked
            .iter()
            .filter(|(endpoint, _)| !is_degraded(&endpoint.tag))
        {
            if !ordered_tags.contains(&endpoint.tag) {
                ordered_tags.push(endpoint.tag.clone());
            }
        }
        for (endpoint, _) in &ranked {
            if !ordered_tags.contains(&endpoint.tag) {
                ordered_tags.push(endpoint.tag.clone());
            }
        }
        let has_extra_quantization = use_quantization_filter
            && pool
                .iter()
                .any(|endpoint| !has_allowed_quantization(endpoint, &self.config.quantizations));
        if !has_extra_quantization {
            ordered_tags.truncate(self.config.max_order_endpoints);
        } else {
            let is_exception = |tag: &str| {
                !is_degraded(tag)
                    && pool
                        .iter()
                        .any(|endpoint| endpoint.tag == tag && is_quantization_exception(endpoint))
            };
            let home_tag = ordered_tags.first().cloned();
            let exception_count = ordered_tags
                .iter()
                .filter(|tag| is_exception(tag) && Some(*tag) != home_tag.as_ref())
                .count()
                .min(self.config.max_order_endpoints.saturating_sub(1));
            let mut kept_exceptions = 0;
            let mut regular_slots = self
                .config
                .max_order_endpoints
                .saturating_sub(1)
                .saturating_sub(exception_count);
            let mut kept_home = false;
            ordered_tags.retain(|tag| {
                if !kept_home {
                    kept_home = true;
                    true
                } else if is_exception(tag) {
                    let keep = kept_exceptions < exception_count;
                    kept_exceptions += usize::from(keep);
                    keep
                } else if regular_slots > 0 {
                    regular_slots -= 1;
                    true
                } else {
                    false
                }
            });
        }

        route.last_decision = Some(
            json!({
                "reason": reason,
                "home": home_tag,
                "provider": home_provider,
                "requests": route.requests,
            })
            .to_string(),
        );
        drop(state);
        self.persist_throttled();

        let mut block = Map::new();
        block.insert("order".to_string(), json!(ordered_tags));
        block.insert("sort".to_string(), json!("price"));
        block.insert("allow_fallbacks".to_string(), json!(true));
        if use_quantization_filter {
            let mut requested_quantizations = self.config.quantizations.clone();
            for endpoint in &pool {
                if !has_allowed_quantization(endpoint, &self.config.quantizations) {
                    let quantization = effective_quantization(endpoint);
                    if !requested_quantizations
                        .iter()
                        .any(|value| value == quantization)
                    {
                        requested_quantizations.push(quantization.to_string());
                    }
                }
            }
            let extra_quantizations: Vec<&str> = requested_quantizations
                .iter()
                .filter(|quantization| !self.config.quantizations.contains(*quantization))
                .map(String::as_str)
                .collect();
            if !extra_quantizations.is_empty() {
                if !pool
                    .iter()
                    .any(|endpoint| has_allowed_quantization(endpoint, &self.config.quantizations))
                {
                    block.insert("allow_fallbacks".to_string(), json!(false));
                }
                let ignored: Vec<String> = endpoints
                    .iter()
                    .filter(|endpoint| {
                        !is_quantization_exception(endpoint)
                            && extra_quantizations.iter().any(|quantization| {
                                *quantization == effective_quantization(endpoint)
                            })
                    })
                    .map(|endpoint| endpoint.tag.clone())
                    .collect();
                if !ignored.is_empty() {
                    block.insert("ignore".to_string(), json!(ignored));
                }
            }
            block.insert("quantizations".to_string(), json!(requested_quantizations));
        }
        let max_completion_tokens = match (
            home_endpoint.max_completion_tokens,
            self.config.max_completion_tokens_cap,
        ) {
            (Some(endpoint_max), cap) => {
                Some(cap.map_or(endpoint_max, |cap| endpoint_max.min(cap)))
            }
            (None, _) => None,
        };
        Some(ProviderRoutingDecision {
            provider: Value::Object(block),
            max_completion_tokens,
            attempt_id,
        })
    }

    pub fn record_usage(&self, session_id: &str, model_name: &str, usage: &ProviderUsage) {
        self.record_usage_for_attempt(session_id, model_name, None, usage);
    }

    pub fn record_usage_for_attempt(
        &self,
        session_id: &str,
        model_name: &str,
        attempt_id: Option<u64>,
        usage: &ProviderUsage,
    ) {
        if session_id.is_empty() || model_name.is_empty() {
            return;
        }
        let now_s = now_secs();
        let key = route_key(session_id, model_name);
        let provider_name = usage
            .additional_data
            .as_ref()
            .and_then(|data| data.get("provider"))
            .and_then(Value::as_str)
            .map(|value| value.to_string());

        let mut state = self.state.lock().expect("routing state mutex poisoned");
        let route = state.sessions.entry(key).or_default();

        let mut served_fallback = false;
        if let Some(provider_name) = provider_name {
            let home_provider = route.home_provider.clone();
            served_fallback = home_provider
                .as_ref()
                .is_some_and(|home| !home.eq_ignore_ascii_case(&provider_name));
            if served_fallback {
                route.fallback_count = route.fallback_count.saturating_add(1);
                if route.fallback_count >= self.config.fallback_threshold {
                    self.degrade_home(route, now_s);
                }
            } else if home_provider.is_some() {
                route.fallback_count = 0;
                route.failures = 0;
            }
            route.last_served_provider = Some(provider_name);
        }
        let pending = attempt_id.and_then(|id| route.pending_missed_savings.remove(&id));
        if !served_fallback {
            if let Some(pending) = pending {
                if route.missed_savings_candidate.as_deref() == Some(pending.candidate.as_str()) {
                    route.missed_savings += pending.amount;
                }
            }
        }

        if let Some(input_tokens) = usage.usage.input_tokens.filter(|value| *value > 0) {
            let was_first = route.requests == 0;
            route.requests = route.requests.saturating_add(1);
            route.last_prompt_tokens = Some(input_tokens as u64);

            let cached = usage.usage.cache_read_input_tokens.unwrap_or(0).max(0) as f64;
            let hit_fraction = (cached / input_tokens as f64).clamp(0.0, 1.0);
            route.observed_hit_rate = Some(if was_first {
                self.config.default_hit_rate
            } else {
                route
                    .observed_hit_rate
                    .unwrap_or(self.config.default_hit_rate)
                    * 0.75
                    + hit_fraction * 0.25
            });

            let output_tokens = usage.usage.output_tokens.unwrap_or(0).max(0) as f64;
            let output_fraction = (output_tokens / input_tokens as f64).clamp(0.0001, 0.5);
            route.observed_output_fraction = Some(match route.observed_output_fraction {
                Some(previous) => previous * 0.75 + output_fraction * 0.25,
                None => output_fraction,
            });
        }
        drop(state);
        self.persist_throttled();
    }

    pub fn record_failure(&self, session_id: &str, model_name: &str) {
        self.record_failure_for_attempt(session_id, model_name, None);
    }

    pub fn record_failure_for_attempt(
        &self,
        session_id: &str,
        model_name: &str,
        attempt_id: Option<u64>,
    ) {
        if session_id.is_empty() || model_name.is_empty() {
            return;
        }
        let now_s = now_secs();
        let key = route_key(session_id, model_name);
        let mut state = self.state.lock().expect("routing state mutex poisoned");
        let route = state.sessions.entry(key).or_default();
        route.failures = route.failures.saturating_add(1);
        if let Some(id) = attempt_id {
            route.pending_missed_savings.remove(&id);
        }
        if route.failures >= self.config.fallback_threshold {
            self.degrade_home(route, now_s);
        }
        drop(state);
        self.persist();
    }

    pub fn discard_attempt(&self, session_id: &str, model_name: &str, attempt_id: Option<u64>) {
        let Some(attempt_id) = attempt_id else {
            return;
        };
        if session_id.is_empty() || model_name.is_empty() {
            return;
        }
        let key = route_key(session_id, model_name);
        let mut state = self.state.lock().expect("routing state mutex poisoned");
        if let Some(route) = state.sessions.get_mut(&key) {
            route.pending_missed_savings.remove(&attempt_id);
        }
    }
    pub fn pending_attempt_guard(
        self: &Arc<Self>,
        session_id: &str,
        model_name: &str,
        attempt_id: Option<u64>,
    ) -> PendingAttemptGuard {
        PendingAttemptGuard {
            routing: Arc::clone(self),
            session_id: session_id.to_string(),
            model_name: model_name.to_string(),
            attempt_id,
        }
    }

    fn degrade_home(&self, route: &mut SessionRoute, now_s: u64) {
        let Some(home_tag) = route.home_tag.take() else {
            return;
        };
        route
            .degraded_until
            .insert(home_tag, now_s + self.config.degraded_secs);
        route.home_provider = None;
        route.fallback_count = 0;
        route.failures = 0;
        route.last_switch_at = now_s;
        clear_missed_savings(route);
    }

    fn persist_throttled(&self) {
        let now = now_secs();
        let last = self.last_usage_persist_at.load(Ordering::Relaxed);
        if last != 0 && now.saturating_sub(last) < USAGE_PERSIST_INTERVAL_SECS {
            return;
        }
        self.persist();
        self.last_usage_persist_at.store(now, Ordering::Relaxed);
    }

    fn persist(&self) {
        let Some(path) = &self.state_path else {
            return;
        };
        let _persist_guard = PERSIST_FILE_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut snapshot = {
            let state = self.state.lock().expect("routing state mutex poisoned");
            state.clone()
        };
        if let Some(disk) = read_private_file(path)
            .and_then(|text| serde_json::from_str::<RoutingState>(&text).ok())
        {
            for (key, mut route) in disk.sessions {
                match snapshot.sessions.get_mut(&key) {
                    Some(local) if route.last_request_at > local.last_request_at => {
                        if local.missed_savings_candidate.is_some()
                            && local.missed_savings_candidate == route.missed_savings_candidate
                        {
                            route.missed_savings = route.missed_savings.max(local.missed_savings);
                        }
                        route.pending_missed_savings = local.pending_missed_savings.clone();
                        *local = route;
                    }
                    Some(local) => {
                        if local.missed_savings_candidate.is_some()
                            && local.missed_savings_candidate == route.missed_savings_candidate
                        {
                            local.missed_savings = local.missed_savings.max(route.missed_savings);
                        }
                    }
                    None => {
                        snapshot.sessions.insert(key, route);
                    }
                }
            }
        }
        let Ok(bytes) = serde_json::to_vec_pretty(&snapshot) else {
            return;
        };
        let _ = write_private_atomic(path, &bytes);
    }
}

pub struct PendingAttemptGuard {
    routing: Arc<OpenRouterRouting>,
    session_id: String,
    model_name: String,
    attempt_id: Option<u64>,
}
impl Drop for PendingAttemptGuard {
    fn drop(&mut self) {
        self.routing
            .discard_attempt(&self.session_id, &self.model_name, self.attempt_id);
    }
}

fn has_explicit_provider_constraints(existing_provider: Option<&Value>) -> bool {
    existing_provider
        .and_then(Value::as_object)
        .is_some_and(|block| !block.is_empty())
}

fn route_key(session_id: &str, model_name: &str) -> String {
    format!("{session_id}::{model_name}")
}

fn set_home(route: &mut SessionRoute, endpoint: &EndpointOption, now_s: u64) {
    route.home_tag = Some(endpoint.tag.clone());
    route.home_provider = Some(endpoint.provider_name.clone());
    route.chosen_at = now_s;
    route.last_switch_at = now_s;
    route.fallback_count = 0;
    route.failures = 0;
    clear_missed_savings(route);
}

fn clear_missed_savings(route: &mut SessionRoute) {
    route.missed_savings = 0.0;
    route.missed_savings_candidate = None;
    route.pending_missed_savings.clear();
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation::token_usage::Usage;
    use serde_json::json;

    fn usage_with_provider(
        provider: Option<&str>,
        prompt_tokens: u64,
        hit_rate: f64,
        output_tokens: i64,
    ) -> ProviderUsage {
        ProviderUsage {
            additional_data: provider.map(|provider| {
                [("provider".to_string(), Value::String(provider.to_string()))]
                    .into_iter()
                    .collect()
            }),
            ..ProviderUsage::new(
                "m".to_string(),
                Usage::new(Some(prompt_tokens as i64), Some(output_tokens), None)
                    .with_cache_tokens(Some((prompt_tokens as f64 * hit_rate) as i64), None),
            )
        }
    }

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
        let endpoints = vec![
            endpoint("expensive-cache", "A", 50.0e-9, 3.0e-9, 200.0e-9),
            endpoint("cheap-cache", "B", 62.0e-9, 1.0e-9, 300.0e-9),
        ];
        let routing = OpenRouterRouting::new(OpenRouterRoutingConfig::default(), None);
        let block = routing
            .decide_provider_block("session", "model", &endpoints, None, fixed_time())
            .unwrap()
            .provider;
        assert_eq!(block["order"][0], json!("cheap-cache"));
        assert_eq!(block["order"][1], json!("expensive-cache"));
        assert_eq!(block["allow_fallbacks"], json!(true));
        for constraints in [json!({"only": ["A"]}), json!({"allow_fallbacks": false})] {
            assert!(routing
                .decide_provider_block(
                    "session",
                    "model",
                    &endpoints,
                    Some(&constraints),
                    fixed_time()
                )
                .is_none());
        }
    }

    #[test]
    fn mid_session_switch_needs_payback_against_cold_cache_penalty() {
        let routing = OpenRouterRouting::new(OpenRouterRoutingConfig::default(), None);
        let expensive = endpoint("old", "Old", 50.0e-9, 3.0e-9, 300.0e-9);
        let slightly_better = endpoint("new", "New", 50.0e-9, 1.5e-9, 300.0e-9);
        {
            let mut state = routing.state.lock().unwrap();
            state.sessions.insert(
                route_key("s", "m"),
                SessionRoute {
                    home_tag: Some("old".to_string()),
                    home_provider: Some("Old".to_string()),
                    last_prompt_tokens: Some(150_000),
                    observed_hit_rate: Some(0.96),
                    last_switch_at: 1,
                    ..Default::default()
                },
            );
        }
        let block = routing
            .decide_provider_block(
                "s",
                "m",
                &[expensive.clone(), slightly_better.clone()],
                None,
                fixed_time(),
            )
            .unwrap()
            .provider;
        assert_eq!(block["order"][0], json!("old"));

        let much_better = endpoint("new", "New", 50.0e-9, 0.1e-9, 200.0e-9);
        let block = routing
            .decide_provider_block("s", "m", &[expensive, much_better], None, fixed_time())
            .unwrap()
            .provider;
        assert_eq!(block["order"][0], json!("new"));
    }

    type LockInSetup = (
        OpenRouterRouting,
        chrono::DateTime<Utc>,
        [EndpointOption; 2],
        f64,
    );
    fn locked_in_setup(sessions: &[&str]) -> LockInSetup {
        let routing = OpenRouterRouting::new(OpenRouterRoutingConfig::default(), None);
        let time = fixed_time();
        let tokens = 150_000;
        let hit_rate = 0.96;
        let old = endpoint("old", "Old", 50.0e-9, 3.0e-9, 300.0e-9);
        let cheaper = endpoint("new", "New", 50.0e-9, 1.5e-9, 300.0e-9);
        let cost = |endpoint: &EndpointOption| {
            effective_cost_per_token(
                endpoint,
                tokens,
                hit_rate,
                routing.config.default_output_input_fraction,
                routing.config.cache_write_every,
                &time,
            )
        };
        let per_request_savings = (cost(&old) - cost(&cheaper)) * tokens as f64;
        {
            let mut state = routing.state.lock().unwrap();
            for session in sessions {
                state.sessions.insert(
                    route_key(session, "m"),
                    SessionRoute {
                        home_tag: Some("old".to_string()),
                        home_provider: Some("Old".to_string()),
                        last_prompt_tokens: Some(tokens),
                        observed_hit_rate: Some(hit_rate),
                        last_request_at: time.timestamp() as u64,
                        last_switch_at: 1,
                        ..Default::default()
                    },
                );
            }
        }
        (routing, time, [old, cheaper], per_request_savings)
    }
    #[test]
    fn accumulated_missed_savings_breaks_suboptimal_home_lock_in() {
        let (routing, time, endpoints, per_request_savings) = locked_in_setup(&["s"]);
        let tokens = 150_000;
        let hit_rate = 0.96;
        let slightly_better = endpoints[1].clone();
        let threshold = cold_switch_penalty(&slightly_better, tokens as f64, hit_rate, &time)
            * routing.config.switch_safety_factor;
        assert!(per_request_savings > 0.0);
        assert!(
            routing.config.expected_remaining_requests * per_request_savings < threshold,
            "the legacy payback rule must remain locked in for this long session"
        );
        let requests_before_switch = (threshold / per_request_savings).ceil() as usize;
        assert!(requests_before_switch > 1);
        let home_usage = usage_with_provider(Some("Old"), tokens, hit_rate, 1_500);
        for _ in 0..requests_before_switch {
            let decision = routing
                .decide_provider_block("s", "m", &endpoints, None, time)
                .unwrap();
            assert_eq!(decision.provider["order"][0], json!("old"));
            assert!(decision.attempt_id.is_some());
            routing.record_usage_for_attempt("s", "m", decision.attempt_id, &home_usage);
        }
        {
            let state = routing.state.lock().unwrap();
            let route = state.sessions.get(&route_key("s", "m")).unwrap();
            assert!(
                (route.missed_savings - per_request_savings * requests_before_switch as f64).abs()
                    < 1e-12
            );
            assert!(route.missed_savings >= threshold);
        }
        let block = routing
            .decide_provider_block("s", "m", &endpoints, None, time)
            .unwrap()
            .provider;
        assert_eq!(block["order"][0], json!("new"));
        let state = routing.state.lock().unwrap();
        let route = state.sessions.get(&route_key("s", "m")).unwrap();
        assert_eq!(route.home_tag.as_deref(), Some("new"));
        assert_eq!(route.missed_savings, 0.0);
    }
    #[test]
    fn missed_savings_resets_on_idle_reset_and_degrade() {
        let routing = OpenRouterRouting::new(OpenRouterRoutingConfig::default(), None);
        let time = fixed_time();
        let now_s = time.timestamp() as u64;
        {
            let mut state = routing.state.lock().unwrap();
            state.sessions.insert(
                route_key("idle", "m"),
                SessionRoute {
                    home_tag: Some("old".to_string()),
                    home_provider: Some("Old".to_string()),
                    missed_savings: 42.0,
                    last_request_at: now_s.saturating_sub(routing.config.idle_reset_secs + 1),
                    ..Default::default()
                },
            );
            state.sessions.insert(
                route_key("degraded", "m"),
                SessionRoute {
                    home_tag: Some("old".to_string()),
                    home_provider: Some("Old".to_string()),
                    missed_savings: 7.5,
                    last_request_at: now_s,
                    ..Default::default()
                },
            );
        }
        assert!(routing
            .decide_provider_block("idle", "m", &[], None, time)
            .is_none());
        routing.record_failure("degraded", "m");
        {
            let state = routing.state.lock().unwrap();
            let idle = state.sessions.get(&route_key("idle", "m")).unwrap();
            assert_eq!(idle.home_tag, None);
            assert_eq!(idle.missed_savings, 0.0);
            let degraded = state.sessions.get(&route_key("degraded", "m")).unwrap();
            assert_eq!(degraded.missed_savings, 7.5);
        }
        routing.record_failure("degraded", "m");
        let state = routing.state.lock().unwrap();
        let degraded = state.sessions.get(&route_key("degraded", "m")).unwrap();
        assert_eq!(degraded.home_tag, None);
        assert_eq!(degraded.missed_savings, 0.0);
        assert!(degraded.degraded_until.contains_key("old"));
    }
    #[test]
    fn legacy_state_without_missed_savings_deserializes_as_zero() {
        let key = route_key("s", "m");
        let state = RoutingState {
            sessions: [(
                key.clone(),
                SessionRoute {
                    home_tag: Some("old".to_string()),
                    home_provider: Some("Old".to_string()),
                    ..Default::default()
                },
            )]
            .into_iter()
            .collect(),
        };
        let mut legacy = serde_json::to_value(state).unwrap();
        let legacy_route = legacy
            .get_mut("sessions")
            .and_then(Value::as_object_mut)
            .unwrap()
            .get_mut(&key)
            .unwrap()
            .as_object_mut()
            .unwrap();
        legacy_route
            .remove("missed_savings")
            .expect("serialized route should include missed_savings");
        legacy_route
            .remove("missed_savings_candidate")
            .expect("serialized route should include missed_savings_candidate");
        let restored: RoutingState = serde_json::from_value(legacy).unwrap();
        let route = restored.sessions.get(&key).unwrap();
        assert_eq!(route.home_tag.as_deref(), Some("old"));
        assert_eq!(route.missed_savings, 0.0);
        assert_eq!(route.missed_savings_candidate, None);
        assert!(route.pending_missed_savings.is_empty());
    }

    #[test]
    fn missed_savings_ignores_cheapest_home_and_below_threshold_gain() {
        let routing = OpenRouterRouting::new(OpenRouterRoutingConfig::default(), None);
        let time = fixed_time();
        let old = endpoint("old", "Old", 50.0e-9, 3.0e-9, 300.0e-9);
        let marginal = endpoint("marginal", "Marginal", 50.0e-9, 2.95e-9, 300.0e-9);
        let expensive = endpoint("expensive", "Expensive", 60.0e-9, 4.0e-9, 300.0e-9);
        {
            let mut state = routing.state.lock().unwrap();
            for session in ["cheapest", "marginal"] {
                state.sessions.insert(
                    route_key(session, "m"),
                    SessionRoute {
                        home_tag: Some("old".to_string()),
                        home_provider: Some("Old".to_string()),
                        last_prompt_tokens: Some(150_000),
                        observed_hit_rate: Some(0.96),
                        last_request_at: time.timestamp().max(0) as u64,
                        last_switch_at: 1,
                        missed_savings: 12.34,
                        missed_savings_candidate: Some("stale".to_string()),
                        ..Default::default()
                    },
                );
            }
        }
        for _ in 0..10 {
            let cheapest = routing
                .decide_provider_block(
                    "cheapest",
                    "m",
                    &[old.clone(), expensive.clone()],
                    None,
                    time,
                )
                .unwrap()
                .provider;
            assert_eq!(cheapest["order"][0], json!("old"));
            let marginal_block = routing
                .decide_provider_block(
                    "marginal",
                    "m",
                    &[old.clone(), marginal.clone()],
                    None,
                    time,
                )
                .unwrap()
                .provider;
            assert_eq!(marginal_block["order"][0], json!("old"));
        }
        let state = routing.state.lock().unwrap();
        for session in ["cheapest", "marginal"] {
            let route = state.sessions.get(&route_key(session, "m")).unwrap();
            assert_eq!(route.missed_savings, 0.0);
            assert_eq!(route.missed_savings_candidate, None);
        }
    }
    #[test]
    fn missed_savings_reset_when_cheaper_candidate_changes() {
        let routing = OpenRouterRouting::new(OpenRouterRoutingConfig::default(), None);
        let time = fixed_time();
        let tokens = 150_000;
        let hit_rate = 0.96;
        let now_s = time.timestamp() as u64;
        let old = endpoint("old", "Old", 50.0e-9, 3.0e-9, 300.0e-9);
        let first = endpoint("first", "First", 50.0e-9, 1.5e-9, 300.0e-9);
        let second = endpoint("second", "Second", 40.0e-9, 2.5e-9, 300.0e-9);
        let cost = |endpoint: &EndpointOption| {
            effective_cost_per_token(
                endpoint,
                tokens,
                hit_rate,
                routing.config.default_output_input_fraction,
                routing.config.cache_write_every,
                &time,
            )
        };
        let first_per_request = (cost(&old) - cost(&first)) * tokens as f64;
        let first_threshold = cold_switch_penalty(&first, tokens as f64, hit_rate, &time)
            * routing.config.switch_safety_factor;
        let second_per_request = (cost(&old) - cost(&second)) * tokens as f64;
        let second_threshold = cold_switch_penalty(&second, tokens as f64, hit_rate, &time)
            * routing.config.switch_safety_factor;
        assert!(first_per_request > 0.0 && second_per_request > 0.0);
        assert!(
            routing.config.expected_remaining_requests * second_per_request < second_threshold,
            "the second candidate must not qualify through the legacy payback rule"
        );
        let requests_before_first_switch = (first_threshold / first_per_request).ceil() as usize;
        let stale_credit = first_per_request * (requests_before_first_switch - 1) as f64;
        assert!(stale_credit < first_threshold);
        assert!(
            stale_credit > second_threshold,
            "the first candidate's credit would trigger an immediate switch to the second"
        );
        {
            let mut state = routing.state.lock().unwrap();
            state.sessions.insert(
                route_key("s", "m"),
                SessionRoute {
                    home_tag: Some("old".to_string()),
                    home_provider: Some("Old".to_string()),
                    last_prompt_tokens: Some(tokens),
                    observed_hit_rate: Some(hit_rate),
                    last_request_at: now_s,
                    last_switch_at: 1,
                    ..Default::default()
                },
            );
        }
        let home_usage = usage_with_provider(Some("Old"), tokens, hit_rate, 1_500);
        for _ in 1..requests_before_first_switch {
            let decision = routing
                .decide_provider_block("s", "m", &[old.clone(), first.clone()], None, time)
                .unwrap();
            assert_eq!(decision.provider["order"][0], json!("old"));
            routing.record_usage_for_attempt("s", "m", decision.attempt_id, &home_usage);
        }
        {
            let state = routing.state.lock().unwrap();
            let route = state.sessions.get(&route_key("s", "m")).unwrap();
            assert!((route.missed_savings - stale_credit).abs() < 1e-12);
            assert_eq!(route.missed_savings_candidate.as_deref(), Some("first"));
        }
        let second_decision = routing
            .decide_provider_block("s", "m", &[old.clone(), second.clone()], None, time)
            .unwrap();
        assert_eq!(
            second_decision.provider["order"][0],
            json!("old"),
            "credit accumulated for a vanished candidate must not switch to a new one"
        );
        {
            let state = routing.state.lock().unwrap();
            let route = state.sessions.get(&route_key("s", "m")).unwrap();
            assert_eq!(route.missed_savings, 0.0);
            assert_eq!(route.missed_savings_candidate.as_deref(), Some("second"));
        }
        routing.record_usage_for_attempt("s", "m", second_decision.attempt_id, &home_usage);
        {
            let state = routing.state.lock().unwrap();
            let route = state.sessions.get(&route_key("s", "m")).unwrap();
            assert!((route.missed_savings - second_per_request).abs() < 1e-12);
        }
        let block = routing
            .decide_provider_block("s", "m", &[old], None, time)
            .unwrap()
            .provider;
        assert_eq!(block["order"][0], json!("old"));
        let state = routing.state.lock().unwrap();
        let route = state.sessions.get(&route_key("s", "m")).unwrap();
        assert_eq!(route.missed_savings, 0.0);
        assert_eq!(route.missed_savings_candidate, None);
    }
    #[test]
    fn missed_savings_clear_pending_credit_when_candidate_returns() {
        let routing = OpenRouterRouting::new(OpenRouterRoutingConfig::default(), None);
        let time = fixed_time();
        let tokens = 150_000;
        let hit_rate = 0.96;
        let old = endpoint("old", "Old", 50.0e-9, 3.0e-9, 300.0e-9);
        let first = endpoint("first", "First", 50.0e-9, 1.5e-9, 300.0e-9);
        let second = endpoint("second", "Second", 40.0e-9, 2.5e-9, 300.0e-9);
        let cost = |endpoint: &EndpointOption| {
            effective_cost_per_token(
                endpoint,
                tokens,
                hit_rate,
                routing.config.default_output_input_fraction,
                routing.config.cache_write_every,
                &time,
            )
        };
        let first_per_request = (cost(&old) - cost(&first)) * tokens as f64;
        {
            let mut state = routing.state.lock().unwrap();
            state.sessions.insert(
                route_key("s", "m"),
                SessionRoute {
                    home_tag: Some("old".to_string()),
                    home_provider: Some("Old".to_string()),
                    last_prompt_tokens: Some(tokens),
                    observed_hit_rate: Some(hit_rate),
                    last_request_at: time.timestamp() as u64,
                    last_switch_at: 1,
                    ..Default::default()
                },
            );
        }
        let first_decision = routing
            .decide_provider_block("s", "m", &[old.clone(), first.clone()], None, time)
            .unwrap();
        assert_eq!(first_decision.provider["order"][0], json!("old"));
        let stale_attempt = first_decision.attempt_id.unwrap();
        let second_decision = routing
            .decide_provider_block("s", "m", &[old.clone(), second.clone()], None, time)
            .unwrap();
        assert_eq!(second_decision.provider["order"][0], json!("old"));
        {
            let state = routing.state.lock().unwrap();
            let route = state.sessions.get(&route_key("s", "m")).unwrap();
            assert_eq!(route.missed_savings_candidate.as_deref(), Some("second"));
            assert_eq!(route.pending_missed_savings.len(), 1);
            assert!(!route.pending_missed_savings.contains_key(&stale_attempt));
        }
        let back_decision = routing
            .decide_provider_block("s", "m", &[old, first], None, time)
            .unwrap();
        assert_eq!(back_decision.provider["order"][0], json!("old"));
        assert_ne!(back_decision.attempt_id, Some(stale_attempt));
        let home_usage = usage_with_provider(Some("Old"), tokens, hit_rate, 1_500);
        routing.record_usage_for_attempt("s", "m", Some(stale_attempt), &home_usage);
        {
            let state = routing.state.lock().unwrap();
            let route = state.sessions.get(&route_key("s", "m")).unwrap();
            assert_eq!(route.missed_savings, 0.0);
            assert_eq!(route.missed_savings_candidate.as_deref(), Some("first"));
            assert_eq!(route.pending_missed_savings.len(), 1);
        }
        routing.record_usage_for_attempt("s", "m", back_decision.attempt_id, &home_usage);
        let state = routing.state.lock().unwrap();
        let route = state.sessions.get(&route_key("s", "m")).unwrap();
        assert!((route.missed_savings - first_per_request).abs() < 1e-12);
        assert!(route.pending_missed_savings.is_empty());
    }
    #[test]
    fn missed_savings_credit_requires_home_served_completion() {
        let (routing, time, endpoints, per_request_savings) =
            locked_in_setup(&["fallback", "failure", "home", "unreported"]);
        let tokens = 150_000;
        let hit_rate = 0.96;
        assert!(per_request_savings > 0.0);
        let fallback_attempt = routing
            .decide_provider_block("fallback", "m", &endpoints, None, time)
            .unwrap()
            .attempt_id
            .expect("staying on home should create a pending attempt");
        {
            let state = routing.state.lock().unwrap();
            let route = state.sessions.get(&route_key("fallback", "m")).unwrap();
            assert_eq!(
                route.missed_savings, 0.0,
                "deciding must not credit savings before a request is served"
            );
            let pending = route.pending_missed_savings.get(&fallback_attempt).unwrap();
            assert!((pending.amount - per_request_savings).abs() < 1e-12);
        }
        routing.record_usage_for_attempt(
            "fallback",
            "m",
            Some(fallback_attempt),
            &usage_with_provider(Some("New"), tokens, hit_rate, 1_500),
        );
        {
            let state = routing.state.lock().unwrap();
            let route = state.sessions.get(&route_key("fallback", "m")).unwrap();
            assert_eq!(route.missed_savings, 0.0);
            assert!(route.pending_missed_savings.is_empty());
        }
        let failure_attempt = routing
            .decide_provider_block("failure", "m", &endpoints, None, time)
            .unwrap()
            .attempt_id
            .expect("staying on home should create a pending attempt");
        routing.record_failure_for_attempt("failure", "m", Some(failure_attempt));
        routing.record_usage_for_attempt(
            "failure",
            "m",
            Some(failure_attempt),
            &usage_with_provider(Some("Old"), tokens, hit_rate, 1_500),
        );
        {
            let state = routing.state.lock().unwrap();
            let route = state.sessions.get(&route_key("failure", "m")).unwrap();
            assert_eq!(route.missed_savings, 0.0);
            assert!(route.pending_missed_savings.is_empty());
        }
        let home_attempt = routing
            .decide_provider_block("home", "m", &endpoints, None, time)
            .unwrap()
            .attempt_id;
        routing.record_usage_for_attempt(
            "home",
            "m",
            home_attempt,
            &usage_with_provider(Some("old"), tokens, hit_rate, 1_500),
        );
        let unreported_attempt = routing
            .decide_provider_block("unreported", "m", &endpoints, None, time)
            .unwrap()
            .attempt_id;
        routing.record_usage_for_attempt(
            "unreported",
            "m",
            unreported_attempt,
            &usage_with_provider(None, tokens, hit_rate, 1_500),
        );
        let state = routing.state.lock().unwrap();
        for session in ["home", "unreported"] {
            let route = state.sessions.get(&route_key(session, "m")).unwrap();
            assert!(
                (route.missed_savings - per_request_savings).abs() < 1e-12,
                "home-served completion should credit missed savings for {session}"
            );
            assert!(route.pending_missed_savings.is_empty());
        }
    }
    #[test]
    fn pending_missed_savings_not_credited_to_other_or_early_return_requests() {
        let (routing, time, endpoints, per_request_savings) = locked_in_setup(&["s"]);
        let tokens = 150_000;
        let hit_rate = 0.96;
        let routed_attempt = routing
            .decide_provider_block("s", "m", &endpoints, None, time)
            .unwrap()
            .attempt_id
            .expect("staying on home should create a pending attempt");
        let home_usage = usage_with_provider(Some("Old"), tokens, hit_rate, 1_500);
        let constrained = routing.decide_provider_block(
            "s",
            "m",
            &endpoints,
            Some(&json!({ "order": ["Old"] })),
            time,
        );
        assert!(constrained.is_none());
        routing.record_usage_for_attempt("s", "m", None, &home_usage);
        let unroutable = routing.decide_provider_block("s", "m", &[], None, time);
        assert!(unroutable.is_none());
        routing.record_usage_for_attempt("s", "m", None, &home_usage);
        {
            let state = routing.state.lock().unwrap();
            let route = state.sessions.get(&route_key("s", "m")).unwrap();
            assert_eq!(route.missed_savings, 0.0);
            assert!(!route.pending_missed_savings.is_empty());
            assert!(route.pending_missed_savings.contains_key(&routed_attempt));
        }
        routing.record_usage_for_attempt("s", "m", Some(routed_attempt), &home_usage);
        let state = routing.state.lock().unwrap();
        let route = state.sessions.get(&route_key("s", "m")).unwrap();
        assert!((route.missed_savings - per_request_savings).abs() < 1e-12);
        assert!(route.pending_missed_savings.is_empty());
    }
    #[test]
    fn pending_attempt_guard_discards_failed_requests_without_evicting_others() {
        let fixed_time = fixed_time();
        let routing = Arc::new(OpenRouterRouting::new(
            OpenRouterRoutingConfig::default(),
            None,
        ));
        let old = endpoint("old", "Old", 50.0e-9, 3.0e-9, 300.0e-9);
        let first = endpoint("first", "First", 50.0e-9, 1.5e-9, 300.0e-9);
        let tokens = 150_000;
        let hit_rate = 0.96;
        let home_usage = || usage_with_provider(Some("Old"), tokens, hit_rate, 1_500);
        let cost = |endpoint: &EndpointOption| {
            effective_cost_per_token(
                endpoint,
                tokens,
                hit_rate,
                routing.config.default_output_input_fraction,
                routing.config.cache_write_every,
                &fixed_time,
            )
        };
        let per_request_savings = (cost(&old) - cost(&first)) * tokens as f64;
        {
            let mut state = routing.state.lock().unwrap();
            state.sessions.insert(
                route_key("s", "m"),
                SessionRoute {
                    home_tag: Some("old".to_string()),
                    home_provider: Some("Old".to_string()),
                    chosen_at: fixed_time.timestamp() as u64,
                    last_switch_at: 1,
                    last_request_at: fixed_time.timestamp() as u64,
                    last_prompt_tokens: Some(tokens),
                    observed_hit_rate: Some(hit_rate),
                    ..Default::default()
                },
            );
        }
        let survivor = routing
            .decide_provider_block("s", "m", &[old.clone(), first.clone()], None, fixed_time)
            .and_then(|decision| decision.attempt_id)
            .unwrap();
        for _ in 0..70 {
            let decision = routing
                .decide_provider_block("s", "m", &[old.clone(), first.clone()], None, fixed_time)
                .unwrap();
            let guard = routing.pending_attempt_guard("s", "m", decision.attempt_id);
            drop(guard);
        }
        {
            let state = routing.state.lock().unwrap();
            let route = state.sessions.get(&route_key("s", "m")).unwrap();
            assert_eq!(route.pending_missed_savings.len(), 1);
            assert!(route.pending_missed_savings.contains_key(&survivor));
            assert_eq!(route.failures, 0);
            assert_eq!(route.fallback_count, 0);
        }
        routing.record_usage_for_attempt("s", "m", Some(survivor), &home_usage());
        let state = routing.state.lock().unwrap();
        let route = state.sessions.get(&route_key("s", "m")).unwrap();
        assert!((route.missed_savings - per_request_savings).abs() < 1e-12);
        assert!(route.pending_missed_savings.is_empty());
    }
    #[test]
    fn pending_attempt_cap_evicts_oldest_entries_and_keeps_newest() {
        let time = fixed_time();
        let routing = Arc::new(OpenRouterRouting::new(Default::default(), None));
        let old = endpoint("old", "Old", 50.0e-9, 3.0e-9, 300.0e-9);
        let first = endpoint("first", "First", 50.0e-9, 1.5e-9, 300.0e-9);
        routing.decide_provider_block("s", "m", std::slice::from_ref(&old), None, time);
        let (mut guards, mut attempts) = (Vec::new(), Vec::new());
        for _ in 0..70 {
            let decision = routing
                .decide_provider_block("s", "m", &[old.clone(), first.clone()], None, time)
                .unwrap();
            let attempt_id = decision.attempt_id.unwrap();
            attempts.push(attempt_id);
            guards.push(routing.pending_attempt_guard("s", "m", Some(attempt_id)));
        }
        let pending = |routing: &Arc<OpenRouterRouting>| {
            let state = routing.state.lock().unwrap();
            state.sessions[&route_key("s", "m")]
                .pending_missed_savings
                .keys()
                .copied()
                .collect::<Vec<_>>()
        };
        assert_eq!(pending(&routing), attempts[6..]);
        drop(guards.remove(0));
        assert_eq!(pending(&routing), attempts[6..]);
    }
    #[test]
    fn concurrent_requests_keep_independent_pending_missed_savings() {
        let (routing, time, endpoints, per_request_savings) = locked_in_setup(&["s"]);
        let tokens = 150_000;
        let hit_rate = 0.96;
        let first = routing
            .decide_provider_block("s", "m", &endpoints, None, time)
            .unwrap()
            .attempt_id
            .unwrap();
        let second = routing
            .decide_provider_block("s", "m", &endpoints, None, time)
            .unwrap()
            .attempt_id
            .unwrap();
        assert_ne!(first, second);
        let home_usage = usage_with_provider(Some("Old"), tokens, hit_rate, 1_500);
        routing.record_usage_for_attempt(
            "s",
            "m",
            Some(first),
            &usage_with_provider(Some("New"), tokens, hit_rate, 1_500),
        );
        {
            let state = routing.state.lock().unwrap();
            let route = state.sessions.get(&route_key("s", "m")).unwrap();
            assert_eq!(route.missed_savings, 0.0);
            assert_eq!(route.pending_missed_savings.len(), 1);
            assert!(route.pending_missed_savings.contains_key(&second));
        }
        routing.record_usage_for_attempt("s", "m", Some(second), &home_usage);
        {
            let state = routing.state.lock().unwrap();
            let route = state.sessions.get(&route_key("s", "m")).unwrap();
            assert!((route.missed_savings - per_request_savings).abs() < 1e-12);
            assert!(route.pending_missed_savings.is_empty());
        }
        let third = routing
            .decide_provider_block("s", "m", &endpoints, None, time)
            .unwrap()
            .attempt_id
            .unwrap();
        let fourth = routing
            .decide_provider_block("s", "m", &endpoints, None, time)
            .unwrap()
            .attempt_id
            .unwrap();
        routing.record_usage_for_attempt("s", "m", Some(third), &home_usage);
        routing.record_usage_for_attempt("s", "m", Some(fourth), &home_usage);
        let state = routing.state.lock().unwrap();
        let route = state.sessions.get(&route_key("s", "m")).unwrap();
        assert!((route.missed_savings - 3.0 * per_request_savings).abs() < 1e-12);
        assert!(route.pending_missed_savings.is_empty());
    }

    #[test]
    fn records_provider_name_and_degrades_repeated_fallback() {
        let routing = OpenRouterRouting::new(OpenRouterRoutingConfig::default(), None);
        let endpoints = vec![
            endpoint("old", "Old", 50.0e-9, 3.0e-9, 300.0e-9),
            endpoint("new", "New", 60.0e-9, 4.0e-9, 300.0e-9),
        ];
        routing
            .decide_provider_block("s", "m", &endpoints, None, fixed_time())
            .unwrap();
        let usage = ProviderUsage {
            additional_data: Some(
                [(
                    "provider".to_string(),
                    Value::String("Fallback".to_string()),
                )]
                .into_iter()
                .collect(),
            ),
            ..ProviderUsage::new("m".to_string(), Default::default())
        };
        routing.record_usage("s", "m", &usage);
        routing.record_usage("s", "m", &usage);
        let block = routing
            .decide_provider_block("s", "m", &endpoints, None, fixed_time())
            .unwrap()
            .provider;
        assert_eq!(block["order"][0], json!("new"));
    }

    #[test]
    fn concurrent_independent_instances_merge_persisted_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let first = OpenRouterRouting::new(OpenRouterRoutingConfig::default(), Some(path.clone()));
        let second = OpenRouterRouting::new(OpenRouterRoutingConfig::default(), Some(path.clone()));
        let usage = ProviderUsage::new("m".to_string(), Default::default());
        std::thread::scope(|scope| {
            scope.spawn(|| first.record_usage("s1", "m", &usage));
            scope.spawn(|| second.record_usage("s2", "m", &usage));
        });
        let persisted: Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(persisted["sessions"].as_object().unwrap().len(), 2);
    }

    #[test]
    fn persist_merges_local_missed_savings_into_newer_disk_route() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let time = fixed_time();
        let old = endpoint("old", "Old", 50.0e-9, 3.0e-9, 300.0e-9);
        let cheaper = endpoint("new", "New", 50.0e-9, 1.5e-9, 300.0e-9);
        let endpoints = [old.clone(), cheaper.clone()];
        let first = OpenRouterRouting::new(OpenRouterRoutingConfig::default(), Some(path.clone()));
        assert!(first
            .decide_provider_block("s", "m", std::slice::from_ref(&old), None, time)
            .is_some());
        first.persist();
        let second = OpenRouterRouting::new(OpenRouterRoutingConfig::default(), Some(path.clone()));
        let first_decision = first
            .decide_provider_block("s", "m", &endpoints, None, time)
            .unwrap();
        let attempt = first_decision.attempt_id.unwrap();
        assert!(second
            .decide_provider_block(
                "s",
                "m",
                &endpoints,
                None,
                time + chrono::Duration::seconds(1)
            )
            .is_some());
        first.persist();
        first.last_usage_persist_at.store(0, Ordering::Relaxed);
        first.record_usage_for_attempt(
            "s",
            "m",
            Some(attempt),
            &usage_with_provider(Some("Old"), 150_000, 0.96, 1_500),
        );
        let local_credit =
            first.state.lock().unwrap().sessions[&route_key("s", "m")].missed_savings;
        assert!(local_credit > 0.0);
        first.persist();
        first.persist();
        let persisted: RoutingState =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let route = &persisted.sessions[&route_key("s", "m")];
        assert_eq!(route.missed_savings, local_credit);
    }

    #[test]
    fn unknown_endpoint_completion_cap_is_not_guessed() {
        let routing = OpenRouterRouting::new(OpenRouterRoutingConfig::default(), None);
        let time = fixed_time();

        let mut unknown_cap = endpoint("a", "A", 10.0e-9, 1.0e-9, 20.0e-9);
        unknown_cap.max_completion_tokens = None;
        let decision = routing
            .decide_provider_block("s", "m", &[unknown_cap], None, time)
            .unwrap();
        assert_eq!(decision.max_completion_tokens, None);

        let mut known_cap = endpoint("b", "B", 10.0e-9, 1.0e-9, 20.0e-9);
        known_cap.max_completion_tokens = Some(4_096);
        let decision = routing
            .decide_provider_block("s", "m", &[known_cap], None, time)
            .unwrap();
        assert_eq!(decision.max_completion_tokens, Some(4_096));

        let mut large_cap = endpoint("c", "C", 10.0e-9, 1.0e-9, 20.0e-9);
        large_cap.max_completion_tokens = Some(DEFAULT_MAX_COMPLETION_TOKENS_CAP * 4);
        let decision = routing
            .decide_provider_block("s", "m", &[large_cap], None, time)
            .unwrap();
        assert_eq!(
            decision.max_completion_tokens,
            Some(DEFAULT_MAX_COMPLETION_TOKENS_CAP)
        );
    }

    #[test]
    fn stale_routes_are_pruned_and_idle_routes_reset() {
        let routing = OpenRouterRouting::new(OpenRouterRoutingConfig::default(), None);
        let time = fixed_time();
        let now_s = time.timestamp() as u64;
        let model = "m";
        let idle_route = SessionRoute {
            home_tag: Some("old".to_string()),
            home_provider: Some("Old".to_string()),
            last_request_at: now_s.saturating_sub(routing.config.idle_reset_secs + 1),
            fallback_count: 2,
            failures: 1,
            ..Default::default()
        };
        let stale_route = SessionRoute {
            last_request_at: now_s.saturating_sub(SESSION_RETENTION_SECS + 1),
            ..Default::default()
        };
        {
            let mut state = routing.state.lock().unwrap();
            state.sessions.insert(route_key("idle", model), idle_route);
            state
                .sessions
                .insert(route_key("stale", model), stale_route);
        }
        let endpoints = vec![endpoint("fresh", "Fresh", 10.0e-9, 0.0, 20.0e-9)];
        routing
            .decide_provider_block("idle", model, &endpoints, None, time)
            .unwrap();

        let state = routing.state.lock().unwrap();
        assert!(!state.sessions.contains_key(&route_key("stale", model)));
        let route = state.sessions.get(&route_key("idle", model)).unwrap();
        assert_eq!(route.home_tag.as_deref(), Some("fresh"));
        assert_eq!(route.home_provider.as_deref(), Some("Fresh"));
        assert_eq!(route.fallback_count, 0);
        assert_eq!(route.failures, 0);
    }

    #[test]
    fn served_home_provider_resets_failure_streak() {
        let config = OpenRouterRoutingConfig {
            fallback_threshold: 2,
            ..Default::default()
        };
        let routing = OpenRouterRouting::new(config, None);
        let time = fixed_time();
        let endpoints = vec![
            endpoint("a", "A", 10.0e-9, 0.0, 20.0e-9),
            endpoint("b", "B", 20.0e-9, 0.0, 40.0e-9),
        ];
        routing
            .decide_provider_block("s", "m", &endpoints, None, time)
            .unwrap();

        routing.record_failure("s", "m");
        let usage = ProviderUsage {
            additional_data: Some(
                [("provider".to_string(), Value::String("A".to_string()))]
                    .into_iter()
                    .collect(),
            ),
            ..ProviderUsage::new("m".to_string(), Default::default())
        };
        routing.record_usage("s", "m", &usage);
        routing.record_failure("s", "m");
        let second = routing
            .decide_provider_block("s", "m", &endpoints, None, time)
            .unwrap();
        assert_eq!(
            second.provider["order"][0].as_str(),
            Some("a"),
            "a served completion must reset the failure streak"
        );
    }

    #[test]
    fn quantization_exceptions_allow_only_listed_unknown_endpoints() {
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
        let mut baidu = endpoint("baidu", "Baidu", 60.0e-9, 0.2e-9, 100.0e-9);
        baidu.quantization = Some("unknown".to_string());
        let routing = OpenRouterRouting::new(OpenRouterRoutingConfig::default(), None);
        let block = routing
            .decide_provider_block(
                "exception-session",
                "model",
                &[
                    allowed,
                    relace,
                    other_fireworks,
                    spot_flex,
                    cloudflare,
                    baidu,
                ],
                None,
                fixed_time(),
            )
            .unwrap()
            .provider;
        assert_eq!(
            block["order"],
            json!(["baidu", "fireworks/spot/flex", "cloudflare", "allowed/fp8"])
        );
        let quantizations = block["quantizations"].as_array().unwrap();
        assert!(quantizations.contains(&json!("unknown")));
        assert_eq!(block["ignore"], json!(["relace/prime", "fireworks/spot"]));
        assert_eq!(block["allow_fallbacks"], json!(true));
    }

    #[test]
    fn quantization_exceptions_keep_within_max_order_endpoints() {
        let mut endpoints = Vec::new();
        for (index, price) in [10.0e-9, 20.0e-9, 30.0e-9, 40.0e-9, 50.0e-9]
            .into_iter()
            .enumerate()
        {
            let mut allowed =
                endpoint(&format!("allowed/{index}"), "Allowed", price, 0.0, 100.0e-9);
            allowed.quantization = Some("fp8".to_string());
            endpoints.push(allowed);
        }
        let mut cloudflare = endpoint("cloudflare", "Cloudflare", 75.0e-9, 0.1e-9, 300.0e-9);
        cloudflare.quantization = Some("unknown".to_string());
        endpoints.push(cloudflare);
        let routing = OpenRouterRouting::new(OpenRouterRoutingConfig::default(), None);
        let block = routing
            .decide_provider_block("capped-exceptions", "model", &endpoints, None, fixed_time())
            .unwrap()
            .provider;
        assert_eq!(
            block["order"],
            json!([
                "allowed/0",
                "allowed/1",
                "allowed/2",
                "allowed/3",
                "cloudflare"
            ])
        );
        assert_eq!(block["allow_fallbacks"], json!(true));
    }

    #[test]
    fn quantization_exceptions_keep_home_endpoint_in_order() {
        let mut home = endpoint("home/fp8", "Home", 5.0e-9, 0.0, 300.0e-9);
        home.quantization = Some("fp8".to_string());
        let mut cloudflare = endpoint("cloudflare", "Cloudflare", 75.0e-9, 0.1e-9, 300.0e-9);
        cloudflare.quantization = Some("unknown".to_string());
        let endpoints = [home, cloudflare];
        let config = OpenRouterRoutingConfig {
            max_order_endpoints: 1,
            ..Default::default()
        };
        let routing = OpenRouterRouting::new(config, None);
        let time = fixed_time();
        {
            let mut state = routing.state.lock().unwrap();
            state.sessions.insert(
                route_key("home-retained", "model"),
                SessionRoute {
                    home_tag: Some("home/fp8".to_string()),
                    ..Default::default()
                },
            );
        }
        let block = routing
            .decide_provider_block("home-retained", "model", &endpoints, None, time)
            .unwrap()
            .provider;
        assert_eq!(block["order"], json!(["home/fp8"]));
    }
    #[test]
    fn quantization_exceptions_do_not_reserve_slots_when_degraded() {
        let mut endpoints = Vec::new();
        for (index, price) in [10.0e-9, 20.0e-9, 30.0e-9, 40.0e-9, 50.0e-9]
            .into_iter()
            .enumerate()
        {
            let mut allowed =
                endpoint(&format!("allowed/{index}"), "Allowed", price, 0.0, 100.0e-9);
            allowed.quantization = Some("fp8".to_string());
            endpoints.push(allowed);
        }
        let mut cloudflare = endpoint("cloudflare", "Cloudflare", 75.0e-9, 0.1e-9, 300.0e-9);
        cloudflare.quantization = Some("unknown".to_string());
        endpoints.push(cloudflare);
        let routing = OpenRouterRouting::new(OpenRouterRoutingConfig::default(), None);
        let time = fixed_time();
        {
            let mut state = routing.state.lock().unwrap();
            state.sessions.insert(
                route_key("degraded-exception", "model"),
                SessionRoute {
                    degraded_until: [("cloudflare".to_string(), time.timestamp() as u64 + 60)]
                        .into_iter()
                        .collect(),
                    ..Default::default()
                },
            );
        }
        let block = routing
            .decide_provider_block("degraded-exception", "model", &endpoints, None, time)
            .unwrap()
            .provider;
        assert_eq!(
            block["order"],
            json!([
                "allowed/0",
                "allowed/1",
                "allowed/2",
                "allowed/3",
                "allowed/4"
            ])
        );
        assert_eq!(block["allow_fallbacks"], json!(true));
    }

    #[test]
    fn quantization_exceptions_disable_fallbacks_without_allowed_endpoints() {
        let mut spot_flex = endpoint("fireworks/spot/flex", "Fireworks", 37.5e-9, 0.0, 300.0e-9);
        spot_flex.quantization = Some("unknown".to_string());
        let mut unavailable = endpoint("known/fp8", "Known", 90.0e-9, 0.0, 100.0e-9);
        unavailable.quantization = Some("fp8".to_string());
        unavailable.status = 1;
        let routing = OpenRouterRouting::new(OpenRouterRoutingConfig::default(), None);
        let block = routing
            .decide_provider_block(
                "exceptions-only",
                "model",
                &[spot_flex, unavailable],
                None,
                fixed_time(),
            )
            .unwrap()
            .provider;
        assert_eq!(block["allow_fallbacks"], json!(false));
    }

    #[test]
    fn quantization_exceptions_do_not_bypass_known_disallowed_precision() {
        let mut allowed = endpoint("allowed/fp8", "Allowed", 90.0e-9, 3.0e-9, 300.0e-9);
        allowed.quantization = Some("fp8".to_string());
        let mut cloudflare_fp16 = endpoint("cloudflare", "Cloudflare", 75.0e-9, 0.1e-9, 300.0e-9);
        cloudflare_fp16.quantization = Some("fp16".to_string());
        let routing = OpenRouterRouting::new(OpenRouterRoutingConfig::default(), None);
        let block = routing
            .decide_provider_block(
                "disallowed-exception",
                "model",
                &[allowed, cloudflare_fp16],
                None,
                fixed_time(),
            )
            .unwrap()
            .provider;
        assert_eq!(block["order"], json!(["allowed/fp8"]));
        assert_eq!(block["allow_fallbacks"], json!(true));
        assert!(!block["quantizations"]
            .as_array()
            .unwrap()
            .contains(&json!("fp16")));
    }

    #[test]
    fn quantization_exceptions_apply_when_all_endpoints_are_unknown() {
        let mut cloudflare = endpoint("cloudflare", "Cloudflare", 75.0e-9, 0.1e-9, 300.0e-9);
        cloudflare.quantization = Some("unknown".to_string());
        let mut relace = endpoint("relace/prime", "Relace", 80.0e-9, 0.0, 300.0e-9);
        relace.quantization = Some("unknown".to_string());
        let routing = OpenRouterRouting::new(OpenRouterRoutingConfig::default(), None);
        let block = routing
            .decide_provider_block(
                "all-unknown",
                "model",
                &[cloudflare, relace],
                None,
                fixed_time(),
            )
            .unwrap()
            .provider;
        assert_eq!(block["order"], json!(["cloudflare"]));
        assert_eq!(block["ignore"], json!(["relace/prime"]));
        assert_eq!(block["allow_fallbacks"], json!(false));
        assert!(block["quantizations"]
            .as_array()
            .unwrap()
            .contains(&json!("unknown")));
    }

    #[test]
    fn endpoint_discount_does_not_pin_expensive_provider() {
        let endpoints = parse_endpoints(&json!({
            "data": {
                "endpoints": [
                    {
                        "tag": "stepfun/fp8",
                        "provider_name": "StepFun",
                        "quantization": "fp8",
                        "pricing": {
                            "prompt": "0.000000075",
                            "completion": "0.0000003",
                            "input_cache_read": "0.0000000015",
                            "discount": 0.75
                        }
                    },
                    {
                        "tag": "fireworks/spot/flex",
                        "provider_name": "Fireworks",
                        "quantization": "unknown",
                        "pricing": {
                            "prompt": "0.0000000375",
                            "completion": "0.0000003",
                            "input_cache_read": "0"
                        }
                    }
                ]
            }
        }));
        let routing = OpenRouterRouting::new(OpenRouterRoutingConfig::default(), None);
        let block = routing
            .decide_provider_block("discount-session", "model", &endpoints, None, fixed_time())
            .unwrap()
            .provider;
        assert_eq!(block["order"][0], json!("fireworks/spot/flex"));
    }

    #[test]
    fn explicit_provider_constraints_disable_automatic_routing() {
        let routing = OpenRouterRouting::new(OpenRouterRoutingConfig::default(), None);
        let endpoints = vec![endpoint("a", "A", 10.0e-9, 0.0, 20.0e-9)];
        let existing = serde_json::json!({"order": ["custom"]});
        assert!(
            routing
                .decide_provider_block("s", "m", &endpoints, Some(&existing), fixed_time())
                .is_none(),
            "a user-supplied provider block must not be overridden by automatic routing"
        );
    }
}
