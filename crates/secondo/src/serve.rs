//! `secondo serve`: the MCP server over stdio.

use std::sync::Arc;

use schemars::JsonSchema;
use secondo_backends::{Probe, ProbeConfig, probe_all};
use serde::{Deserialize, Serialize};
use tower_mcp::{CallToolResult, McpRouter, StdioTransport, ToolBuilder};

const INSTRUCTIONS: &str = "\
secondo lets you ask another coding agent CLI (Claude Code or Codex) for a \
second opinion. Call secondo_backends first: it is free and reports which \
backends are installed and signed in.";

/// Output of `secondo_backends`.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct BackendsOutput {
    /// One entry per backend secondo knows, installed or not.
    pub backends: Vec<Probe>,
}

/// The MCP router with every tool secondo serves.
pub fn router(config: Arc<ProbeConfig>) -> McpRouter {
    let backends = ToolBuilder::new("secondo_backends")
        .title("List backends")
        .description(
            "Free. Lists the agent CLIs secondo can use (Claude Code, Codex): whether each \
             is installed, its path and version, and its sign-in state. Runs only each \
             CLI's --version and status command, never a model. Call this first.",
        )
        .read_only_safe()
        .output_schema_for::<BackendsOutput>()
        .no_params_handler(move || {
            let config = Arc::clone(&config);
            async move {
                let output = BackendsOutput {
                    backends: probe_all(&config).await,
                };
                CallToolResult::from_serialize(&output)
            }
        })
        .build();

    McpRouter::new()
        .server_info("secondo", env!("CARGO_PKG_VERSION"))
        .instructions(INSTRUCTIONS)
        .tool(backends)
}

/// Serve over stdio until the client closes stdin.
pub async fn run() -> Result<(), tower_mcp::BoxError> {
    let router = router(Arc::new(ProbeConfig::from_env()));
    StdioTransport::new(router).run().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tower_mcp::TestClient;

    fn test_router() -> (tempfile::TempDir, McpRouter) {
        let dir = tempfile::tempdir().unwrap();
        let config = ProbeConfig {
            claude_bin: Some(dir.path().join("claude-missing")),
            codex_bin: Some(dir.path().join("codex-missing")),
            codex_home: Some(dir.path().join("codex-home")),
            anthropic_api_key_set: false,
        };
        (dir, router(Arc::new(config)))
    }

    #[tokio::test]
    async fn lists_secondo_backends_with_output_schema() {
        let (_dir, router) = test_router();
        let mut client = TestClient::from_router(router);
        client.initialize().await;
        let tools = client.list_tools().await;
        let tool = tools
            .iter()
            .find(|t| t["name"] == "secondo_backends")
            .expect("secondo_backends is listed");
        assert_eq!(tool["annotations"]["readOnlyHint"], true);
        assert!(tool["outputSchema"]["properties"]["backends"].is_object());
    }

    #[tokio::test]
    async fn secondo_backends_reports_both_backends() {
        let (_dir, router) = test_router();
        let mut client = TestClient::from_router(router);
        client.initialize().await;
        let result = client.call_tool_json("secondo_backends", json!({})).await;
        let backends = result["backends"].as_array().expect("backends array");
        let names: Vec<_> = backends.iter().map(|b| b["backend"].clone()).collect();
        assert_eq!(names, vec![json!("claude"), json!("codex")]);
        for b in backends {
            assert_eq!(b["installed"], false);
            assert_eq!(b["auth"]["state"], "unknown");
            assert!(b["next_step"].is_string());
        }
    }
}
