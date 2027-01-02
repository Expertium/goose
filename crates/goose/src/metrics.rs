//! Metric events that the OpenTelemetry `MetricsLayer` turns into OTel instruments.
//!
//! `crates/goose/src/otel/otlp.rs` installs a `MetricsLayer` whose filter admits
//! `DEBUG` events with target `goose::metrics`. The default console/file `EnvFilter`
//! keeps `goose` at `INFO`, so these events stay off the logs when OTel metrics are
//! not enabled, and nothing is exported unless an OTLP/console metrics exporter is
//! configured.

use std::time::Instant;

use oi_kit_providers::conversation::token_usage::ProviderStats;

/// Guard that records the `goose.startup_phase_ms` histogram for a startup phase when
/// it is dropped.
pub struct StartupPhase {
    phase: &'static str,
    started_at: Instant,
}

impl StartupPhase {
    pub fn start(phase: &'static str) -> Self {
        Self {
            phase,
            started_at: Instant::now(),
        }
    }
}

impl Drop for StartupPhase {
    fn drop(&mut self) {
        tracing::debug!(
            target: "goose::metrics",
            {
                histogram.goose.startup_phase_ms = self.started_at.elapsed().as_secs_f64() * 1000.0,
                phase = self.phase
            },
            "startup phase duration"
        );
    }
}

/// Record the stream latency of one model call and put the time to first token on
/// the model span as `goose.ttft_ms`.
pub fn record_model_stream_latency(
    provider_name: &str,
    model_name: &str,
    span: &tracing::Span,
    stats: Option<&ProviderStats>,
) {
    let Some(stats) = stats else {
        return;
    };
    if let Some(time_to_first_token_ms) = stats.time_to_first_token_ms {
        span.record("goose.ttft_ms", time_to_first_token_ms);
        tracing::debug!(
            target: "goose::metrics",
            {
                histogram.goose.model_first_chunk_ms = time_to_first_token_ms as f64,
                "gen_ai.provider.name" = provider_name,
                "gen_ai.request.model" = model_name
            },
            "model first chunk latency"
        );
    }
    if let Some(elapsed_ms) = stats.elapsed_ms {
        tracing::debug!(
            target: "goose::metrics",
            {
                histogram.goose.model_stream_duration_ms = elapsed_ms as f64,
                "gen_ai.provider.name" = provider_name,
                "gen_ai.request.model" = model_name
            },
            "model stream duration"
        );
    }
}

/// Record the time from ACP prompt acceptance to the first streamed event.
pub fn record_acp_prompt_first_event_ms(elapsed_ms: u64) {
    tracing::debug!(
        target: "goose::metrics",
        { histogram.goose.acp_prompt_first_event_ms = elapsed_ms as f64 },
        "ACP prompt first event latency"
    );
}

/// Count an ACP update that was dropped because the client update channel was full.
pub fn record_acp_update_dropped(kind: &'static str) {
    tracing::debug!(
        target: "goose::metrics",
        { monotonic_counter.goose.acp_update_dropped = 1, kind = kind },
        "ACP update dropped"
    );
}

/// Count an ACP prompt that was rejected before its active run could start.
pub fn record_acp_prompt_rejected(reason: &'static str) {
    tracing::debug!(
        target: "goose::metrics",
        { monotonic_counter.goose.acp_prompt_rejected = 1, reason = reason },
        "ACP prompt rejected"
    );
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use tracing::field::{Field, Visit};
    use tracing::{Event, Subscriber};
    use tracing_subscriber::layer::{Context, SubscriberExt};

    #[derive(Default)]
    struct RecordedFields {
        names: Vec<String>,
        numbers: Vec<(String, f64)>,
    }

    struct FieldVisitor<'a>(&'a mut RecordedFields);

    impl Visit for FieldVisitor<'_> {
        fn record_f64(&mut self, field: &Field, value: f64) {
            self.0.names.push(field.name().to_string());
            self.0.numbers.push((field.name().to_string(), value));
        }

        fn record_debug(&mut self, field: &Field, _value: &dyn std::fmt::Debug) {
            self.0.names.push(field.name().to_string());
        }
    }

    #[derive(Clone, Default)]
    struct FieldRecorder(Arc<Mutex<RecordedFields>>);

    impl<S: Subscriber> tracing_subscriber::Layer<S> for FieldRecorder {
        fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
            let mut fields = self.0.lock().unwrap();
            event.record(&mut FieldVisitor(&mut fields));
        }
    }

    #[test]
    fn startup_phase_records_the_phase_histogram() {
        let recorder = FieldRecorder::default();
        let subscriber = tracing_subscriber::Registry::default().with(recorder.clone());

        tracing::subscriber::with_default(subscriber, || {
            drop(super::StartupPhase::start("unit_test"));
        });

        let recorded = recorder.0.lock().unwrap();
        let histogram = recorded
            .numbers
            .iter()
            .find(|(name, _)| name == "histogram.goose.startup_phase_ms");
        assert!(
            histogram.is_some(),
            "missing histogram field in {:?}",
            recorded.names
        );
        assert!(recorded.names.iter().any(|name| name == "phase"));
    }
}
