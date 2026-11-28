//! One settings window at a time. A second launch -- most often the tray's "Open Lewdware" --
//! hands over to the instance already running, which brings its window forward, and exits.
//! Replaces `tauri-plugin-single-instance`.

use interprocess::local_socket::{
    GenericFilePath, GenericNamespaced, Name, NameType as _, ToFsName, ToNsName,
};
use shared::ipc::{bind_listener, Stream};

/// How this process came out of startup.
pub enum Claim {
    /// Another instance is running and has been asked to show itself.
    Secondary,
    /// This is the only instance. A message arrives on the receiver each time a later launch
    /// asks to be shown.
    Primary(async_channel::Receiver<Vec<std::path::PathBuf>>),
}

fn socket_name() -> anyhow::Result<Name<'static>> {
    const FILE: &str = "lewdware-config.sock";
    Ok(if GenericNamespaced::is_supported() {
        FILE.to_ns_name::<GenericNamespaced>()?
    } else {
        let dir = dirs::runtime_dir().unwrap_or_else(std::env::temp_dir);
        dir.join(FILE).to_fs_name::<GenericFilePath>()?
    })
}

pub async fn claim(paths: &[std::path::PathBuf]) -> anyhow::Result<Claim> {
    claim_on(socket_name()?, paths).await
}

async fn claim_on(name: Name<'static>, paths: &[std::path::PathBuf]) -> anyhow::Result<Claim> {
    if let Ok(mut stream) = Stream::connect(name.clone()).await {
        shared::ipc::write_line(&mut stream.send, &serde_json::to_string(paths)?).await?;
        return Ok(Claim::Secondary);
    }

    // Nothing answered, so any socket file left behind is stale.
    let listener = bind_listener(name)?;
    let (sender, receiver) = async_channel::unbounded();
    smol::spawn(async move {
        while let Ok(mut stream) = listener.accept().await {
            let sender = sender.clone();
            smol::spawn(async move {
                // Old instances sent "show". Treat it as an empty list for compatibility.
                if let Ok(line) = shared::ipc::read_line(&mut stream.recv).await {
                    let paths = if line.trim() == "show" {
                        Some(Vec::new())
                    } else {
                        serde_json::from_str::<Vec<std::path::PathBuf>>(&line).ok()
                    };
                    if let Some(paths) = paths {
                        let _ = sender.try_send(
                            paths
                                .into_iter()
                                .filter(|path| path.is_absolute())
                                .collect(),
                        );
                    }
                }
            })
            .detach();
        }
    })
    .detach();
    Ok(Claim::Primary(receiver))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_second_launch_hands_over_paths_and_can_still_just_show() {
        runtime_test();
    }
    fn runtime_test() {
        smol::block_on(async {
            let name = format!("lewdware-config-test-{}.sock", uuid::Uuid::new_v4())
                .to_ns_name::<GenericNamespaced>()
                .unwrap();
            let Claim::Primary(requests) = claim_on(name.clone(), &[]).await.unwrap() else {
                panic!("expected primary");
            };
            let paths = vec![
                std::path::absolute("A pack # ü.lwpack").unwrap(),
                std::path::absolute("mode.lwmode").unwrap(),
            ];
            assert!(matches!(
                claim_on(name.clone(), &paths).await.unwrap(),
                Claim::Secondary
            ));
            assert_eq!(requests.recv().await.unwrap(), paths);
            assert!(matches!(
                claim_on(name, &[]).await.unwrap(),
                Claim::Secondary
            ));
            assert!(requests.recv().await.unwrap().is_empty());
        });
    }
}
