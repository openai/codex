use anyhow::Context;
use opentelemetry::global;
use opentelemetry::trace::TracerProvider as _;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::SdkTracerProvider;
use std::sync::Arc;
use tracing::dispatcher::DefaultGuard;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

/// Runs this libtest case alone so its process-wide subscriber sees worker spans.
/// Returns true in the parent once the child has passed. The child runs the test body.
pub async fn run_in_trace_subprocess() -> anyhow::Result<bool> {
    const CHILD: &str = "CODEX_TRACE_TEST_CHILD";
    if std::env::var_os(CHILD).is_some() {
        return Ok(false);
    }
    let thread = std::thread::current();
    let name = thread.name().context("libtest case name")?;
    let output = tokio::process::Command::new(std::env::current_exe()?)
        .args(["--exact", name])
        .env(CHILD, "1")
        .output()
        .await?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    anyhow::ensure!(
        output.status.success() && stdout.contains("1 passed"),
        "isolated {name} failed: {stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(true)
}

/// Receives named trace events on a test's current-thread runtime.
/// Subscribe before creating the fixture and keep the guard until its tasks finish
/// so live spans never cross tracing registries.
pub struct NamedTraceEvents {
    events: tokio::sync::mpsc::UnboundedReceiver<()>,
    _subscriber: Arc<DefaultGuard>,
    _interest_cache_guard: tracing::Dispatch,
}

impl NamedTraceEvents {
    pub fn subscribe(name: &'static str) -> Self {
        let [events] = Self::subscribe_many([name]);
        events
    }

    /// Collect each event independently under one tracing registry.
    pub fn subscribe_many<const N: usize>(names: [&'static str; N]) -> [Self; N] {
        struct EventLayer {
            name: &'static str,
            sender: tokio::sync::mpsc::UnboundedSender<()>,
        }
        impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for EventLayer {
            fn on_event(
                &self,
                event: &tracing::Event<'_>,
                _: tracing_subscriber::layer::Context<'_, S>,
            ) {
                if event.metadata().name() == self.name {
                    let _ = self.sender.send(());
                }
            }
        }

        let mut layers = Vec::with_capacity(N);
        let receivers = names.map(|name| {
            let (sender, events) = tokio::sync::mpsc::unbounded_channel();
            layers.push(EventLayer { name, sender });
            events
        });
        // Keep a parallel test without a subscriber from caching this event as disabled.
        let interest_cache_guard =
            tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        let subscriber = Arc::new(tracing_subscriber::registry().with(layers).set_default());
        tracing::callsite::rebuild_interest_cache();
        receivers.map(|events| Self {
            events,
            _subscriber: Arc::clone(&subscriber),
            _interest_cache_guard: interest_cache_guard.clone(),
        })
    }

    pub async fn next(&mut self) -> anyhow::Result<()> {
        tokio::time::timeout(std::time::Duration::from_secs(10), self.events.recv())
            .await
            .context("timed out waiting for trace event")?
            .context("trace collector closed")
    }
}

pub struct TestTracingContext {
    _provider: SdkTracerProvider,
    _guard: DefaultGuard,
}

pub fn install_test_tracing(tracer_name: &str) -> TestTracingContext {
    global::set_text_map_propagator(TraceContextPropagator::new());

    let provider = SdkTracerProvider::builder().build();
    let tracer = provider.tracer(tracer_name.to_string());
    let subscriber =
        tracing_subscriber::registry().with(tracing_opentelemetry::layer().with_tracer(tracer));

    TestTracingContext {
        _provider: provider,
        _guard: subscriber.set_default(),
    }
}
