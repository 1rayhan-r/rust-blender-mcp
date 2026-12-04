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
use tokio::task::JoinHandle;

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
    write: Arc<tokio::sync::Mutex<()>>,
    reader: JoinHandle<()>,
    pending: Arc<Mutex<HashMap<u64, Pending>>>,
    next: AtomicU64,
    closed: Arc<AtomicBool>,
    pub ack: HelloAck,
    pub info: InstanceFile,
}

async fn send<T: Serialize>(stream: &Stream, msg: &T) -> anyhow::Result<()> {
    let buf = encode(msg)?;
    write_frame(stream, &buf).await?;
    Ok(())
}

async fn write_frame(mut stream: &Stream, frame: &[u8]) -> std::io::Result<()> {
    stream.write_all(frame).await?;
    stream.flush().await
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
        let reader = {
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
            })
        };
        Ok(Arc::new(Self {
            stream,
            write: Default::default(),
            reader,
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

    async fn write_frame(&self, frame: &[u8]) {
        if !self.is_closed()
            && !matches!(
                tokio::time::timeout(Duration::from_secs(30), write_frame(&self.stream, frame))
                    .await,
                Ok(Ok(()))
            )
        {
            self.closed.store(true, Ordering::SeqCst);
            self.reader.abort();
            self.pending.lock().unwrap().clear();
        }
    }

    /// Sends one operation and waits for its result. Dropping the returned
    /// future cancels the operation inside Blender.
    pub async fn call(
        self: &Arc<Self>,
        op: Op,
        progress: Option<Progress>,
    ) -> Result<Reply, CallError> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let frame = encode(&ClientMsg::Request { id, op }).map_err(|e| {
            CallError::Failed(Failure::new(bmcp_proto::FailKind::Invalid, e.to_string()))
        })?;
        let write = self.write.clone().lock_owned().await;
        let (done, wait) = oneshot::channel();
        {
            let mut pending = self.pending.lock().unwrap();
            if self.is_closed() {
                return Err(CallError::Transport(
                    "connection to Blender is closed".into(),
                ));
            }
            pending.insert(id, Pending { done, progress });
        }
        // Once the first byte has been written, finish the frame even if
        // the MCP caller cancels. Its Cancel frame follows under the same lock.
        let client = self.clone();
        tokio::spawn(async move {
            let _write = write;
            client.write_frame(&frame).await;
        });
        let mut guard = CancelOnDrop {
            client: self.clone(),
            id,
            armed: true,
        };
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

impl Drop for Client {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

struct CancelOnDrop {
    client: Arc<Client>,
    id: u64,
    armed: bool,
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if !self.armed
            || self
                .client
                .pending
                .lock()
                .unwrap()
                .remove(&self.id)
                .is_none()
        {
            return;
        }
        let (client, id) = (self.client.clone(), self.id);
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                let _write = client.write.lock().await;
                if let Ok(frame) = encode(&ClientMsg::Cancel { id }) {
                    client.write_frame(&frame).await;
                }
            });
        }
    }
}
