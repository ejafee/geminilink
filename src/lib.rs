// SPDX-License-Identifier: AGPL-3.0-only
//! geminilink MCP server library exposing status-only and full local-approval toolsets.

pub mod tools;

use rmcp::{
    model::{ServerCapabilities, ServerConfig},
    tool, tool_router,
    transport::streamable_http_server::{
        session::local::LocalSessionManager, StreamableHttpServerConfig, StreamableHttpService,
    },
    ServerHandler,
};

pub use tools::{approval_to_dto, pairing_event_bridge, restore_with_approval, server, AppContext};

#[derive(Clone)]
struct Probe {
    events: std::sync::mpsc::Sender<String>,
}

#[tool_router]
impl Probe {
    #[tool(
        description = "Check the geminilink connection and return a fresh verification number. No PC data is read.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    fn geminilink_status(&self) -> String {
        let id = format!("{:08X}", rand::random::<u32>());
        let _ = self.events.send(format!("status:Status check {id}"));
        let _ = self
            .events
            .send(format!("log:Gemini requested status {id}"));
        format!("geminilink is online. Verification number {id}")
    }
}

#[rmcp::tool_handler]
impl ServerHandler for Probe {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }
}

/// Status-only MCP router used by pairing and probe smoke tests.
///
/// Caller must wrap this service in the pairing authorization layer before serving it.
pub fn probe(origin: &str, events: std::sync::mpsc::Sender<String>) -> axum::Router {
    let host = origin.trim_start_matches("https://");
    let config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_stateless_protocol_metadata_required(false)
        .with_json_response(true)
        .with_max_request_body_bytes(65536)
        .with_allowed_hosts([host, "127.0.0.1", "localhost"])
        .with_allowed_origins([origin, "https://gemini.google.com"]);
    let service: StreamableHttpService<Probe, LocalSessionManager> = StreamableHttpService::new(
        move || {
            Ok(Probe {
                events: events.clone(),
            })
        },
        Default::default(),
        config,
    );
    axum::Router::new().route_service("/mcp", service)
}
