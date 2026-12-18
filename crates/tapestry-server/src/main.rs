use std::{net::SocketAddr, sync::Arc};

use anyhow::{ensure, Context, Result};
use clap::Parser;
use tapestry_core::{
    AgentEngine, AgentProfile, EngineConfig, GenaiProviderConfig, Llm, MockLlm, OpenAiChatModel,
};
use tapestry_protocol::SessionSettings;
use tapestry_server::{durable_router, Protocol, ServerConfig};
use tokio::net::TcpListener;
use url::Url;

#[derive(Parser)]
#[command(version, about)]
struct Args {
    #[arg(long, default_value = "127.0.0.1:8000")]
    bind: SocketAddr,

    /// Stable ID for the agent when multiple servers share the event database.
    #[arg(long, default_value = "native")]
    agent_id: String,

    /// Explicitly allow unauthenticated native sessions on a non-loopback bind.
    /// Only use behind a trusted access boundary, not as a multi-user service.
    #[arg(long)]
    allow_unauthenticated_remote: bool,

    /// SQLite event log for native agent sessions.
    #[arg(long, default_value = "tapestry-events.sqlite3")]
    event_db: std::path::PathBuf,

    /// SQLite A2A task database (defaults to EVENT_DB.a2a).
    #[arg(long)]
    a2a_task_db: Option<std::path::PathBuf>,

    /// Enable one or more protocols (comma-separated or repeatable).
    #[arg(long, value_enum, value_delimiter = ',', default_value = "msg")]
    protocol: Vec<Protocol>,

    /// Public HTTP(S) URL for the Agent Card, useful behind a reverse proxy.
    #[arg(long)]
    base_url: Option<Url>,

    /// Model name (uses the provider's standard API-key environment variable).
    #[arg(long, default_value = "gpt-4o-mini")]
    model: String,

    /// Optional OpenAI-compatible model API base URL.
    #[arg(long)]
    model_endpoint: Option<String>,

    #[arg(long, default_value = "You are a helpful assistant.")]
    system_prompt: String,

    /// Use the deterministic mock model without API credentials.
    #[arg(long)]
    mock: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .init();

    ensure!(
        args.bind.ip().is_loopback() || args.allow_unauthenticated_remote,
        "task/session APIs require a trusted local bind or --allow-unauthenticated-remote"
    );
    ensure!(
        !args.agent_id.trim().is_empty(),
        "agent ID must not be empty"
    );
    let listener = TcpListener::bind(args.bind)
        .await
        .context("bind HTTP server")?;
    let address = listener.local_addr()?;
    let base_url = match args.base_url {
        Some(url) => url,
        None => Url::parse(&format!("http://{address}"))?,
    };
    ensure!(
        matches!(base_url.scheme(), "http" | "https")
            && base_url.host().is_some()
            && base_url.username().is_empty()
            && base_url.password().is_none()
            && base_url.query().is_none()
            && base_url.fragment().is_none(),
        "base URL must be an HTTP(S) URL without credentials, a query or a fragment"
    );

    let model: Arc<dyn Llm> = if args.mock {
        Arc::new(MockLlm)
    } else {
        let mut provider = GenaiProviderConfig::new(&args.model);
        if let Some(endpoint) = args.model_endpoint {
            provider = provider.with_endpoint(endpoint);
        }
        Arc::new(OpenAiChatModel::from_config(&provider).context("initialize chat model")?)
    };
    let engine = AgentEngine::builder(model)
        .config(EngineConfig {
            defaults: AgentProfile {
                model: Some(if args.mock {
                    "mock-model".into()
                } else {
                    args.model
                }),
                system_prompt: Some(args.system_prompt),
                ..Default::default()
            },
            ..Default::default()
        })
        .build()
        .await
        .context("build agent engine")?;
    let config = ServerConfig {
        protocols: args.protocol,
        settings: SessionSettings::default(),
        base_url,
    };
    tracing::info!(%address, protocols = ?config.protocols, "Tapestry server listening");
    axum::serve(
        listener,
        durable_router(
            config,
            engine,
            &args.event_db,
            args.a2a_task_db.unwrap_or_else(|| {
                let mut path = args.event_db.clone().into_os_string();
                path.push(".a2a");
                path.into()
            }),
            args.agent_id,
            false,
        )
        .await?,
    )
    .with_graceful_shutdown(async {
        if let Err(error) = tokio::signal::ctrl_c().await {
            tracing::error!(%error, "could not listen for Ctrl-C");
            std::future::pending::<()>().await;
        }
    })
    .await
    .context("serve HTTP requests")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_turn_server_does_not_offer_personal_memory_flag() {
        let result = Args::try_parse_from(["tapestry-server", "--personal-memory"]);
        assert!(
            matches!(result, Err(error) if error.kind() == clap::error::ErrorKind::UnknownArgument)
        );
    }
}
