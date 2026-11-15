use anyhow::Result;
use futures_lite::io::{AsyncBufReadExt, BufReader};
use shared::ipc::engine::{EngineToSupervisor, engine_link_socket_name};
use shared::ipc::{Stream, bind_listener};

use crate::control::ControlMessage;

/// Accepts connections from spawned engines. Each engine connects out (it's always the client;
/// the supervisor is always the resident server), sends `Hello{token}` to identify which
/// episode it belongs to, and is then handed off to that episode's `session.rs` task -- this
/// module's job stops at the handshake.
pub async fn run(control_tx: async_channel::Sender<ControlMessage>) -> Result<()> {
    let name = engine_link_socket_name()?;
    let listener = bind_listener(name)?;

    loop {
        let conn = match listener.accept().await {
            Ok(conn) => conn,
            Err(err) => {
                tracing::warn!("engine-link accept error: {err}");
                continue;
            }
        };

        let control_tx = control_tx.clone();
        smol::spawn(async move {
            if let Err(err) = handle_connection(conn, control_tx).await {
                tracing::warn!("engine-link connection error: {err}");
            }
        })
        .detach();
    }
}

async fn handle_connection(
    conn: Stream,
    control_tx: async_channel::Sender<ControlMessage>,
) -> Result<()> {
    let (recv, send) = conn.split();
    let mut reader = BufReader::new(recv);

    let mut line = String::new();
    if reader.read_line(&mut line).await? == 0 {
        anyhow::bail!("connection closed before Hello");
    }

    let seq = match serde_json::from_str::<EngineToSupervisor>(line.trim_end())? {
        EngineToSupervisor::Hello { token } => token.parse::<u64>()?,
        _ => anyhow::bail!("expected Hello as the first message on the engine link"),
    };

    // The reader itself goes on, not `into_inner()`: anything the engine sent right after `Hello`
    // (e.g. `Started`) may already sit in its buffer.
    control_tx
        .send(ControlMessage::EngineConnected { seq, reader, send })
        .await?;

    Ok(())
}
