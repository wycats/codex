use super::*;
use pretty_assertions::assert_eq;
use tokio::sync::mpsc;
use tokio::sync::oneshot;

const WAIT: &str = "wait_assignments";
const START: &str = "start_assignment";

struct ObservedCall {
    request: rmcp::model::CallToolRequestParams,
    reply: oneshot::Sender<Result<rmcp::model::CallToolResult, McpError>>,
    cancelled: CancellationToken,
    released: CancellationToken,
}

#[derive(Clone)]
struct QuietServer {
    calls: mpsc::UnboundedSender<ObservedCall>,
    disconnect: CancellationToken,
}

impl ServerHandler for QuietServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }

    async fn call_tool(
        &self,
        request: rmcp::model::CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::CallToolResponse, McpError> {
        let (reply, response) = oneshot::channel();
        let released = CancellationToken::new();
        let _release_guard = released.clone().drop_guard();
        self.calls
            .send(ObservedCall {
                request,
                reply,
                cancelled: context.ct.clone(),
                released,
            })
            .expect("test receives calls");
        tokio::select! {
            result = response => result.expect("test replies").map(Into::into),
            () = context.ct.cancelled() => Err(McpError::internal_error("observer cancelled", None)),
        }
    }
}

impl InProcessTransportFactory for QuietServer {
    fn open(&self) -> BoxFuture<'static, io::Result<DuplexStream>> {
        let server = self.clone();
        let disconnect = self.disconnect.clone();
        async move {
            let (client, mut client_wire) = tokio::io::duplex(4096);
            let (mut server_wire, peer) = tokio::io::duplex(4096);
            // Drop the wire rather than cancelling the service: service cancellation
            // can send a normal MCP error before closing, which is not transport loss.
            tokio::spawn(async move {
                tokio::select! {
                    () = disconnect.cancelled() => {},
                    _ = tokio::io::copy_bidirectional(&mut client_wire, &mut server_wire) => {},
                }
            });
            tokio::spawn(async move {
                server
                    .serve(peer)
                    .await
                    .expect("serve quiet peer")
                    .waiting()
                    .await
                    .expect("quiet peer exits");
            });
            Ok(client)
        }
        .boxed()
    }
}

struct Fixture {
    connections: Arc<McpConnectionSet>,
    calls: mpsc::UnboundedReceiver<ObservedCall>,
    client: Arc<ManagedClient>,
    config: Arc<crate::McpConfig>,
    disconnect: CancellationToken,
}

impl Fixture {
    async fn new() -> anyhow::Result<Self> {
        let (calls, observed) = mpsc::unbounded_channel();
        let disconnect = CancellationToken::new();
        let client = Arc::new(
            RmcpClient::new_in_process_client(Arc::new(QuietServer {
                calls,
                disconnect: disconnect.clone(),
            }))
            .await?,
        );
        client
            .initialize(
                InitializeRequestParams::new(
                    ClientCapabilities::default(),
                    Implementation::new("quiet-test", "1"),
                )
                .with_protocol_version(ProtocolVersion::V_2025_06_18),
                Some(Duration::from_secs(5)),
                Box::new(|_, _| async { Err(anyhow!("unexpected elicitation")) }.boxed()),
            )
            .await?;

        let mut config = crate::mcp::tests::test_mcp_config(std::env::temp_dir());
        let mut catalog = crate::ResolvedMcpCatalog::builder();
        // Exercise the actual legacy plugin declaration parser, not only the enum.
        let declaration = crate::parse_plugin_mcp_config(
            std::env::temp_dir().as_path(),
            r#"{"mcpServers":{"collaboration":{"command":"unused",
                "tools":{"wait_assignments":{"timeout_policy":"no_deadline"}}}}}"#,
        )?;
        assert!(declaration.errors.is_empty());
        let wait_config = declaration.servers["collaboration"].clone();
        catalog.register(crate::McpServerRegistration::from_plugin(
            "collaboration".to_string(),
            crate::McpPluginAttribution::new(
                "colleagues@test".to_string(),
                "Colleagues".to_string(),
            ),
            0,
            wait_config,
        ));
        // An identically named tool from another registration must stay finite.
        catalog.register(crate::McpServerRegistration::from_config(
            "other".to_string(),
            serde_json::from_value(serde_json::json!({"command":"unused"}))?,
        ));
        config.mcp_server_catalog = catalog.build();
        let keys: Vec<_> = config
            .mcp_server_catalog
            .servers()
            .map(|(key, _)| key.clone())
            .collect();
        let mut tools = Vec::new();
        for key in &keys {
            config
                .server_permissions
                .insert(key.clone(), McpServerPermissions::Thread);
            for name in [WAIT, START] {
                let mut tool = create_test_tool(key.name(), name);
                tool.server_key = key.clone();
                // Peer hints do not grant a no-deadline policy.
                tool.tool.annotations = Some(rmcp::model::ToolAnnotations::new().read_only(true));
                tools.push(tool);
            }
        }
        let managed = Arc::new(ManagedClient {
            client,
            tool_catalog: Arc::new(ClientToolCatalog::new(tools, None, None)),
            tool_timeout: Some(DEFAULT_TOOL_TIMEOUT),
            ..create_test_managed_client(Vec::new()).await
        });
        let mut connections = McpConnectionSet::new_uninitialized(
            &Constrained::allow_any(AskForApproval::Never),
            &Constrained::allow_any(PermissionProfile::Disabled),
            true,
        );
        for key in keys {
            let mut ready = create_ready_async_managed_client(Vec::new()).await;
            ready.client = futures::future::ready(Ok((*managed).clone()))
                .boxed()
                .shared();
            connections.insert_test_client(key.name(), ready);
            let mut view = connections
                .servers
                .remove(&McpServerKey::unscoped(key.name()))
                .expect("view");
            view.tool_timeout = Some(DEFAULT_TOOL_TIMEOUT);
            view.metadata.server_key = key.clone();
            connections.servers.insert(key, view);
        }
        let config = Arc::new(config);
        connections.config = Some(Arc::clone(&config));
        Ok(Self {
            connections: Arc::new(connections),
            calls: observed,
            client: managed,
            config,
            disconnect,
        })
    }

    fn key(&self, name: &str) -> McpServerKey {
        self.config
            .mcp_server_catalog
            .servers()
            .find(|(key, _)| key.name() == name)
            .expect("server")
            .0
            .clone()
    }

    async fn prepare(&self, server: &str, tool: &str) -> crate::PreparedMcpCall {
        let snapshot = self.client.tool_catalog.read(Arc::new).await;
        let key = self.key(server);
        let tool_info = self
            .client
            .tool_catalog
            .read(|catalog| {
                catalog
                    .tools
                    .iter()
                    .find(|info| info.server_key == key && info.tool.name == tool)
                    .expect("tool")
                    .clone()
            })
            .await;
        crate::PreparedMcpCall::new(
            Arc::clone(&self.connections),
            Arc::clone(&self.client),
            Arc::clone(&self.config),
            snapshot,
            tool_info,
            self.connections.servers[&key].metadata.clone(),
            None,
            false,
        )
        .expect("prepared call")
    }
}

fn event(kind: &str) -> rmcp::model::CallToolResult {
    rmcp::model::CallToolResult::success(vec![rmcp::model::ContentBlock::text(kind)])
}

#[tokio::test(start_paused = true)]
async fn quiet_prepared_wait_crosses_thirty_minutes_and_delivers_exact_reply_once()
-> anyhow::Result<()> {
    let mut fixture = Fixture::new().await?;
    let prepared = fixture.prepare("collaboration", WAIT).await;
    let arguments = serde_json::json!({"subscription":"stable", "assignments":[{"operation":"kept", "afterCursor":"original"}]});
    let expected_arguments = arguments.clone();
    let preparations = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&preparations);
    let task = tokio::spawn(async move {
        prepared
            .call_with_preparation(None, || async move {
                count.fetch_add(1, Ordering::SeqCst);
                Ok((Some(arguments), None))
            })
            .await
    });
    let call = fixture.calls.recv().await.expect("single observation");
    assert_eq!(
        call.request.arguments,
        expected_arguments.as_object().cloned()
    );
    tokio::time::advance(Duration::from_secs(1801)).await;
    assert!(!task.is_finished());
    assert!(!call.cancelled.is_cancelled());
    assert_eq!(preparations.load(Ordering::SeqCst), 1);
    call.reply
        .send(Ok(event("terminal cursor unchanged")))
        .expect("deliver terminal");
    let result = task.await??;
    assert_eq!(
        result,
        crate::binding::call_tool_result_from_rmcp(event("terminal cursor unchanged"))
    );
    assert!(fixture.calls.try_recv().is_err());
    fixture.client.client.shutdown().await;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn quiet_wait_policy_does_not_escape_exact_registration_or_tool() -> anyhow::Result<()> {
    let mut fixture = Fixture::new().await?;
    for (server, tool, requested) in [
        ("collaboration", START, None),
        ("other", WAIT, None),
        ("collaboration", WAIT, Some(Duration::from_secs(2))),
    ] {
        let prepared = fixture.prepare(server, tool).await;
        let task = tokio::spawn(async move { prepared.call(None, None, requested).await });
        let call = fixture.calls.recv().await.expect("request");
        tokio::time::advance(requested.unwrap_or(DEFAULT_TOOL_TIMEOUT) + Duration::from_secs(1))
            .await;
        let error = tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("the selected deadline must expire now, not at a later server deadline")?
            .expect_err("finite request times out");
        assert_eq!(
            codex_rmcp_client::request_error_code(&error),
            Some("request_timeout")
        );
        call.cancelled.cancelled().await;
        call.released.cancelled().await;
    }
    assert!(fixture.calls.try_recv().is_err());
    fixture.client.client.shutdown().await;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn quiet_wait_cancellation_releases_observer_without_closing_client() -> anyhow::Result<()> {
    let mut fixture = Fixture::new().await?;
    let prepared = fixture.prepare("collaboration", WAIT).await;
    let task = tokio::spawn(async move { prepared.call(None, None, None).await });
    let call = fixture.calls.recv().await.expect("observer");
    task.abort();
    assert!(task.await.expect_err("cancelled caller").is_cancelled());
    call.cancelled.cancelled().await;
    call.released.cancelled().await;
    assert!(!fixture.client.client.is_closed().await);
    let prepared = fixture.prepare("collaboration", WAIT).await;
    let replacement = tokio::spawn(async move { prepared.call(None, None, None).await });
    let call = fixture
        .calls
        .recv()
        .await
        .expect("explicit replacement after release");
    call.reply
        .send(Ok(event("attention")))
        .expect("deliver attention");
    assert_eq!(
        replacement.await??,
        crate::binding::call_tool_result_from_rmcp(event("attention"))
    );
    assert!(fixture.calls.try_recv().is_err());
    fixture.client.client.shutdown().await;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn quiet_wait_returns_real_error_without_retry() -> anyhow::Result<()> {
    let mut fixture = Fixture::new().await?;
    let prepared = fixture.prepare("collaboration", WAIT).await;
    let task = tokio::spawn(async move { prepared.call(None, None, None).await });
    let call = fixture.calls.recv().await.expect("observer");
    let failure = McpError::invalid_params(
        "invalid durable cursor",
        Some(serde_json::json!({"cursor":"bad"})),
    );
    call.reply
        .send(Err(failure.clone()))
        .expect("deliver error");
    let error = task.await?.expect_err("real failure surfaces");
    assert_eq!(codex_rmcp_client::mcp_error(&error), Some(&failure));
    assert!(fixture.calls.try_recv().is_err());
    fixture.client.client.shutdown().await;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn quiet_direct_wait_uses_the_same_policy() -> anyhow::Result<()> {
    let mut fixture = Fixture::new().await?;
    let connections = Arc::clone(&fixture.connections);
    let key = fixture.key("collaboration");
    let task = tokio::spawn(async move {
        connections
            .call_tool(&key, WAIT, None, None, None, true)
            .await
    });
    let call = fixture.calls.recv().await.expect("direct observer");
    tokio::time::advance(Duration::from_secs(1801)).await;
    assert!(!task.is_finished());
    call.reply
        .send(Ok(event("terminal")))
        .expect("deliver terminal");
    assert_eq!(
        task.await??,
        crate::binding::call_tool_result_from_rmcp(event("terminal"))
    );
    assert!(fixture.calls.try_recv().is_err());
    fixture.client.client.shutdown().await;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn quiet_prepared_wait_retains_policy_across_config_refresh() -> anyhow::Result<()> {
    let mut fixture = Fixture::new().await?;
    let old_call = fixture.prepare("collaboration", WAIT).await;
    let mut changed = (*fixture.config).clone();
    let mut catalog = crate::ResolvedMcpCatalog::builder();
    catalog.register(crate::McpServerRegistration::from_plugin(
        "collaboration".to_string(),
        crate::McpPluginAttribution::new("colleagues@test".to_string(), "Colleagues".to_string()),
        0,
        serde_json::from_value(serde_json::json!({"command":"unused"}))?,
    ));
    changed.mcp_server_catalog = catalog.build();
    fixture.config = Arc::new(changed);
    let new_call = fixture.prepare("collaboration", WAIT).await;
    let old = tokio::spawn(async move { old_call.call(None, None, None).await });
    let old_observer = fixture.calls.recv().await.expect("old policy");
    let new = tokio::spawn(async move { new_call.call(None, None, None).await });
    let new_observer = fixture.calls.recv().await.expect("new policy");
    tokio::time::advance(Duration::from_secs(301)).await;
    assert_eq!(
        codex_rmcp_client::request_error_code(&new.await?.expect_err("new default deadline")),
        Some("request_timeout")
    );
    new_observer.released.cancelled().await;
    assert!(!old.is_finished());
    old_observer
        .reply
        .send(Ok(event("old wait finishes")))
        .expect("reply");
    old.await??;
    assert!(fixture.calls.try_recv().is_err());
    fixture.client.client.shutdown().await;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn quiet_wait_transport_loss_returns_without_retry() -> anyhow::Result<()> {
    let mut fixture = Fixture::new().await?;
    let prepared = fixture.prepare("collaboration", WAIT).await;
    let task = tokio::spawn(async move { prepared.call(None, None, None).await });
    let _call = fixture.calls.recv().await.expect("observer");
    fixture.disconnect.cancel();
    let error = tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .expect("transport failure returns promptly")?
        .expect_err("transport failure surfaces");
    assert_eq!(
        codex_rmcp_client::request_error_code(&error),
        Some("transport_closed")
    );
    assert!(fixture.calls.try_recv().is_err());
    Ok(())
}
