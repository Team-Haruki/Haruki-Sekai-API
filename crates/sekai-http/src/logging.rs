//! Console logging shared by every binary: an `EnvFilter` seeded from the
//! config's log level and a coloured one-line formatter that also prints the
//! fields of enclosing spans.

use std::fmt;

use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::fmt::format::{FormatEvent, FormatFields, Writer};
use tracing_subscriber::fmt::FmtContext;
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::Layer;

const COLOR_GREEN: &str = "\x1b[32m";
const COLOR_BLUE: &str = "\x1b[34m";
const COLOR_MAGENTA: &str = "\x1b[35m";
const COLOR_YELLOW: &str = "\x1b[33m";
const COLOR_RED: &str = "\x1b[31m";
const COLOR_CYAN: &str = "\x1b[36m";
const COLOR_WHITE: &str = "\x1b[37m";
const COLOR_DARK_ORANGE: &str = "\x1b[38;5;208m";
const COLOR_CYAN1: &str = "\x1b[38;5;51m";
const COLOR_DARK_SLATE_GRAY1: &str = "\x1b[38;5;123m";
const COLOR_BRIGHT_BLUE: &str = "\x1b[94m";
const COLOR_BRIGHT_MAGENTA: &str = "\x1b[95m";
const COLOR_BRIGHT_CYAN: &str = "\x1b[96m";
const COLOR_RESET: &str = "\x1b[0m";

const COMPONENT_MAIN: &str = "main";

/// The crates of this workspace. Their events take `backend.log_level`, every
/// other target `warn`. Code that moved from the app crate into a workspace
/// crate therefore logs at the same default level as before.
pub const WORKSPACE_TARGETS: [&str; 5] = [
    "haruki_sekai_api",
    "sekai_core",
    "sekai_crypto",
    "sekai_http",
    "sekai_internal",
];

/// The default filter directives for `level`: each workspace crate at
/// `level`, everything else at `warn`.
pub fn default_directives(level: &str) -> String {
    let mut directives: Vec<String> = WORKSPACE_TARGETS
        .iter()
        .map(|target| format!("{target}={level}"))
        .collect();
    directives.push("warn".to_string());
    directives.join(",")
}

/// Initialize logging. `default_level` (from backend.log_level) sets the
/// workspace crates' level when RUST_LOG is not set; RUST_LOG always takes
/// precedence.
pub fn init(default_level: &str) {
    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .or_else(|_| tracing_subscriber::EnvFilter::try_new(default_directives(default_level)))
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(default_directives("info")));
    let _ = subscriber(env_filter, std::io::stdout).try_init();
}

fn subscriber<W>(
    filter: tracing_subscriber::EnvFilter,
    writer: W,
) -> impl Subscriber + Send + Sync + 'static
where
    W: for<'a> tracing_subscriber::fmt::MakeWriter<'a> + Send + Sync + 'static,
{
    tracing_subscriber::registry()
        .with(filter)
        .with(SpanFieldsLayer)
        .with(
            tracing_subscriber::fmt::layer()
                .event_format(ColoredFormatter)
                .with_writer(writer),
        )
}

/// Fields of a span as the formatter prints them, recorded once when the
/// span opens (and on `record`) with the same visitor as event fields.
#[derive(Default)]
struct SpanFields(EventVisitor);

/// Stores each span's fields in its extensions so the formatter can show
/// them on the events inside it (`#[instrument]` puts `region` there).
struct SpanFieldsLayer;

impl<S> Layer<S> for SpanFieldsLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else {
            return;
        };
        let mut fields = SpanFields::default();
        attrs.record(&mut fields.0);
        span.extensions_mut().insert(fields);
    }

    fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else {
            return;
        };
        let mut extensions = span.extensions_mut();
        if let Some(fields) = extensions.get_mut::<SpanFields>() {
            values.record(&mut fields.0);
        }
    }
}

struct ColoredFormatter;

impl<S, N> FormatEvent<S, N> for ColoredFormatter
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> fmt::Result {
        let metadata = event.metadata();
        let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f");
        let level = level_name(metadata.level());
        let level_color = level_color(metadata.level());
        let component = component_name(metadata.target());
        let component_color = component_color(component);
        let mut visitor = EventVisitor::default();
        event.record(&mut visitor);
        // Fields of the enclosing spans, innermost first: the event's own
        // region/user win, span fields follow the event's. Events outside
        // any span print exactly as before.
        if let Some(scope) = ctx.event_scope() {
            for span in scope {
                if let Some(fields) = span.extensions().get::<SpanFields>() {
                    visitor.inherit(&fields.0);
                }
            }
        }

        let identity_tags = visitor.identity_tags();
        let after_component = if identity_tags.is_empty() { " " } else { "" };
        let after_identity = if identity_tags.is_empty() { "" } else { " " };
        let fields = if visitor.fields.is_empty() {
            String::new()
        } else {
            format!(" {}", visitor.fields.join(" "))
        };
        let message = format!(
            "{}{}{}{}",
            COLOR_WHITE,
            visitor.message.unwrap_or_default(),
            fields,
            COLOR_RESET
        );

        writeln!(
            writer,
            "{}[{}]{}[{}{}{}][{}{}{}]{}{}{}{}",
            COLOR_DARK_SLATE_GRAY1,
            now,
            COLOR_RESET,
            level_color,
            level,
            COLOR_RESET,
            component_color,
            component,
            COLOR_RESET,
            after_component,
            identity_tags,
            after_identity,
            message
        )
    }
}

#[derive(Default)]
struct EventVisitor {
    message: Option<String>,
    region: Option<String>,
    user_id: Option<String>,
    fields: Vec<String>,
}

impl EventVisitor {
    /// Take what an enclosing span knows and this event does not.
    fn inherit(&mut self, span: &EventVisitor) {
        if self.region.is_none() {
            self.region = span.region.clone();
        }
        if self.user_id.is_none() {
            self.user_id = span.user_id.clone();
        }
        self.fields.extend(span.fields.iter().cloned());
    }

    fn record_value(&mut self, field: &Field, value: String) {
        match field.name() {
            "message" => {
                self.message = Some(value);
            }
            "region" | "server" | "server_region" if !value.trim().is_empty() => {
                self.region = Some(normalize_region(&value));
            }
            "user_id" if !value.trim().is_empty() => {
                self.user_id = Some(trim_debug_quotes(&value).to_string());
            }
            "log_message" => {
                self.fields.push(format!("message={value}"));
            }
            _ => {
                self.fields.push(format!("{}={}", field.name(), value));
            }
        }
    }

    fn identity_tags(&self) -> String {
        let mut tags = String::new();
        if let Some(region) = &self.region {
            tags.push_str(&format!("[{}{}{}]", COLOR_BLUE, region, COLOR_RESET));
        }
        if let Some(user_id) = &self.user_id {
            tags.push_str(&format!("[{}User-{}{}]", COLOR_CYAN1, user_id, COLOR_RESET));
        }
        tags
    }
}

impl Visit for EventVisitor {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.record_value(field, value.to_string());
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.record_value(field, value.to_string());
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.record_value(field, value.to_string());
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.record_value(field, value.to_string());
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.record_value(field, format!("{value:?}"));
    }
}

fn trim_debug_quotes(value: &str) -> &str {
    value.trim().trim_matches('"')
}

fn normalize_region(value: &str) -> String {
    match trim_debug_quotes(value) {
        "Jp" | "jp" => "JP".to_string(),
        "En" | "en" => "EN".to_string(),
        "Tw" | "tw" => "TW".to_string(),
        "Kr" | "kr" => "KR".to_string(),
        "Cn" | "cn" => "CN".to_string(),
        other => other.to_ascii_uppercase(),
    }
}

fn level_name(level: &Level) -> &'static str {
    match *level {
        Level::TRACE => "TRACE",
        Level::DEBUG => "DEBUG",
        Level::INFO => "INFO",
        Level::WARN => "WARNING",
        Level::ERROR => "ERROR",
    }
}

fn level_color(level: &Level) -> &'static str {
    match *level {
        Level::TRACE => COLOR_MAGENTA,
        Level::DEBUG => COLOR_BLUE,
        Level::INFO => COLOR_GREEN,
        Level::WARN => COLOR_DARK_ORANGE,
        Level::ERROR => COLOR_RED,
    }
}

fn component_name(target: &str) -> &str {
    let mut parts = target.split("::");
    match parts.next() {
        // A module that moved out of the app crate keeps its component name
        // (`sekai_http::server` is `server`, as `haruki_sekai_api::server` was).
        Some("sekai_core" | "sekai_crypto" | "sekai_http" | "sekai_internal") => {
            parts.next().unwrap_or(COMPONENT_MAIN)
        }
        Some("haruki_sekai_api") => match parts.next() {
            None => "main",
            Some(component @ ("api" | "client" | "updater")) => parts.next().unwrap_or(component),
            Some("db") => "db",
            Some("ingest_engine") => "ingest",
            Some("crypto") => "crypto",
            Some("models") => "models",
            Some(component) => component,
        },
        Some(component) => component,
        None => "main",
    }
}

fn component_color(component: &str) -> &'static str {
    match component {
        "main" => COLOR_BRIGHT_CYAN,
        "api" | "routes" | "handlers" => COLOR_GREEN,
        "client" | "sekai_client" => COLOR_BRIGHT_BLUE,
        "updater" | "scheduler" => COLOR_MAGENTA,
        "db" | "database" => COLOR_BLUE,
        "ingest" => COLOR_CYAN,
        "crypto" => COLOR_YELLOW,
        "models" | "config" => COLOR_BRIGHT_MAGENTA,
        _ => COLOR_BRIGHT_CYAN,
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    use super::*;

    #[derive(Clone, Default)]
    struct Buffer(Arc<Mutex<Vec<u8>>>);

    impl Write for Buffer {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Buffer {
        type Writer = Buffer;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    impl Buffer {
        /// Output lines with the timestamp cut out.
        fn lines(&self) -> Vec<String> {
            let text = String::from_utf8(self.0.lock().unwrap().clone()).unwrap();
            text.lines()
                .map(|line| {
                    let (_, rest) = line.split_once(']').expect("timestamp");
                    rest.to_string()
                })
                .collect()
        }
    }

    fn filter() -> tracing_subscriber::EnvFilter {
        tracing_subscriber::EnvFilter::new("haruki_sekai_api=debug,warn")
    }

    fn events_without_spans() {
        tracing::info!(target: "haruki_sekai_api::client::sekai_client", region = "cn", "hello");
        tracing::warn!(target: "haruki_sekai_api::updater::master", user_id = "42", count = 3, "plain");
        tracing::error!(target: "haruki_sekai_api", "top");
    }

    // Lines outside any span keep the exact bytes of the previous
    // `fmt().event_format(..)` setup.
    #[test]
    fn lines_without_spans_are_unchanged() {
        let current = Buffer::default();
        tracing::subscriber::with_default(
            subscriber(filter(), current.clone()),
            events_without_spans,
        );
        let legacy = Buffer::default();
        let legacy_subscriber = tracing_subscriber::fmt()
            .event_format(ColoredFormatter)
            .with_env_filter(filter())
            .with_writer(legacy.clone())
            .finish();
        tracing::subscriber::with_default(legacy_subscriber, events_without_spans);
        assert_eq!(current.lines(), legacy.lines());
        assert_eq!(
            current.lines(),
            vec![
                "\x1b[0m[\x1b[32mINFO\x1b[0m][\x1b[94msekai_client\x1b[0m][\x1b[34mCN\x1b[0m] \x1b[37mhello\x1b[0m",
                "\x1b[0m[\x1b[38;5;208mWARNING\x1b[0m][\x1b[96mmaster\x1b[0m][\x1b[38;5;51mUser-42\x1b[0m] \x1b[37mplain count=3\x1b[0m",
                "\x1b[0m[\x1b[31mERROR\x1b[0m][\x1b[96mmain\x1b[0m] \x1b[37mtop\x1b[0m",
            ]
        );
    }

    #[test]
    fn events_inside_spans_show_the_span_fields() {
        let out = Buffer::default();
        tracing::subscriber::with_default(subscriber(filter(), out.clone()), || {
            let span = tracing::info_span!(
                target: "haruki_sekai_api::client::sekai_client",
                "request",
                region = ?"Jp",
                path = "/api/{server}/system"
            );
            let _entered = span.enter();
            tracing::info!(target: "haruki_sekai_api::client::sekai_client", "inside");
            tracing::info!(target: "haruki_sekai_api::client::sekai_client", region = "kr", "own region wins");
        });
        assert_eq!(
            out.lines(),
            vec![
                "\x1b[0m[\x1b[32mINFO\x1b[0m][\x1b[94msekai_client\x1b[0m][\x1b[34mJP\x1b[0m] \x1b[37minside path=/api/{server}/system\x1b[0m",
                "\x1b[0m[\x1b[32mINFO\x1b[0m][\x1b[94msekai_client\x1b[0m][\x1b[34mKR\x1b[0m] \x1b[37mown region wins path=/api/{server}/system\x1b[0m",
            ]
        );
    }

    // Workspace crates log at the configured level, others at `warn`.
    #[test]
    fn default_directives_cover_every_workspace_crate() {
        assert_eq!(
            default_directives("debug"),
            "haruki_sekai_api=debug,sekai_core=debug,sekai_crypto=debug,sekai_http=debug,sekai_internal=debug,warn"
        );
        let out = Buffer::default();
        let filter = tracing_subscriber::EnvFilter::new(default_directives("info"));
        tracing::subscriber::with_default(subscriber(filter, out.clone()), || {
            tracing::info!(target: "sekai_http::server", "kept");
            tracing::info!(target: "hyper::proto", "dropped");
            tracing::debug!(target: "sekai_http::server", "dropped");
        });
        assert_eq!(out.lines().len(), 1);
    }

    // Modules moved out of the app crate print the component they printed
    // before the move.
    #[test]
    fn moved_modules_keep_their_component() {
        assert_eq!(component_name("haruki_sekai_api::server"), "server");
        assert_eq!(component_name("sekai_http::server"), "server");
        assert_eq!(component_name("sekai_core::manifest"), "manifest");
        assert_eq!(component_name("sekai_crypto"), "main");
        assert_eq!(component_name("hyper::proto"), "hyper");
        assert_eq!(component_name("haruki_sekai_api"), "main");
        assert_eq!(component_name("haruki_sekai_api::api::routes"), "routes");
    }
}
