use std::ffi::OsString;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use codex_rmcp_client::ElicitationAction;
use codex_rmcp_client::ElicitationResponse;
use codex_rmcp_client::LocalStdioServerLauncher;
use codex_rmcp_client::RmcpClient;
use codex_rmcp_client::SendProgressNotification;
use futures::FutureExt as _;
use pretty_assertions::assert_eq;
use rmcp::model::ClientCapabilities;
use rmcp::model::Implementation;
use rmcp::model::InitializeRequestParams;
use rmcp::model::ProtocolVersion;
use serde_json::json;
use tokio::sync::Mutex;

fn stdio_server_bin() -> Result<std::path::PathBuf> {
    codex_utils_cargo_bin::cargo_bin("test_stdio_server").map_err(Into::into)
}

fn init_params() -> InitializeRequestParams {
    InitializeRequestParams::new(
        ClientCapabilities::default(),
        Implementation::new("codex-test", "0.0.0-test").with_title("Codex rmcp progress test"),
    )
    .with_protocol_version(ProtocolVersion::V_2025_06_18)
}

async fn new_initialized_client() -> Result<RmcpClient> {
    let client = RmcpClient::new_stdio_client(
        stdio_server_bin()?.into(),
        Vec::<OsString>::new(),
        /*env*/ None,
        &[],
        /*cwd*/ None,
        Arc::new(LocalStdioServerLauncher::new(std::env::current_dir()?)),
    )
    .await?;

    client
        .initialize(
            init_params(),
            Some(Duration::from_secs(5)),
            Box::new(|_, _| {
                async {
                    Ok(ElicitationResponse {
                        action: ElicitationAction::Accept,
                        content: Some(json!({})),
                        meta: None,
                    })
                }
                .boxed()
            }),
        )
        .await?;

    Ok(client)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rmcp_client_forwards_progress_notifications() -> Result<()> {
    let client = new_initialized_client().await?;

    let received_messages = Arc::new(Mutex::new(Vec::new()));
    let on_progress: SendProgressNotification = Arc::new({
        let received_messages = Arc::clone(&received_messages);
        move |notification| {
            let received_messages = Arc::clone(&received_messages);
            async move {
                received_messages.lock().await.push(notification.message);
            }
            .boxed()
        }
    });

    let result = client
        .call_tool(
            "progress".to_string(),
            Some(json!({ "steps": 3 })),
            /*meta*/ None,
            Some(Duration::from_secs(5)),
            Some(on_progress),
        )
        .await?;

    assert_eq!(result.structured_content, Some(json!({ "steps": 3 })));
    assert_eq!(
        *received_messages.lock().await,
        vec![
            Some("step 1".to_string()),
            Some("step 2".to_string()),
            Some("step 3".to_string()),
        ]
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn call_tool_without_progress_callback_still_succeeds() -> Result<()> {
    let client = new_initialized_client().await?;

    let result = client
        .call_tool(
            "progress".to_string(),
            Some(json!({ "steps": 2 })),
            /*meta*/ None,
            Some(Duration::from_secs(5)),
            /*progress_notification*/ None,
        )
        .await?;

    assert_eq!(result.structured_content, Some(json!({ "steps": 2 })));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rmcp_client_forwards_same_progress_when_message_changes() -> Result<()> {
    let client = new_initialized_client().await?;

    let received_messages = Arc::new(Mutex::new(Vec::new()));
    let on_progress: SendProgressNotification = Arc::new({
        let received_messages = Arc::clone(&received_messages);
        move |notification| {
            let received_messages = Arc::clone(&received_messages);
            async move {
                received_messages.lock().await.push(notification.message);
            }
            .boxed()
        }
    });

    let result = client
        .call_tool(
            "progress".to_string(),
            Some(json!({ "steps": 3, "repeat_progress": true })),
            /*meta*/ None,
            Some(Duration::from_secs(5)),
            Some(on_progress),
        )
        .await?;

    assert_eq!(result.structured_content, Some(json!({ "steps": 3 })));
    assert_eq!(
        *received_messages.lock().await,
        vec![
            Some("step 1".to_string()),
            Some("step 2".to_string()),
            Some("step 3".to_string()),
        ]
    );

    Ok(())
}
