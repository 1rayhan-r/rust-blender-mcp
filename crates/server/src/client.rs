//! Async, multiplexed connection to one Blender instance.

use anyhow::{Context, bail};
use bmcp_proto::{
    BridgeMsg, ClientMsg, ExecPolicy, Failure, Hello, HelloAck, InstanceFile, MAX_FRAME, Op,
    PROTO_VERSION, Reply, decode, encode, socket_name,
};
use interprocess::local_socket::tokio::{Stream, prelude::*};
use serde::{Serialize, de::DeserializeOwned};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};

pub type Progress = mpsc::UnboundedSender<(f32, String)>;

struct Pending {
    done: oneshot::Sender<Result<Reply, Failure>>,
    progress: Option<Progress>,
}

pub enum CallError {
    /// The connection to Blender broke.
    Transport(String),
    /// Blender answered with a failure.
    Failed(Failure),
}

pub struct Client {
    stream: Arc<Stream>,
    write: tokio::sync::Mutex<()>,
    pending: Arc<Mutex<HashMap<u64, Pending>>>,
    next: AtomicU64,
    closed: Arc<AtomicBool>,
    pub ack: HelloAck,
    pub info: InstanceFile,
}

async fn send<T: Serialize>(stream: &Stream, msg: &T) -> anyhow::Result<()> {
    let buf = encode(msg)?;
    let mut w = stream;
    w.write_all(&buf).await?;
    w.flush().await?;
    Ok(())
}

async fn recv<T: DeserializeOwned>(stream: &Stream) -> anyhow::Result<T> {
    let mut r = stream;
    let mut len = [0u8; 4];
    r.read_exact(&mut len).await?;
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_FRAME {
        bail!("frame of {len} bytes exceeds the limit");
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body).await?;
    Ok(decode(&body)?)
}

impl Client {
    pub async fn connect(
        info: InstanceFile,
        policy: ExecPolicy,
        read_only: bool,
    ) -> anyhow::Result<Arc<Self>> {
        let stream = Stream::connect(socket_name(&info.pipe)?).await?;
        let hello = Hello {
            proto: PROTO_VERSION,
            token: info.token.clone(),
            client: format!("rust-blender-mcp {}", env!("CARGO_PKG_VERSION")),
            policy,
            read_only,
        };
        send(&stream, &hello).await?;
        let ack: HelloAck = tokio::time::timeout(Duration::from_secs(5), recv(&stream))
            .await
            .context("handshake timed out")??;
        if !ack.ok {
            bail!(
                "Blender refused the connection: {}",
                ack.error.unwrap_or_default()
            );
        }
        let stream = Arc::new(stream);
        let pending: Arc<Mutex<HashMap<u64, Pending>>> = Arc::default();
        let closed = Arc::new(AtomicBool::new(false));
        {
            let (stream, pending, closed) = (stream.clone(), pending.clone(), closed.clone());
            tokio::spawn(async move {
                loop {
                    match recv::<BridgeMsg>(&stream).await {
                        Ok(BridgeMsg::Progress {
                            id,
                            fraction,
                            message,
                        }) => {
                            if let Some(p) = pending
                                .lock()
                                .unwrap()
                                .get(&id)
                                .and_then(|p| p.progress.clone())
                            {
                                let _ = p.send((fraction, message));
                            }
                        }
                        Ok(BridgeMsg::Done { id, result }) => {
                            if let Some(p) = pending.lock().unwrap().remove(&id) {
                                let _ = p.done.send(result);
                            }
                        }
                        Err(_) => break,
                    }
                }
                closed.store(true, Ordering::SeqCst);
                // Dropping the senders wakes every waiter with a transport error.
                pending.lock().unwrap().clear();
            });
        }
        Ok(Arc::new(Self {
            stream,
            write: Default::default(),
            pending,
            next: AtomicU64::new(1),
            closed,
            ack,
            info,
        }))
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    async fn write_msg(&self, msg: &ClientMsg) -> anyhow::Result<()> {
        let _guard = self.write.lock().await;
        send(&self.stream, msg).await
    }

    /// Sends one operation and waits for its result. Dropping the returned
    /// future cancels the operation inside Blender.
    pub async fn call(
        self: &Arc<Self>,
        op: Op,
        progress: Option<Progress>,
    ) -> Result<Reply, CallError> {
        if self.is_closed() {
            return Err(CallError::Transport(
                "connection to Blender is closed".into(),
            ));
        }
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (done, wait) = oneshot::channel();
        self.pending
            .lock()
            .unwrap()
            .insert(id, Pending { done, progress });
        let mut guard = CancelOnDrop {
            client: self.clone(),
            id,
            armed: true,
        };
        if let Err(e) = self.write_msg(&ClientMsg::Request { id, op }).await {
            guard.armed = false;
            self.pending.lock().unwrap().remove(&id);
            self.closed.store(true, Ordering::SeqCst);
            return Err(CallError::Transport(e.to_string()));
        }
        let result = wait.await;
        guard.armed = false;
        match result {
            Ok(Ok(reply)) => Ok(reply),
            Ok(Err(failure)) => Err(CallError::Failed(failure)),
            Err(_) => Err(CallError::Transport(
                "Blender closed the connection (it may have quit or crashed)".into(),
            )),
        }
    }
}

struct CancelOnDrop {
    client: Arc<Client>,
    id: u64,
    armed: bool,
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.client.pending.lock().unwrap().remove(&self.id);
        let (client, id) = (self.client.clone(), self.id);
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                let _ = client.write_msg(&ClientMsg::Cancel { id }).await;
            });
        }
    }
}
