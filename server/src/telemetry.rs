//! Logs to stdout and, when an OTLP endpoint is configured, OpenTelemetry traces.
//!
//! Railway sets the `OTEL_*` variables on services with tracing turned on; the SDK reads
//! them itself, so nothing here names an endpoint, a protocol or a header.
//!
//! Span attributes must never carry a concrete URL path: paths hold secret tokens
//! (`/collect/{token}`, `/play/{code}`). Use the route template.

use std::env;
use std::time::{Duration, SystemTime};

use axum::extract::{MatchedPath, Request};
use axum::response::Response;
use opentelemetry::trace::{
    Span as _, SpanKind, Status, TraceContextExt, Tracer, TracerProvider as _,
};
use opentelemetry::{global, Context, KeyValue};
use opentelemetry_http::HeaderExtractor;
use opentelemetry_otlp::{ExporterBuildError, SpanExporter};
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::{SdkTracer, SdkTracerProvider};
use opentelemetry_sdk::Resource;
use sqlx::postgres::PgConnectOptions;
use tower_http::trace::{DefaultOnResponse, OnResponse};
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Span, Subscriber};
use tracing_opentelemetry::OpenTelemetrySpanExt;
use tracing_subscriber::filter::Targets;
use tracing_subscriber::layer::{self, SubscriberExt};
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Layer};

/// Installs the global subscriber. Returns the tracer provider when traces are exported:
/// call `shutdown()` on it before exiting, or the last batch of spans is lost.
pub fn init(db: &PgConnectOptions) -> Option<SdkTracerProvider> {
    let (provider, error) = match build_provider().transpose() {
        Ok(provider) => (provider, None),
        Err(e) => (None, Some(e)),
    };

    let logs = tracing_subscriber::fmt::layer()
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stdout()))
        .with_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,sqlx=warn,tower_http=info".into()),
        );
    // The trace layers have their own filters, so RUST_LOG only affects the logs.
    let traces = provider.as_ref().map(|provider| {
        let tracer = provider.tracer(env!("CARGO_PKG_NAME"));
        let spans = tracing_opentelemetry::layer()
            .with_tracer(tracer.clone())
            .with_location(false)
            .with_threads(false)
            .with_target(false)
            .with_filter(Targets::new().with_target(env!("CARGO_PKG_NAME"), Level::INFO));
        let queries = SqlxSpans::new(tracer, db)
            .with_filter(Targets::new().with_target(SQLX_TARGET, Level::DEBUG));
        spans.and_then(queries)
    });
    tracing_subscriber::registry()
        .with(logs)
        .with(traces)
        .init();

    // Losing traces must not take the app down.
    if let Some(error) = error {
        tracing::error!(%error, "traces are not exported");
    }
    provider
}

/// `None` when no endpoint is configured (local development, tracing turned off).
fn build_provider() -> Option<Result<SdkTracerProvider, ExporterBuildError>> {
    let configured = [
        "OTEL_EXPORTER_OTLP_ENDPOINT",
        "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
    ]
    .iter()
    .any(|key| env::var(key).is_ok_and(|v| !v.is_empty()));
    if !configured {
        return None;
    }
    global::set_text_map_propagator(TraceContextPropagator::new());
    // The resource reads OTEL_SERVICE_NAME by itself, but not OTEL_SERVICE_VERSION.
    let version = env::var("OTEL_SERVICE_VERSION").ok();
    let resource = Resource::builder()
        .with_attributes(version.map(|v| KeyValue::new("service.version", v)))
        .build();
    Some(SpanExporter::builder().with_http().build().map(|exporter| {
        SdkTracerProvider::builder()
            .with_resource(resource)
            .with_batch_exporter(exporter)
            .build()
    }))
}

/// Server span of a request, continuing the trace started by Railway's edge.
pub fn request_span(req: &Request) -> Span {
    let method = req.method().as_str();
    let route = req.extensions().get::<MatchedPath>().map(|p| p.as_str());
    let span = tracing::info_span!(
        "http",
        otel.name = format!("{method} {}", route.unwrap_or("static")),
        otel.kind = "server",
    );
    let parent = global::get_text_map_propagator(|p| p.extract(&HeaderExtractor(req.headers())));
    // Fails only when traces are off.
    let _ = span.set_parent(parent);
    span.set_attribute("http.request.method", method.to_string());
    if let Some(route) = route {
        span.set_attribute("http.route", route.to_string());
    }
    span
}

pub fn on_response<B>(response: &Response<B>, latency: Duration, span: &Span) {
    let status = response.status();
    span.set_attribute("http.response.status_code", i64::from(status.as_u16()));
    if status.is_server_error() {
        span.set_status(Status::error(""));
    }
    DefaultOnResponse::new()
        .level(Level::INFO)
        .on_response(response, latency, span);
}

const SQLX_TARGET: &str = "sqlx::query";

/// sqlx has no spans, but it emits a `tracing` event when a statement completes, with its
/// text and duration. This turns each one into a client span, so every query is covered
/// (pool, connection or transaction) without touching the call sites.
///
/// Statements that run outside a trace are ignored: the worker polls the database every
/// couple of seconds, and each poll would otherwise be a trace of its own.
struct SqlxSpans {
    tracer: SdkTracer,
    attributes: Vec<KeyValue>,
}

impl SqlxSpans {
    fn new(tracer: SdkTracer, db: &PgConnectOptions) -> Self {
        let mut attributes = vec![
            KeyValue::new("db.system.name", "postgresql"),
            // Former name of the attribute, still the one many tools read.
            KeyValue::new("db.system", "postgresql"),
            KeyValue::new("server.address", db.get_host().to_string()),
            KeyValue::new("server.port", i64::from(db.get_port())),
        ];
        if let Some(name) = db.get_database() {
            attributes.push(KeyValue::new("db.namespace", name.to_string()));
        }
        Self { tracer, attributes }
    }
}

impl<S: Subscriber> Layer<S> for SqlxSpans {
    fn on_event(&self, event: &Event<'_>, _: layer::Context<'_, S>) {
        let end = SystemTime::now();
        let parent = Context::current();
        if !parent.span().span_context().is_valid() {
            return;
        }
        let mut statement = Statement::default();
        event.record(&mut statement);
        let Some(elapsed) = statement.elapsed else {
            return;
        };
        let sql = statement.sql();
        let (operation, table) = describe(sql);
        let mut attributes = self.attributes.clone();
        attributes.push(KeyValue::new("db.operation.name", operation.clone()));
        // Values are always bound, never interpolated: the text holds no user data.
        attributes.push(KeyValue::new("db.query.text", sql.to_string()));
        attributes.push(KeyValue::new(
            "db.response.returned_rows",
            statement.rows_returned as i64,
        ));
        let name = match table {
            Some(table) => {
                attributes.push(KeyValue::new("db.collection.name", table.to_string()));
                format!("{operation} {table}")
            }
            None => operation,
        };
        self.tracer
            .span_builder(name)
            .with_kind(SpanKind::Client)
            .with_start_time(end - elapsed)
            .with_attributes(attributes)
            .start_with_context(&self.tracer, &parent)
            .end_with_timestamp(end);
    }
}

/// Fields of the event emitted by `sqlx_core::logger::QueryLogger`.
#[derive(Default)]
struct Statement {
    /// First four words of the statement.
    summary: String,
    /// Full text, empty when the summary already says it all.
    text: String,
    rows_returned: u64,
    elapsed: Option<Duration>,
}

impl Statement {
    fn sql(&self) -> &str {
        match self.text.trim() {
            "" => &self.summary,
            text => text,
        }
    }
}

impl Visit for Statement {
    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "summary" => self.summary = value.to_string(),
            "db.statement" => self.text = value.to_string(),
            _ => {}
        }
    }
    fn record_u64(&mut self, field: &Field, value: u64) {
        if field.name() == "rows_returned" {
            self.rows_returned = value;
        }
    }
    fn record_f64(&mut self, field: &Field, value: f64) {
        if field.name() == "elapsed_secs" {
            self.elapsed = Duration::try_from_secs_f64(value).ok();
        }
    }
    fn record_debug(&mut self, _: &Field, _: &dyn std::fmt::Debug) {}
}

/// Operation and main table of a statement, to name its span.
fn describe(sql: &str) -> (String, Option<&str>) {
    let mut words = sql.split_whitespace();
    let operation = words.next().unwrap_or("QUERY").to_uppercase();
    let table = match operation.as_str() {
        "UPDATE" => words.next(),
        "INSERT" => words.nth(1),
        _ => words
            .find(|w| w.eq_ignore_ascii_case("FROM"))
            .and_then(|_| words.next()),
    }
    .map(|w| w.trim_end_matches([')', ',', ';']))
    .filter(|w| !w.is_empty() && w.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
    (operation, table)
}

#[cfg(test)]
mod tests {
    use super::describe;

    #[test]
    fn names_the_operation_and_table_of_a_statement() {
        for (sql, operation, table) in [
            ("SELECT 1", "SELECT", None),
            (
                "SELECT id, name\n FROM games WHERE id = $1",
                "SELECT",
                Some("games"),
            ),
            (
                "SELECT EXISTS (SELECT 1 FROM teams)",
                "SELECT",
                Some("teams"),
            ),
            ("SELECT n FROM (SELECT 1 AS n) t", "SELECT", None),
            (
                "UPDATE emails SET status = 'sent'",
                "UPDATE",
                Some("emails"),
            ),
            (
                "insert into photos (id) VALUES ($1)",
                "INSERT",
                Some("photos"),
            ),
            (
                "DELETE FROM sessions WHERE expires_at < now()",
                "DELETE",
                Some("sessions"),
            ),
            ("COMMIT", "COMMIT", None),
        ] {
            assert_eq!(describe(sql), (operation.to_string(), table), "{sql}");
        }
    }
}
