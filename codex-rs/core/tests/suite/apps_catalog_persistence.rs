//! Inference and execution while an injected Apps catalog read races MCP startup.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicU8;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::Context;
use anyhow::Result;
use codex_connectors::AppsCatalogLoad;
use codex_connectors::AppsCatalogPersistence;
use codex_connectors::AppsDiscoveryRevision;
use codex_connectors::AppsMcpConfig;
use codex_connectors::ConnectorRuntimeIdentity;
use codex_connectors::ConnectorRuntimeSnapshot;
use codex_core::CodexAppsToolsCache;
use codex_core::CodexThread;
use codex_core::TurnInputRequest;
use codex_extension_api::ExtensionRegistryBuilder;
use codex_mcp::CODEX_APPS_MCP_SERVER_NAME;
use codex_mcp::ToolInfo;
use codex_protocol::mcp::McpServerInfo;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::EventMsg;
use codex_protocol::user_input::UserInput;
use core_test_support::apps_test_server::AppsTestServer;
use core_test_support::apps_test_server::AppsTestServerStartupControl;
use core_test_support::apps_test_server::HostedMessagingServer;
use core_test_support::apps_test_server::SEARCH_CALENDAR_LIST_TOOL;
use core_test_support::apps_test_server::SEARCH_CALENDAR_NAMESPACE;
use core_test_support::apps_test_server::apps_enabled_builder;
use core_test_support::responses;
use core_test_support::responses::mount_sse_once;
use core_test_support::skip_if_no_network;
use core_test_support::test_codex::TestCodex;
use core_test_support::wait_for_event;
use core_test_support::wait_for_mcp_server;
use core_test_support::wait_for_successful_turn;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use test_case::test_case;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::time::timeout;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::Request;
use wiremock::ResponseTemplate;
use wiremock::matchers::body_partial_json;

const TIMEOUT: Duration = Duration::from_secs(10);
type Snapshot = ConnectorRuntimeSnapshot<ToolInfo>;
type Reply = oneshot::Sender<Option<Snapshot>>;

type Write = (AppsDiscoveryRevision, Arc<Snapshot>);

struct Host {
    // The fixture starts one connection at a time.
    pending: Mutex<Option<oneshot::Receiver<Option<Snapshot>>>>,
    revision: Arc<AtomicU8>,
    reads: mpsc::UnboundedSender<Reply>,
    writes: mpsc::UnboundedSender<Write>,
}

impl AppsCatalogPersistence<ToolInfo> for Host {
    fn prefetch(
        &self,
        _: &ConnectorRuntimeIdentity,
        mcp: Option<&AppsMcpConfig>,
        _: AppsDiscoveryRevision,
    ) {
        assert!(mcp.is_some());
        let (reply, result) = oneshot::channel();
        *self.pending.lock().expect("prefetch lock") = Some(result);
        self.reads.send(reply).expect("fixture receives prefetch");
    }

    fn load<'a>(
        &'a self,
        _: &'a ConnectorRuntimeIdentity,
        _: Option<&'a AppsMcpConfig>,
        _: AppsDiscoveryRevision,
    ) -> AppsCatalogLoad<'a, ToolInfo> {
        let result = self.pending.lock().expect("prefetch lock").take();
        Box::pin(async move { result?.await.ok()? })
    }

    fn discovery_revision(
        &self,
        _: &ConnectorRuntimeIdentity,
        _: Option<&AppsMcpConfig>,
    ) -> Option<AppsDiscoveryRevision> {
        Some(AppsDiscoveryRevision(
            [self.revision.load(Ordering::SeqCst); 32],
        ))
    }

    fn store(
        &self,
        _: &ConnectorRuntimeIdentity,
        _: Option<&AppsMcpConfig>,
        revision: AppsDiscoveryRevision,
        _: &McpServerInfo,
        snapshot: Arc<Snapshot>,
    ) {
        self.pending.lock().expect("prefetch lock").take();
        let _ = self.writes.send((revision, snapshot));
    }
}

/// The first thread produces a real snapshot. Peers register the same endpoint
/// in the same runtime, so they can only reuse that snapshot via host storage.
struct Fixture {
    seed: TestCodex,
    saved: Arc<Snapshot>,
    responses: MockServer,
    mcp: MockServer,
    startup: AppsTestServerStartupControl,
    revision: Arc<AtomicU8>,
    reads: mpsc::UnboundedReceiver<Reply>,
    writes: mpsc::UnboundedReceiver<Write>,
}

impl Fixture {
    async fn new() -> Result<Self> {
        // Initialization can block this MCP endpoint while inference and the
        // backend directory continue on the other server.
        let responses = responses::start_mock_server().await;
        let directory = AppsTestServer::mount(&responses).await?;
        let mcp = responses::start_mock_server().await;
        let (endpoint, startup) = AppsTestServer::mount_with_startup_control(&mcp).await?;
        let mut extensions = ExtensionRegistryBuilder::new();
        extensions.mcp_server_contributor(Arc::new(HostedMessagingServer(format!(
            "{}/api/codex/ps/mcp",
            endpoint.chatgpt_base_url
        ))));
        let revision = Arc::new(AtomicU8::new(1));
        let (read_tx, mut reads) = mpsc::unbounded_channel();
        let (write_tx, mut writes) = mpsc::unbounded_channel();
        let host = Host {
            pending: Mutex::default(),
            revision: Arc::clone(&revision),
            reads: read_tx,
            writes: write_tx,
        };
        let release = startup.hold_next_successful_initialize();
        let seed = apps_enabled_builder(directory.chatgpt_base_url)
            .with_model_info_override("gpt-5.5", |model| model.supports_search_tool = false)
            .with_extensions(Arc::new(extensions.build()))
            .with_apps_tools_cache(CodexAppsToolsCache::with_persistence(host))
            .build_with_auto_env(&responses)
            .await?;
        let reply = timeout(TIMEOUT, reads.recv())
            .await?
            .context("seed prefetch")?;
        reply.send(None).expect("seed cache miss");
        release.send(())?;
        wait_for_mcp_server(&seed.codex, CODEX_APPS_MCP_SERVER_NAME).await?;
        let (revision_at_startup, saved) = writes.try_recv()?;
        assert_eq!(revision_at_startup.0, [1; 32]);
        Ok(Self {
            seed,
            saved,
            responses,
            mcp,
            startup,
            revision,
            reads,
            writes,
        })
    }

    async fn shutdown(self, peer: Arc<CodexThread>) -> Result<()> {
        peer.shutdown_and_wait().await?;
        self.seed.codex.shutdown_and_wait().await?;
        Ok(())
    }

    async fn peer(&mut self) -> Result<(Arc<CodexThread>, Reply)> {
        let thread = self
            .seed
            .thread_manager
            .start_thread(self.seed.start_thread_options().await)
            .await?
            .thread;
        let reply = timeout(TIMEOUT, self.reads.recv())
            .await?
            .context("peer prefetch")?;
        Ok((thread, reply))
    }
}

async fn start_turn(thread: &CodexThread) -> Result<()> {
    thread
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "List calendar events.".into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    wait_for_event(thread, |event| matches!(event, EventMsg::TurnStarted(_))).await;
    Ok(())
}

fn has_calendar(response: &responses::ResponseMock) -> bool {
    response
        .single_request()
        .tool_by_name(SEARCH_CALENDAR_NAMESPACE, SEARCH_CALENDAR_LIST_TOOL)
        .is_some()
}

#[tokio::test]
async fn cache_first_advertises_tools_while_execution_waits_for_live_startup() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let mut fixture = Fixture::new().await?;
    let release = fixture.startup.hold_next_successful_initialize();
    let (peer, reply) = fixture.peer().await?;
    reply
        .send(Some(fixture.saved.as_ref().clone()))
        .expect("pending cache read");
    let first = mount_sse_once(
        &fixture.responses,
        responses::sse(vec![
            responses::ev_response_created("call"),
            responses::ev_function_call_with_namespace(
                "list-events",
                SEARCH_CALENDAR_NAMESPACE,
                SEARCH_CALENDAR_LIST_TOOL,
                "{}",
            ),
            responses::ev_completed("call"),
        ]),
    )
    .await;
    let completion = mount_sse_once(&fixture.responses, responses::sse_completed("done")).await;
    start_turn(&peer).await?;
    wait_for_event(&peer, |event| {
        matches!(event, EventMsg::RawResponseItem(raw)
            if matches!(&raw.item, ResponseItem::FunctionCall { call_id, .. } if call_id == "list-events"))
    })
    .await;
    assert!(has_calendar(&first));
    assert!(peer.apps_tools_from_mcp_client().await.is_empty());
    assert!(completion.requests().is_empty());

    release.send(())?;
    wait_for_successful_turn(&peer).await;
    let output = completion
        .function_call_output_text("list-events")
        .context("tool call output")?;
    assert!(output.contains("calendar_list_events"), "{output}");
    let methods = fixture
        .mcp
        .received_requests()
        .await
        .expect("recorded MCP requests")
        .into_iter()
        .filter_map(|req| {
            req.body_json::<Value>().ok()?["method"]
                .as_str()
                .map(str::to_owned)
        })
        .filter(|method| method == "tools/list" || method == "tools/call")
        .collect::<Vec<_>>();
    assert_eq!(methods, ["tools/list", "tools/list", "tools/call"]);
    fixture.shutdown(peer).await
}

#[derive(Copy, Clone)]
enum Cached {
    Hit,
    Superseded,
    Miss,
}

#[test_case(Cached::Hit; "uses a cache hit after live failure")]
#[test_case(Cached::Superseded; "rejects a superseded discovery revision")]
#[test_case(Cached::Miss; "isolates the peer from the seed's live tools")]
#[tokio::test]
async fn failed_startup_waits_for_the_connections_cache_read(cached: Cached) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let mut fixture = Fixture::new().await?;
    fixture.startup.fail_next_initialize_attempts(usize::MAX);
    let (peer, reply) = fixture.peer().await?;
    assert!(
        wait_for_mcp_server(&peer, CODEX_APPS_MCP_SERVER_NAME)
            .await
            .is_err()
    );

    let response = mount_sse_once(&fixture.responses, responses::sse_completed("done")).await;
    start_turn(&peer).await?;
    // With a failed MCP client the only remaining source is the pending read.
    assert!(
        timeout(Duration::from_millis(250), wait_for_successful_turn(&peer))
            .await
            .is_err()
    );
    assert!(response.requests().is_empty());
    if matches!(cached, Cached::Superseded) {
        fixture.revision.store(2, Ordering::SeqCst);
    }
    let snapshot = match cached {
        Cached::Hit | Cached::Superseded => Some(fixture.saved.as_ref().clone()),
        Cached::Miss => None,
    };
    reply.send(snapshot).expect("pending cache read");
    wait_for_successful_turn(&peer).await;
    assert_eq!(has_calendar(&response), matches!(cached, Cached::Hit));
    assert!(peer.apps_tools_from_mcp_client().await.is_empty());
    assert!(
        fixture.writes.try_recv().is_err(),
        "only accepted live listings should be stored"
    );
    fixture.shutdown(peer).await
}

#[test_case(false; "initial MCP startup")]
#[test_case(true; "successful reconnect after startup failure")]
#[tokio::test]
async fn live_first_releases_pending_read_and_stores_each_listing_with_its_captured_revision(
    reconnect: bool,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let mut fixture = Fixture::new().await?;
    if reconnect {
        fixture
            .startup
            .fail_next_initialize_attempts(/*attempts*/ 1);
    }
    let release = fixture.startup.hold_next_successful_initialize();
    let (peer, mut reply) = fixture.peer().await?;
    if reconnect {
        assert!(
            wait_for_mcp_server(&peer, CODEX_APPS_MCP_SERVER_NAME)
                .await
                .is_err()
        );
    }
    let response = mount_sse_once(&fixture.responses, responses::sse_completed("done")).await;
    start_turn(&peer).await?;
    // The startup listing sees revision 2 even though the prefetch began at 1.
    fixture.revision.store(2, Ordering::SeqCst);
    release.send(())?;
    wait_for_successful_turn(&peer).await;
    assert!(has_calendar(&response));
    timeout(TIMEOUT, reply.closed())
        .await
        .context("live listing should release prefetch")?;
    let (revision_at_startup, startup) = fixture.writes.try_recv()?;
    assert_eq!(revision_at_startup.0, [2; 32]);
    assert_eq!(startup.tools(), fixture.saved.tools());

    // Mutate the inputs inside the tools/list response. Persistence must see
    // the revision from before the request and the inventory from its response.
    let revision = Arc::clone(&fixture.revision);
    Mock::given(body_partial_json(json!({"method":"tools/list"})))
        .respond_with(move |request: &Request| {
            revision.store(3, Ordering::SeqCst);
            let body = request.body_json::<Value>().expect("JSON-RPC request");
            ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc": "2.0",
                "id": body["id"],
                "result": {"tools": [], "_meta": {"listing": "refreshed"}}
            }))
        })
        .with_priority(1)
        .expect(1)
        .mount(&fixture.mcp)
        .await;
    assert!(peer.refresh_codex_apps_tools().await?.tools.is_empty());
    let (revision_at_refresh, refresh) = fixture.writes.try_recv()?;
    assert_eq!(revision_at_refresh.0, [2; 32]);
    assert!(refresh.tools().is_empty());
    assert_eq!(
        refresh.shared_tool_list_meta().as_deref(),
        Some(&json!({"listing":"refreshed"}))
    );
    assert!(
        fixture.reads.try_recv().is_err(),
        "refresh should reuse the catalog context"
    );
    assert_eq!(
        fixture.seed.codex.apps_tools_from_mcp_client().await,
        fixture.saved.tools()
    );
    fixture.shutdown(peer).await
}
