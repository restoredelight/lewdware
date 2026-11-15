use anyhow::Result;
use async_broadcast::{InactiveReceiver, Receiver as BroadcastReceiver, RecvError};
use futures_channel::oneshot;
use futures_lite::FutureExt;
use futures_lite::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use shared::ipc::control::{Request, Response, StatusInfo, control_socket_name};
use shared::ipc::{RecvHalf, SendHalf, Stream, bind_listener, write_line};
use shared::sync::watch;
use uuid::Uuid;

type DevLog = (Uuid, shared::logging::LogRecord);

use crate::control::ControlMessage;

/// Accepts connections from the CLI client, the config app, and `lw`: one-shot
/// request/response, except `Subscribe`, which holds the connection open as a status stream.
pub async fn run(
    control_tx: async_channel::Sender<ControlMessage>,
    status_rx: watch::Receiver<StatusInfo>,
    dev_log_rx: InactiveReceiver<DevLog>,
) -> Result<()> {
    let name = control_socket_name()?;
    let listener = bind_listener(name)?;

    loop {
        let conn = match listener.accept().await {
            Ok(conn) => conn,
            Err(err) => {
                tracing::warn!("ipc accept error: {err}");
                continue;
            }
        };

        let control_tx = control_tx.clone();
        let status_rx = status_rx.clone();
        // A fresh receiver starts at the tail: a subscriber sees records from now on.
        let dev_log_rx = dev_log_rx.activate_cloned();
        smol::spawn(async move {
            if let Err(err) = handle_connection(conn, control_tx, status_rx, dev_log_rx).await {
                tracing::warn!("ipc connection error: {err}");
            }
        })
        .detach();
    }
}

async fn handle_connection(
    conn: Stream,
    control_tx: async_channel::Sender<ControlMessage>,
    status_rx: watch::Receiver<StatusInfo>,
    dev_log_rx: BroadcastReceiver<DevLog>,
) -> Result<()> {
    let (recv, mut send) = conn.split();
    let mut reader = BufReader::new(recv);
    let mut line = String::new();
    if reader.read_line(&mut line).await? == 0 {
        anyhow::bail!("connection closed before a request was sent");
    }

    let req: Request = serde_json::from_str(line.trim_end())?;

    match &req {
        Request::SubscribeStatus => {
            let _ = control_tx.send(ControlMessage::StatusSubscribed).await;
            let result = stream_status(reader, send, status_rx).await;
            let _ = control_tx.send(ControlMessage::StatusUnsubscribed).await;
            return result;
        }
        Request::SubscribeDevLogs { stream_id } => {
            return stream_dev_logs(send, dev_log_rx, *stream_id).await;
        }
        _ => {}
    }

    let (respond_to, response) = oneshot::channel();
    control_tx
        .send(ControlMessage::Request { req, respond_to })
        .await?;
    let response: Response = response.await?;

    write_response(&mut send, &response).await?;

    Ok(())
}

async fn stream_dev_logs(
    mut send: SendHalf,
    mut dev_log_rx: BroadcastReceiver<DevLog>,
    stream_id: Uuid,
) -> Result<()> {
    write_response(&mut send, &Response::DevLogReady).await?;
    loop {
        match dev_log_rx.recv().await {
            Ok((record_stream_id, record)) if record_stream_id == stream_id => {
                if write_response(&mut send, &Response::DevLog { record })
                    .await
                    .is_err()
                {
                    return Ok(());
                }
            }
            // A lagging receiver skips the records it missed and carries on.
            Ok(_) | Err(RecvError::Overflowed(_)) => {}
            Err(RecvError::Closed) => return Ok(()),
        }
    }
}

/// Writes the current status immediately, then again on every change, until the subscriber
/// disconnects. A write failure just means the subscriber went away -- not an error worth logging.
///
/// Also watches for the subscriber closing its end, so that it's noticed when it happens rather
/// than at the next status change: the supervisor stays alive while anyone is subscribed.
async fn stream_status(
    mut reader: BufReader<RecvHalf>,
    mut send: SendHalf,
    mut status_rx: watch::Receiver<StatusInfo>,
) -> Result<()> {
    let mut closed = std::pin::pin!(async {
        // A subscriber sends nothing after its request, so a read that ends (or fails) means it's
        // gone; anything it does send is ignored.
        let mut buf = [0u8; 64];
        while matches!(reader.read(&mut buf).await, Ok(n) if n > 0) {}
    });
    loop {
        let status = status_rx.borrow_and_update().clone();
        if write_response(&mut send, &Response::Status(status))
            .await
            .is_err()
        {
            return Ok(());
        }
        // `changed` is cancellation-safe; `closed` is polled across iterations, never restarted.
        let keep_going = async { status_rx.changed().await.is_ok() }
            .or(async {
                (&mut closed).await;
                false
            })
            .await;
        if !keep_going {
            return Ok(());
        }
    }
}

async fn write_response(send: &mut SendHalf, response: &Response) -> Result<()> {
    write_line(send, &serde_json::to_string(response)?).await
}
