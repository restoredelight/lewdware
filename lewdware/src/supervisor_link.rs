use std::sync::OnceLock;
use std::sync::mpsc::{Receiver, Sender, channel};

use async_channel::{Sender as UnboundedSender, unbounded};
use futures_lite::io::{AsyncBufReadExt, BufReader};
use shared::ipc::engine::{EngineLink, EngineToSupervisor, SupervisorToEngine};

static REPORT_TX: OnceLock<UnboundedSender<EngineToSupervisor>> = OnceLock::new();

/// Connects to the supervisor's engine-link socket and identifies this session via `token`
/// (the episode sequence number the supervisor passed via `--control-token`). Spawns a
/// background thread running a small async loop that drains outgoing reports (see [`report`])
/// and watches for an incoming [`SupervisorToEngine::Stop`], forwarded through the returned
/// receiver.
///
/// Runs before the winit `EventLoop`/proxy exist (so even a `load_config()` failure can still be
/// reported via [`report`]) -- the caller wires the returned receiver to the proxy once it does
/// exist. `token: None` (a direct, unsupervised invocation -- no longer a supported path, see
/// `main.rs`) makes this a no-op: [`report`] silently drops every message, and the returned
/// receiver never fires.
pub fn connect(token: Option<String>) -> Receiver<()> {
    let (stop_tx, stop_rx) = channel();

    let Some(token) = token else {
        return stop_rx;
    };

    let (report_tx, report_rx) = unbounded::<EngineToSupervisor>();
    let _ = REPORT_TX.set(report_tx);

    std::thread::spawn(move || run(token, stop_tx, report_rx));

    stop_rx
}

pub fn report(msg: EngineToSupervisor) {
    if let Some(tx) = REPORT_TX.get() {
        let _ = tx.try_send(msg);
    }
}

fn run(token: String, stop_tx: Sender<()>, report_rx: async_channel::Receiver<EngineToSupervisor>) {
    smol::block_on(async move {
        let EngineLink { recv, mut send } =
            match shared::ipc::engine::connect_engine_link(&token).await {
                Ok(link) => link,
                Err(err) => {
                    tracing::warn!("failed to connect to the supervisor: {err}");
                    return;
                }
            };

        // Dropping the task cancels it, so the watcher lives exactly as long as this loop.
        let _watcher = smol::spawn(watch_for_stop(recv, stop_tx.clone()));

        while let Ok(report) = report_rx.recv().await {
            let Ok(line) = serde_json::to_string(&report) else {
                continue;
            };
            if shared::ipc::write_line(&mut send, &line).await.is_err() {
                // The supervisor is gone, and the watcher is about to be dropped with this loop.
                let _ = stop_tx.send(());
                return;
            }
        }
    });
}

async fn watch_for_stop(recv: shared::ipc::RecvHalf, stop_tx: Sender<()>) {
    let mut reader = BufReader::new(recv);
    let mut line = String::new();

    loop {
        line.clear();
        match reader.read_line(&mut line).await {
            // The supervisor went away. Without it nothing can stop this session -- not the stop
            // shortcut, not the tray -- so it ends here, the clean way, which puts the wallpaper
            // back on its way out.
            Ok(0) | Err(_) => {
                tracing::warn!("lost the connection to the supervisor; stopping");
                let _ = stop_tx.send(());
                return;
            }
            Ok(_) => {}
        }

        if let Ok(SupervisorToEngine::Stop) = serde_json::from_str(line.trim_end()) {
            let _ = stop_tx.send(());
            return;
        }
    }
}
