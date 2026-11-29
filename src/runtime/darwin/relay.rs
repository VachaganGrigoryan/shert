use anyhow::{Context, Result};
use std::{
    net::{Ipv4Addr, TcpListener},
    os::unix::net::UnixListener,
    thread,
    time::Duration,
};
use tempfile::TempDir;
use tokio::{net::UnixStream, sync::oneshot, task::JoinSet};

pub(super) struct Relay {
    stop: Option<oneshot::Sender<()>>,
    thread: Option<thread::JoinHandle<()>>,
    _directory: TempDir,
}

impl Relay {
    pub(super) fn start(port: u16) -> Result<(Self, UnixListener)> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))
            .with_context(|| format!("bind Darwin loopback port {port}"))?;
        listener.set_nonblocking(true)?;
        let directory = tempfile::Builder::new()
            .prefix("shert-relay-")
            .tempdir_in("/private/tmp")?;
        let path = directory.path().join("listen");
        let unix = UnixListener::bind(&path)?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let (stop, stopped) = oneshot::channel();
        let thread = thread::Builder::new().name("shert-darwin-relay".into()).spawn(move || {
            runtime.block_on(async {
                let Ok(listener) = tokio::net::TcpListener::from_std(listener) else { return };
                let mut stopped = stopped;
                let mut clients = JoinSet::new();
                loop {
                    tokio::select! {
                        _ = &mut stopped => break,
                        result = listener.accept(), if clients.len() < 32 => {
                            let Ok((mut tcp, _)) = result else { break };
                            let path = path.clone();
                            clients.spawn(async move {
                                if let Ok(Ok(mut unix)) = tokio::time::timeout(
                                    Duration::from_secs(3), UnixStream::connect(path)
                                ).await {
                                    let _ = tokio::io::copy_bidirectional(&mut tcp, &mut unix).await;
                                }
                            });
                        }
                        _ = clients.join_next(), if !clients.is_empty() => (),
                    }
                }
            });
        })?;
        Ok((
            Self {
                stop: Some(stop),
                thread: Some(thread),
                _directory: directory,
            },
            unix,
        ))
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
