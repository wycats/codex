//! Tool deadlines come from captured registration config, never peer annotations.

use std::time::Duration;

use codex_config::McpToolTimeoutPolicy;

use crate::McpConfig;
use crate::McpServerKey;

pub(crate) fn effective_tool_timeout(
    config: Option<&McpConfig>,
    server: &McpServerKey,
    tool: &str,
    server_timeout: Option<Duration>,
    requested_timeout: Option<Duration>,
) -> Option<Duration> {
    let policy = config
        .and_then(|config| config.mcp_server_catalog.server(server))
        .and_then(|server| server.config().tools.get(tool))
        .map(|tool| tool.timeout_policy)
        .unwrap_or_default();
    let configured_timeout = match policy {
        McpToolTimeoutPolicy::Server => server_timeout,
        McpToolTimeoutPolicy::NoDeadline => None,
    };
    configured_timeout
        .into_iter()
        .chain(requested_timeout)
        .min()
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn quiet_policy_never_falls_back_to_equal_names_in_another_scope() {
        let mut config = crate::mcp::tests::test_mcp_config(std::env::temp_dir());
        let mut catalog = crate::ResolvedMcpCatalog::builder();
        for (environment, policy) in [("local", "no_deadline"), ("remote", "server")] {
            catalog.register(crate::McpServerRegistration::from_executor_config(
                "collaboration".to_string(),
                serde_json::from_value(serde_json::json!({
                    "command": "unused", "environment_id": environment,
                    "tools": {"wait_assignments": {"timeout_policy": policy}},
                }))
                .expect("registration"),
            ));
        }
        config.mcp_server_catalog = catalog.build();
        let finite = Some(Duration::from_secs(300));
        for (key, expected) in [
            (McpServerKey::in_environment("local", "collaboration"), None),
            (
                McpServerKey::in_environment("remote", "collaboration"),
                finite,
            ),
            (
                McpServerKey::in_environment("missing", "collaboration"),
                finite,
            ),
            (McpServerKey::unscoped("collaboration"), finite),
        ] {
            assert_eq!(
                effective_tool_timeout(Some(&config), &key, "wait_assignments", finite, None),
                expected
            );
        }
    }
}
