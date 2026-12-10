//! Outbound protocol adapter. One heartbeat and at most one opt-in sync job.
#[cfg(test)]
#[path = "network_tests.rs"]
mod tests;
use crate::{
    config::Configuration,
    lifecycle::{NoticeMemory, Participation, Phase, diagnostic_text},
    sync_apply::Root,
};
use bootleg_core::{
    api::{ApiError, ErrorResponse},
    protocol::*,
    sync::{ApplyStatus, Dispatch, OVERLAY_SUBPROTOCOL, Reply, SUBPROTOCOL},
    *,
};
use futures_util::{SinkExt, StreamExt};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    net::TcpStream,
    sync::watch,
    task::JoinHandle,
    time::{Instant as Timer, sleep, sleep_until, timeout},
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async_with_config,
    tungstenite::{self, Message, client::IntoClientRequest, protocol::WebSocketConfig},
};

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;
enum Failure {
    Transport,
    Server(ApiError),
    Stop,
    Legacy,
}
enum Incoming {
    Base(ServerFrame),
    Sync(Dispatch),
}
struct ApplyJob {
    id: String,
    stop: Arc<AtomicBool>,
    task: JoinHandle<ApplyStatus>,
    deadline: Timer,
}
impl Drop for ApplyJob {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}
#[derive(Default)]
struct SyncSession {
    overlay: bool,
    root: Option<Arc<Root>>,
    job: Option<ApplyJob>,
}
impl SyncSession {
    async fn drain(&mut self) {
        if let Some(mut job) = self.job.take() {
            job.stop.store(true, Ordering::Release);
            let _ = (&mut job.task).await;
        }
    }
}
fn report(error: &ApiError) {
    eprintln!(
        "smuggler: {:?}: {} (request {})",
        error.level,
        diagnostic_text(error.message.as_str()),
        diagnostic_text(error.request_id.as_str())
    );
}
fn registration(c: &Configuration) -> AgentFrame {
    AgentFrame::Register {
        protocol_version: PROTOCOL_VERSION,
        project_id: c.project.clone(),
        container_id: c.container.clone(),
        display_name: c.name.clone(),
        build_commit: c.baseline.commit.clone(),
        build_dirty: c.baseline.dirty,
        platform: Platform {
            os: std::env::consts::OS.parse().unwrap(),
            arch: std::env::consts::ARCH.parse().unwrap(),
        },
        agent_version: env!("CARGO_PKG_VERSION").parse().unwrap(),
        runtime: Some(RuntimeMetadata {
            pod_uid: c.runtime.pod_uid.clone(),
            pod_name: c.runtime.pod_name.clone(),
            namespace: c.runtime.namespace.clone(),
            container_name: c.runtime.container_name.clone(),
            cluster_name: c.runtime.cluster_name.clone(),
            runtime_hint: None,
        }),
        application_state: ApplicationState::Running,
    }
}
async fn send(socket: &mut Socket, frame: AgentFrame) -> Result<(), Failure> {
    let text = encode_agent_frame(&frame).map_err(|_| Failure::Transport)?;
    send_text(socket, text).await
}
async fn send_text(socket: &mut Socket, text: String) -> Result<(), Failure> {
    timeout(
        Duration::from_secs(2),
        socket.send(Message::Text(text.into())),
    )
    .await
    .map_err(|_| Failure::Transport)?
    .map_err(|_| Failure::Transport)
}
async fn receive(socket: &mut Socket, sync: bool) -> Result<Incoming, Failure> {
    loop {
        match socket.next().await {
            Some(Ok(Message::Text(text))) => {
                return match decode_server_frame(&text) {
                    Ok(ServerFrame::Error { error }) => Err(Failure::Server(error)),
                    Ok(other) => Ok(Incoming::Base(other)),
                    Err(_) if sync => serde_json::from_str(&text)
                        .map(Incoming::Sync)
                        .map_err(|_| Failure::Transport),
                    Err(_) => Err(Failure::Transport),
                };
            }
            Some(Ok(Message::Ping(_))) => {
                timeout(Duration::from_secs(2), socket.flush())
                    .await
                    .map_err(|_| Failure::Transport)?
                    .map_err(|_| Failure::Transport)?;
            }
            Some(Ok(Message::Pong(_))) => {}
            _ => return Err(Failure::Transport),
        }
    }
}
async fn session(
    socket: &mut Socket,
    c: &Configuration,
    policy: &mut Participation,
    notices: &mut NoticeMemory,
    sync: &mut SyncSession,
) -> Result<(), Failure> {
    let epoch = Instant::now();
    policy
        .begin(epoch.elapsed())
        .map_err(|_| Failure::Transport)?;
    send(socket, registration(c)).await?;
    let registered = timeout(
        Duration::from_secs(5).saturating_sub(epoch.elapsed()),
        receive(socket, false),
    )
    .await
    .map_err(|_| Failure::Transport)??;
    let session_id = match registered {
        Incoming::Base(ServerFrame::Registered {
            smuggler_session_id,
            heartbeat_interval_seconds,
            lease_timeout_seconds,
            notices: received,
            ..
        }) => {
            policy
                .registered(
                    smuggler_session_id.clone(),
                    epoch.elapsed(),
                    heartbeat_interval_seconds,
                    lease_timeout_seconds,
                )
                .map_err(|_| Failure::Transport)?;
            for notice in received.as_slice() {
                if notices.first_seen(notice.id.as_str()) {
                    eprintln!(
                        "smuggler: {:?}: {}",
                        notice.level,
                        diagnostic_text(notice.message.as_str())
                    );
                }
            }
            smuggler_session_id
        }
        _ => return Err(Failure::Transport),
    };
    let interval = Duration::from_secs(15);
    let mut heartbeat = Timer::now() + interval;
    let mut awaiting_ack = false;
    loop {
        let deadline = sync.job.as_ref().map(|job| job.deadline);
        let negotiated = sync.root.is_some();
        let result = tokio::select! {
            biased;
            _ = async { sleep_until(deadline.unwrap()).await }, if deadline.is_some() => {
                let job = sync.job.as_ref().unwrap();
                job.stop.store(true, Ordering::Release);
                send_result(socket, &job.id, &session_id, ApplyStatus::Unknown).await?;
                return Err(Failure::Transport);
            }
            _ = sleep_until(heartbeat) => {
                if awaiting_ack { return Err(Failure::Transport); }
                let id = policy.heartbeat(epoch.elapsed()).map_err(|_| Failure::Transport)?;
                heartbeat = Timer::now() + interval;
                awaiting_ack = true;
                send(socket, AgentFrame::Heartbeat { smuggler_session_id: id, application_state: ApplicationState::Running }).await?;
                continue;
            }
            status = async { (&mut sync.job.as_mut().unwrap().task).await }, if deadline.is_some() => {
                Some(status.unwrap_or(ApplyStatus::Unknown))
            }
            incoming = receive(socket, negotiated) => {
                match incoming? {
                    Incoming::Base(ServerFrame::HeartbeatAck { smuggler_session_id, .. }) if awaiting_ack => {
                        policy.acknowledged(&smuggler_session_id, epoch.elapsed()).map_err(|_| Failure::Transport)?;
                        awaiting_ack = false;
                        heartbeat = Timer::now() + interval;
                    }
                    Incoming::Sync(Dispatch::Sync { sync_id, smuggler_session_id, build_commit, changes })
                        if smuggler_session_id == session_id && sync.job.is_none() && !sync_id.is_empty() => {
                            let overlay = build_commit.is_some();
                            if overlay && (!sync.overlay || c.baseline.dirty != Some(false)
                                || build_commit != c.baseline.commit) {
                                send_result(socket, &sync_id, &session_id, ApplyStatus::Rejected).await?;
                                continue;
                            }
                            let root = sync.root.as_ref().ok_or(Failure::Transport)?.clone();
                            let stop = Arc::new(AtomicBool::new(false));
                            let worker_stop = stop.clone();
                            sync.job = Some(ApplyJob {
                                id: sync_id,
                                stop,
                                task: tokio::task::spawn_blocking(move || root.apply(&changes, overlay, &worker_stop)),
                                deadline: Timer::now() + Duration::from_secs(15),
                            });
                        }
                    _ => return Err(Failure::Transport),
                }
                None
            }
        };
        if let Some(status) = result {
            let job = sync.job.take().unwrap();
            send_result(socket, &job.id, &session_id, status).await?;
        }
    }
}
async fn send_result(
    socket: &mut Socket,
    id: &str,
    session: &SmugglerSessionId,
    status: ApplyStatus,
) -> Result<(), Failure> {
    let text = serde_json::to_string(&Reply::SyncResult {
        sync_id: id,
        smuggler_session_id: session,
        status,
    })
    .map_err(|_| Failure::Transport)?;
    if text.len() > MAX_FRAME_BYTES {
        return Err(Failure::Transport);
    }
    send_text(socket, text).await
}
async fn connect(c: &Configuration, offer_sync: bool) -> Result<(Socket, bool), Failure> {
    let mut request = c
        .endpoint
        .as_str()
        .into_client_request()
        .map_err(|_| Failure::Transport)?;
    let headers = request.headers_mut();
    let mut authorization = format!("Bearer {}", c.credential.expose_secret())
        .parse::<tungstenite::http::HeaderValue>()
        .map_err(|_| Failure::Transport)?;
    authorization.set_sensitive(true);
    headers.insert("Authorization", authorization);
    if offer_sync {
        headers.insert(
            "Sec-WebSocket-Protocol",
            format!("{OVERLAY_SUBPROTOCOL}, {SUBPROTOCOL}")
                .parse()
                .unwrap(),
        );
    }
    for (key, value) in [
        ("Bootleg-Client", "smuggler"),
        ("Bootleg-Client-Version", env!("CARGO_PKG_VERSION")),
        ("Bootleg-Protocol-Version", "1"),
    ] {
        headers.insert(
            tungstenite::http::HeaderName::from_bytes(key.as_bytes()).unwrap(),
            value.parse().unwrap(),
        );
    }
    let ws_config = WebSocketConfig::default()
        .max_message_size(Some(MAX_FRAME_BYTES))
        .max_frame_size(Some(MAX_FRAME_BYTES))
        .max_write_buffer_size(65536)
        .write_buffer_size(0);
    match timeout(
        Duration::from_secs(5),
        connect_async_with_config(request, Some(ws_config), false),
    )
    .await
    {
        Ok(Ok((socket, response))) => {
            let selected = response
                .headers()
                .get("Sec-WebSocket-Protocol")
                .and_then(|v| v.to_str().ok());
            let overlay = selected == Some(OVERLAY_SUBPROTOCOL);
            if offer_sync && !overlay && selected != Some(SUBPROTOCOL) {
                return Err(Failure::Transport);
            }
            Ok((socket, overlay))
        }
        Ok(Err(tungstenite::Error::Protocol(
            tungstenite::error::ProtocolError::SecWebSocketSubProtocolError(
                tungstenite::error::SubProtocolError::NoSubProtocol,
            ),
        ))) if offer_sync => Err(Failure::Legacy),
        Ok(Err(tungstenite::Error::Http(response))) => {
            if let Some(body) = response
                .body()
                .as_ref()
                .filter(|b| b.len() <= MAX_FRAME_BYTES)
                && let Ok(envelope) = serde_json::from_slice::<ErrorResponse>(body)
            {
                return Err(Failure::Server(envelope.error));
            }
            // Even without a valid envelope, never hot-loop rejected credentials.
            if matches!(response.status().as_u16(), 400 | 401 | 403 | 404) {
                eprintln!("smuggler: control plane rejected participation");
                return Err(Failure::Stop);
            }
            Err(Failure::Transport)
        }
        _ => Err(Failure::Transport),
    }
}
pub async fn run(c: Configuration, mut shutdown: watch::Receiver<bool>) {
    let mut policy = Participation::new(c.container.clone());
    let mut notices = NoticeMemory::default();
    let root = c.sync_root.as_deref().and_then(|path| match Root::open(path) {
        Ok(root) => Some(Arc::new(root)),
        Err(_) => {
            eprintln!("smuggler: sync disabled: root must be a writable, dedicated Linux tmpfs mount with openat2 support");
            None
        }
    });
    loop {
        if *shutdown.borrow() {
            return;
        }
        let connection = tokio::select! {
            _ = shutdown.changed() => return,
            result = async {
                match connect(&c, root.is_some()).await {
                    Err(Failure::Legacy) => (connect(&c, false).await, None),
                    result => (result, root.clone()),
                }
            } => result,
        };
        let outcome = match connection {
            (Ok((mut socket, overlay)), root) => {
                let mut sync = SyncSession {
                    root,
                    overlay,
                    job: None,
                };
                let result = tokio::select! {
                    _ = shutdown.changed() => Err(Failure::Stop),
                    result = session(&mut socket, &c, &mut policy, &mut notices, &mut sync) => result,
                };
                if let Some(job) = &sync.job {
                    job.stop.store(true, Ordering::Release);
                }
                let _ = timeout(Duration::from_millis(200), socket.close(None)).await;
                sync.drain().await;
                result
            }
            (Err(error), _) => Err(error),
        };
        let mut minimum = 0;
        match outcome {
            Err(Failure::Stop) => return,
            Err(Failure::Server(error)) => {
                report(&error);
                minimum = error.retry_after_seconds.unwrap_or(0);
                policy.failure(error.code);
                if policy.phase == Phase::Disabled {
                    return;
                }
            }
            _ => {
                eprintln!("smuggler: control plane unavailable; reconnecting");
                policy.disconnected();
            }
        }
        let delay = policy.retry_delay(rand::random::<f64>(), minimum);
        tokio::select! { _ = shutdown.changed() => return, _ = sleep(delay) => {} }
    }
}
