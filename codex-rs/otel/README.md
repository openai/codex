# codex-otel

`codex-otel` is the OpenTelemetry integration crate for Codex. It provides:

- Provider wiring for log/trace/metric exporters (`codex_otel::OtelProvider`
  and `codex_otel::provider`).
- Session-scoped business event emission via `codex_otel::SessionTelemetry`.
- Low-level metrics APIs via `codex_otel::metrics`.
- Trace-context helpers via `codex_otel::trace_context` and crate-root re-exports.

## Send telemetry to a managed gateway

With a managed `[gateway]` enrollment and OAuth header delivery,
select the gateway independently for each signal in the OTEL configuration.

```toml
[otel]
exporter = "gateway"
metrics_exporter = "gateway"
trace_exporter = "gateway"
```

Codex sends binary OTLP/HTTP to `/v1/logs`, `/v1/metrics` and `/v1/traces`
under the enrolled Gateway URL. It uses the saved Gateway OAuth session
even when another provider handles inference. The default is `Authorization: Bearer`.
If your Gateway uses a custom header, set the same header in managed
`requirements.toml` for inference and telemetry.

```toml
[gateway.auth.delivery]
kind = "header"
name = "X-Gateway-Authorization"
```

Codex sends only the Gateway credential on telemetry requests. Bundle fetches
continue to use `Authorization: Bearer`. The exporter requires header delivery.

While managed OAuth discovery is pending, the signal stays
off until the resolved configuration loads. Sign in to the gateway normally.
Background exports never open a browser and require a usable login. A 401
permits one refresh and replay of the original batch. Redirects are disabled.

Use a conventional `otlp-http` exporter for a separate collector. It never
receives the gateway login. A headers helper and gateway OAuth cannot supply
credentials to the same exporter. Existing prompt and response logging
preferences still apply.

## Tracing and logs

Create an OTEL provider from `OtelSettings`. The provider also configures
metrics (when enabled), then attach its layers to your `tracing_subscriber`
registry:

```rust
use codex_http_client::{HttpClientFactory, OutboundProxyPolicy};
use codex_otel::OtelExporter;
use codex_otel::OtelHttpProtocol;
use codex_otel::OtelSettings;
use codex_otel::OtelProvider;
use tracing_subscriber::prelude::*;

let settings = OtelSettings {
    headers_helper: None,
    http_client_factory: HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
    environment: "dev".to_string(),
    service_name: "codex-cli".to_string(),
    service_version: env!("CARGO_PKG_VERSION").to_string(),
    exporter: OtelExporter::OtlpHttp {
        auth: None,
        endpoint: "https://otlp.example.com".to_string(),
        headers: std::collections::HashMap::new(),
        protocol: OtelHttpProtocol::Binary,
        tls: None,
    },
    trace_exporter: OtelExporter::OtlpHttp {
        auth: None,
        endpoint: "https://otlp.example.com".to_string(),
        headers: std::collections::HashMap::new(),
        protocol: OtelHttpProtocol::Binary,
        tls: None,
    },
    metrics_exporter: OtelExporter::None,
    runtime_metrics: false,
    span_attributes: std::collections::HashMap::new(),
    resource_attributes: std::collections::HashMap::new(),
    tracestate: std::collections::BTreeMap::new(),
};

if let Some(provider) = OtelProvider::try_new(&settings)? {
    let registry = tracing_subscriber::registry()
        .with(provider.logger_layer())
        .with(provider.tracing_layer());
    registry.init();
}
```

### Custom resource attributes

Use one string-to-string map to attach resource metadata to explicitly configured
OTLP log, trace, and metric destinations (HTTP or gRPC):

```toml
[otel.resource_attributes]
"deployment.team.name" = "platform"
"deployment.environment.name" = "production"
```

These values appear on OTLP `ResourceLogs`, `ResourceSpans`, and
`ResourceMetrics`, not on individual records, spans, or metric data points.
They are not sent to Codex's built-in analytics exporter. Configuring resource
metadata does not enable any exporter or change analytics consent.

SDK resource detection is retained. Precedence, from highest to lowest, is:
Codex-owned built-ins, configured resource attributes, then SDK-detected attributes
(including `OTEL_RESOURCE_ATTRIBUTES`). `service.name`, `service.version`, `env`,
and `host.name` are reserved even on signals that do not emit all of them.
Metrics also preserve their detected `os` and `os_version` values. Omitting the
map leaves existing resources unchanged. Existing environment-variable handling
is preserved, but no environment variables or intermediary collector are required
to configure this map.

An empty attribute key is ignored with a startup warning; other valid entries
are retained. Values must be strings. Managed requirements can set individual
keys in the same map: higher-priority managed values win while unrelated user
keys remain editable. Built-in precedence still applies to managed metadata.
Treat these values as exported metadata and do not put credentials in them.

Configured span attributes and W3C tracestate member fields are applied to
exported trace spans and propagated trace context:

```toml
[otel.span_attributes]
"example.trace_attr" = "enabled"

[otel.tracestate.example]
alpha = "one"
beta = "two"
```

Configured tracestate members and encoded values must be valid W3C tracestate.
Each nested table is encoded as semicolon-separated `key:value` fields inside
that member. If propagated trace context already has the named member, Codex
upserts configured fields and preserves other fields in that member. This
config shape does not support setting opaque tracestate member values. Invalid
trace metadata entries are ignored during config load and reported as startup
warnings.

## SessionTelemetry (events)

`SessionTelemetry` adds consistent metadata to tracing events and helps record
Codex-specific session events. Rich session/business events should go through
`SessionTelemetry`; subsystem-owned audit events can stay with the owning subsystem.

```rust
use codex_otel::SessionTelemetry;

let manager = SessionTelemetry::new(
    conversation_id,
    model,
    slug,
    account_id,
    account_email,
    auth_mode,
    originator,
    log_user_prompts,
    terminal_type,
    session_source,
);

manager.user_prompt(&prompt_items);
```

### Additional context key logs

On `codex_otel.log_only`, `codex.additional_context_key` records one event per submitted key on each
accepted request or steer (`key_source=additional_context`) and one per
registered section on each WorldState build (`key_source=world_state`).
Both paths log with the getter on or off. A submitted key and a section can
have the same name. The generated key index does not count as a submission.

Extension sections always report `can_defer=false` so their checkpoints
can advance even when they emit no text.

For coverage gaps, filter to `can_defer=true` and group by `slug` and
`selection`. Protected sections report `can_defer=false` and always use
normal rendering, even if the catalog omits them. `listed` and `unlisted`
describe membership in a configured list. `missing_list` means the field
was absent or null. Only eligible, unlisted or unconfigured keys can be
deferred when `getter_enabled=true`.

`value_bytes` is the exact UTF-8 length of a submitted value before
truncation, including zero for an empty value. WorldState sections have no
submitted value and omit the field. Logging never renders a section.
The event includes the key, client and session metadata, and available user
and account IDs. It omits values, entry names and emails. Submitted keys stay
out of metric labels.

On `codex_otel.trace_safe`, the event covers only registered WorldState sections.
It records `thread_id`, `turn_id`, the session SKU when available, catalog
membership and the rendered payload’s `byte_count`. The
`codex.world_state.byte_count` histogram groups nonempty renders by section
`key` and `delivery`. A retained section can report zero bytes in the log.

### Skill invocation logs

`codex.skill_invocation` records explicit skill injection and detected implicit use,
including reads through the skills tools. It contains `skill.name`,
`skill.invocation_type` (`explicit` or `implicit`), `conversation.id`, `turn.id`,
model and client metadata, and available `skill.scope`, `skill.plugin_id`,
`user.id`, and `user.account_id`. The user ID identifies the authenticated ChatGPT
user; the account ID identifies the workspace. Missing identity fields are omitted,
including the user ID for API-key authentication.

The event excludes skill contents, descriptions, resource paths, email addresses,
prompts, tool arguments, and tool output. It reports detected use, not successful
task completion. Shell-based implicit detection is best effort and is deduplicated
per skill within a turn; explicit injection and later implicit access are distinct
events. Skill-tool reads retain their existing invocation behavior.

Skill events use the existing OTEL log exporter and are included automatically
when `otel.exporter` points to an OTLP HTTP or gRPC destination. The default
`otel.exporter = "none"` exports no logs. No additional configuration or skill-event
opt-in is required; the destination also receives the other existing log events.

```toml
[otel]
exporter = { otlp-http = { endpoint = "https://collector.example.com/v1/logs", protocol = "json" } }
```

### Agent response logs

Set `otel.log_agent_responses = true` with an OTLP HTTP or gRPC log exporter to
emit `codex.agent_response` for completed assistant messages explicitly marked
`final_answer`. The default is false, independent of `otel.log_user_prompt`;
disabled response logging emits no event. Main agents and spawned task agents
are included. Internal/review/compaction/memory agents, commentary, untagged
messages, streaming deltas, tool-generated async messages, and history replay
are excluded. Plans are preserved and memory-citation markup is removed from
the exported copy without changing the stored answer.

Opting in exports potentially sensitive response text, including subagent work
absent from the main answer, to your log destination. Text is sent only to logs,
capped at 65,536 UTF-8 bytes at a character boundary, without a truncation notice.
`response_length` is the original byte count after citation removal, and
`response_truncated` indicates whether the cap removed text.
The log-only target is excluded from trace export, local state logs, and the
feedback log buffer.

Events include standard session attributes, `agent.type` (`main` or `subagent`),
`turn.id`, and `item.id`. `conversation.id` identifies the emitting thread.
Available lineage includes `parent.conversation.id`, `parent.turn.id`,
`root.turn.id`, and `initiating.agent.path`. The parent conversation is the
structural owner; the parent turn is the trigger and may belong to another
agent. They are not a guaranteed matching pair or a supported Compliance API join.
Completion is logged even if the turn later fails. Duplicate item completions
are suppressed within a turn; delivery retains the existing best-effort exporter
behavior, without an exactly-once guarantee.

`AgentResponseLogger` owns filtering, text preparation, and per-turn deduplication.
Core supplies completed raw items and step attribution, retaining the logger in
the existing turn extension data; it does not own response-logging policy.

### Guardian assessment logs

Set `otel.log_guardian_assessments = true` with an OTLP HTTP or gRPC log exporter
to emit `codex.guardian_assessment` once a synchronous Guardian review finishes.
The default is false. Events include the reviewed conversation, turn, review and
target item IDs, status, risk level, user authorization and rationale. `outcome`
is `allow` or `deny` for a completed model assessment and absent for review errors,
timeouts and cancellations, including fail-closed denials. Low-risk approvals
may contain the reviewer's generic fallback explanation.

Rationales can contain sensitive content. The exported copy is capped at 65,536
UTF-8 bytes at a character boundary; `rationale_length` records the original byte
count and `rationale_truncated` indicates truncation. The log-only target is
excluded from trace export, local state logs and the feedback log buffer. This
does not add content to the main model's conversation or grant it log read access.
Cached V2 approvals do not create a synchronous assessment and are not included.
Delivery uses the existing best-effort OTLP exporter.

## Metrics (OTLP or in-memory)

Modes:

- OTLP: exports metrics via the OpenTelemetry OTLP exporter (HTTP or gRPC).
- In-memory: records via `opentelemetry_sdk::metrics::InMemoryMetricExporter` for tests/assertions; call `shutdown()` to flush.

Record a histogram once. The OTLP provider keeps the original fixed buckets
(including custom boundaries) and exports a base-2 exponential histogram with
`v2` before the measurement. Examples include `codex.tool.call.v2.duration_ms`,
`codex.turn.v2.token_usage` and `exec_server_request_v2_duration_seconds`.
The two versions use independent readers with the same export interval and
shared OTLP transport. They arrive in separate requests, in either order, so
a collector can reject exponential histograms independently. Query
one version at a time to avoid double counting. Built-in Statsig exclusions
apply to both names. Host-owned global meters choose their own aggregation.

Configured OTLP metrics exporters (HTTP or gRPC) default to delta temporality. Set
`OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE=cumulative` for backends that require
cumulative metrics. The values `delta`, `cumulative`, and `lowmemory` are case-insensitive;
unset, empty, or unrecognized values retain the delta default. This setting does not change
the built-in Statsig exporter or on-demand runtime snapshots.

`codex-otel` also provides `OtelExporter::Statsig`, a shorthand for exporting OTLP/HTTP JSON metrics
to Statsig using Codex-internal defaults.

Statsig ingestion (OTLP/HTTP JSON) example:

```rust
use codex_otel::config::{OtelExporter, OtelHttpProtocol};

let metrics = MetricsClient::new(MetricsConfig::otlp(
    "dev",
    "codex-cli",
    env!("CARGO_PKG_VERSION"),
    OtelExporter::OtlpHttp {
        auth: None,
        endpoint: "https://api.statsig.com/otlp".to_string(),
        headers: std::collections::HashMap::from([(
            "statsig-api-key".to_string(),
            std::env::var("STATSIG_SERVER_SDK_SECRET")?,
        )]),
        protocol: OtelHttpProtocol::Json,
        tls: None,
    },
))?;

metrics.counter("codex.session_started", 1, &[("source", "tui")])?;
metrics.histogram("codex.request_latency", 83, &[("route", "chat")])?;
```

In-memory (tests):

```rust
let exporter = InMemoryMetricExporter::default();
let metrics = MetricsClient::new(MetricsConfig::in_memory(
    "test",
    "codex-cli",
    env!("CARGO_PKG_VERSION"),
    exporter.clone(),
))?;
metrics.counter("codex.turns", 1, &[("model", "gpt-5.1")])?;
metrics.shutdown()?; // flushes in-memory exporter
```

## WebSocket continuation

`codex.websocket.continuation` counts `response.create` send attempts, including
failed sends. It carries existing session tags plus `mode` (`incremental`/`full`),
`phase` (`warmup`/`generation`), and `reason`:

| Reason                | Meaning                                                                                      |
| --------------------- | -------------------------------------------------------------------------------------------- |
| `incremental`         | Send the previous response ID and new input.                                                 |
| `no_previous_request` | First request from a fresh client.                                                           |
| `restored_history`    | First request after loading resumed or forked history.                                       |
| `connection_closed`   | Full input after observing the previous socket closed.                                       |
| `other`               | Full input for another reason, such as changed input/settings or unavailable response state. |

Per-socket backend metrics label a resend after reconnect as `initial`; this client
metric retains the first reset reason through reconnect failures and turn boundaries.
Include warmups (`generate=false`), which can send full input before an incremental
generation. Closes may be intentional; restored history includes manual resumes/forks.
This measures client send attempts, not disconnect rates or engine cache reuse.

## Trace context

Trace propagation helpers remain separate from the session event emitter:

```rust
use codex_otel::current_span_w3c_trace_context;
use codex_otel::set_parent_from_w3c_trace_context;
```

## Shutdown

- `OtelProvider::shutdown()` stops the OTEL exporter.
- `SessionTelemetry::shutdown_metrics()` flushes and shuts down the metrics provider.

Both are optional because drop performs best-effort shutdown, but calling them
explicitly gives deterministic flushing (or a shutdown error if flushing does
not complete in time).
