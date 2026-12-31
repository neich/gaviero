//! MCP servers that the loop connects to itself, for chat and swarm alike.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use crate::mcp::client::RemoteMcpServer;
use crate::mcp::{ExtraMcpServer, McpConfigSynth, McpPermissions};
use crate::write_claims::ClaimWriter;

use super::tools::{ToolRegistry, remote_mcp};

/// Whether an agent in this process can be given gaviero's own tools: the run
/// has them, `mcp.permissions` allows the server, and it answers now.
pub(crate) fn gaviero_is_reachable(mcp: &McpConfigSynth) -> bool {
    mcp.enabled
        && mcp.gaviero_enabled
        && mcp.permissions.server_allowed("gaviero")
        && mcp.endpoint.has_live_server()
}

/// Give a swarm agent the MCP tools of its run: gaviero's own, context7's and
/// those of the extra servers. Other providers read them from the config files
/// gaviero writes; this never does. Returns one line per server that could
/// not be reached.
pub(super) async fn connect_run_servers(
    mcp: &McpConfigSynth,
    cwd: &Path,
    claims: Option<&ClaimWriter>,
    tools: &mut ToolRegistry,
) -> Vec<String> {
    let permissions = &mcp.permissions;
    let mut failed = Vec::new();
    if gaviero_is_reachable(mcp) {
        match RemoteMcpServer::connect_endpoint("gaviero", &mcp.endpoint).await {
            Ok(remote) => {
                let mut taken = taken_names(tools);
                tools.extend_remote(remote_mcp::gaviero_tools(
                    Arc::new(remote),
                    |tool| permissions.tool_allowed("gaviero", tool),
                    &mut taken,
                ));
            }
            Err(e) => {
                tracing::warn!(endpoint = %mcp.endpoint, "gaviero's MCP server unavailable: {e:#}");
                failed.push(format!("gaviero's own server unavailable: {e:#}"));
            }
        }
    }
    if mcp.context7.enabled && permissions.server_allowed("context7") {
        tools.extend_context7(mcp.context7.rest_base());
    }
    failed.extend(
        connect_extra_servers(&mcp.extra_servers, permissions, cwd, claims, tools).await,
    );
    failed
}

/// Connect the `servers` that `permissions` allow and add their allowed tools
/// to `tools`. A server that cannot be reached is skipped: the returned lines
/// say which and why, one per server, for the caller to show.
pub(super) async fn connect_extra_servers(
    servers: &[ExtraMcpServer],
    permissions: &McpPermissions,
    cwd: &Path,
    claims: Option<&ClaimWriter>,
    tools: &mut ToolRegistry,
) -> Vec<String> {
    let servers: Vec<&ExtraMcpServer> =
        servers.iter().filter(|s| permissions.server_allowed(&s.name)).collect();
    let results = futures::future::join_all(
        servers.iter().map(|s| RemoteMcpServer::connect(s, cwd, claims)),
    )
    .await;

    let mut taken = taken_names(tools);
    let mut failed = Vec::new();
    for (server, result) in servers.iter().zip(results) {
        let name = &server.name;
        match result {
            Ok(remote) => {
                let allowed = |tool: &str| permissions.tool_allowed(name, tool);
                let added = tools.extend_remote(remote_mcp::tools_for(
                    Arc::new(remote),
                    allowed,
                    &mut taken,
                ));
                tracing::info!(server = %name, tools = ?added, "mcp.extraServers entry connected");
            }
            Err(e) => {
                tracing::warn!(server = %name, "mcp.extraServers entry unavailable: {e:#}");
                failed.push(format!("extra server '{name}' unavailable: {e:#}"));
            }
        }
    }
    failed
}

/// Names a new tool must not take.
fn taken_names(tools: &ToolRegistry) -> HashSet<String> {
    tools.names().into_iter().map(str::to_string).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::ExtraMcpTransport;

    /// A server that is not there costs its tools and nothing else; a denied
    /// one is not even tried.
    #[tokio::test]
    async fn a_missing_server_is_named_and_a_denied_one_is_left_alone() {
        let server = |name: &str| ExtraMcpServer {
            name: name.into(),
            transport: ExtraMcpTransport::Stdio {
                command: "gaviero-no-such-mcp-server-binary".into(),
                args: vec![],
            },
        };
        let permissions = McpPermissions {
            allow: vec![],
            deny: vec!["denied:*".into()],
        };
        let dir = tempfile::tempdir().unwrap();
        let mut tools = ToolRegistry::from_names(&["Read".to_string()]);
        let failed = connect_extra_servers(
            &[server("ghost"), server("denied")],
            &permissions,
            dir.path(),
            None,
            &mut tools,
        )
        .await;
        assert_eq!(failed.len(), 1, "{failed:?}");
        assert!(failed[0].starts_with("extra server 'ghost' unavailable: "), "{failed:?}");
        assert_eq!(tools.names(), ["Read"]);
    }
}
