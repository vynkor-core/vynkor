//! D-06: `role: client` — pure WS transport to a remote host kernel.
//! One WS connection per device; the client kernel registers as itself
//! (`device_id`) with its configured capabilities in a single mux register,
//! then relays frames bidirectionally. No capability interpretation — the
//! bridge passes bytes; the local router resolves targets. See
//! docs/REMOTE_DEVICES_ROADMAP.md (D-06) and docs/DUMB_CORE_AUDIT.md (F3).

mod tls;
mod transport;

use crate::api::websocket::{frame_to_bytes, CLOSE_MAC_INVALID};
use crate::auth::frame_mac::{compute_tag, derive_session_key, verify_tag};
use crate::events::bus::{EventBus, EVENT_CURSOR_TYPE};
use crate::ipc::connection::{out_frame, Outbound, SessionKeyCell};
use crate::ipc::framing::{
    build_frame, parse_frame, serialize_header, target_as_str, target_bytes, Frame,
    FLAG_MAC_PRESENT,
};
use crate::ipc::messages::IncomingMessage;
use crate::plugins::registry::{DeviceMeta, PluginRegistry};
use crate::proto::vynkor::{
    envelope, Envelope, Event, Ping, PluginManifest, PluginRegister, Subscribe, Unsubscribe,
};
use crate::utils::config::BridgeConfig;
use crate::utils::errors::VynkorError;
use crate::utils::sync::recover_poison;
use futures_util::{SinkExt, StreamExt};
use prost::Message;
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::Error as WsError;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use tracing::{info, warn};

pub(crate) type WsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// conn_ids for bridge connections: above the WS gateway's base so the two
/// id spaces never collide in the registry's by_conn_id map. The router
/// looks the host entry up by this id to relay unknown actions upstream.
pub(crate) const BRIDGE_CONN_ID_BASE: u64 = 2_000_000_000;

const BRIDGE_MAX_BACKOFF: Duration = Duration::from_secs(30);

/// tcp connect + ws/tls handshake budget; a black-holed host would otherwise
/// hang for the os connect timeout (minutes)
pub(crate) const BRIDGE_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportKind {
    Direct,
    Relay,
}

/// network-level failure class only: the kernel knows nothing about vpns,
/// the embedder maps these to user-facing advice
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BridgeFailure {
    Unreachable,
    NoRoute,
    Timeout,
    Tls,
    Auth,
    Protocol,
    Unsupported,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BridgeStatus {
    /// host role, or client without a bridge block
    Disabled,
    Connecting {
        transport: TransportKind,
    },
    Connected {
        transport: TransportKind,
    },
    Failed {
        kind: BridgeFailure,
        detail: String,
        retry_in: Duration,
    },
}

#[derive(Debug)]
pub(crate) enum BridgeError {
    Connect(String),
    Io(std::io::ErrorKind, String),
    Tls(String),
    Http(u16),
    Timeout,
    Unsupported(String),
    Register(String),
    /// host closed with a reason that means our credentials are wrong
    Rejected(String),
    Wire(VynkorError),
    Mac,
    Disconnected,
    Shutdown,
}

impl std::fmt::Display for BridgeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BridgeError::Connect(e) => write!(f, "connect: {e}"),
            BridgeError::Io(_, e) => write!(f, "connect: {e}"),
            BridgeError::Tls(e) => write!(f, "tls: {e}"),
            BridgeError::Http(code) => write!(f, "connect: http status {code}"),
            BridgeError::Timeout => write!(f, "timed out"),
            BridgeError::Unsupported(e) => write!(f, "{e}"),
            BridgeError::Register(e) => write!(f, "registration rejected: {e}"),
            BridgeError::Rejected(e) => write!(f, "host rejected the session: {e}"),
            BridgeError::Wire(e) => write!(f, "wire: {e}"),
            BridgeError::Mac => write!(f, "frame MAC verification failed"),
            BridgeError::Disconnected => write!(f, "disconnected"),
            BridgeError::Shutdown => write!(f, "shutdown"),
        }
    }
}

impl std::error::Error for BridgeError {}

impl BridgeError {
    fn from_ws(e: WsError) -> BridgeError {
        match e {
            // tokio-rustls surfaces handshake failures as io errors wrapping rustls::Error
            WsError::Io(io)
                if io
                    .get_ref()
                    .is_some_and(|inner| inner.downcast_ref::<rustls::Error>().is_some()) =>
            {
                BridgeError::Tls(io.to_string())
            }
            WsError::Io(io) => BridgeError::Io(io.kind(), io.to_string()),
            WsError::Tls(e) => BridgeError::Tls(e.to_string()),
            WsError::Http(resp) => BridgeError::Http(resp.status().as_u16()),
            other => BridgeError::Connect(other.to_string()),
        }
    }
}

fn classify(e: &BridgeError) -> BridgeFailure {
    use std::io::ErrorKind as K;
    match e {
        BridgeError::Io(K::HostUnreachable | K::NetworkUnreachable, _) => BridgeFailure::NoRoute,
        BridgeError::Io(K::TimedOut, _) | BridgeError::Timeout => BridgeFailure::Timeout,
        // refused/reset/dns failures (other kinds) all mean "nothing answering there"
        BridgeError::Io(..) | BridgeError::Connect(_) => BridgeFailure::Unreachable,
        BridgeError::Tls(_) => BridgeFailure::Tls,
        // both ends key the frame MAC off the device secret: a tag that fails
        // either way means the secret is wrong, not that the link is flaky
        BridgeError::Http(401 | 403)
        | BridgeError::Register(_)
        | BridgeError::Rejected(_)
        | BridgeError::Mac => BridgeFailure::Auth,
        BridgeError::Http(_)
        | BridgeError::Wire(_)
        | BridgeError::Disconnected
        | BridgeError::Shutdown => BridgeFailure::Protocol,
        BridgeError::Unsupported(_) => BridgeFailure::Unsupported,
    }
}

/// Host-outbound channels of every live bridge connection. The router's
/// forward() miss path falls through to this to reach the host.
#[derive(Clone)]
pub struct BridgeHandle {
    conns: Arc<Mutex<Vec<mpsc::Sender<Outbound>>>>,
    status: Arc<watch::Sender<BridgeStatus>>,
    retry: Arc<tokio::sync::Notify>,
}

impl Default for BridgeHandle {
    fn default() -> Self {
        Self::with_status(watch::channel(BridgeStatus::Disabled).0)
    }
}

impl BridgeHandle {
    pub fn new() -> Self {
        Self::default()
    }

    /// publish connection status through a caller-owned channel (embedders)
    pub fn with_status(tx: watch::Sender<BridgeStatus>) -> Self {
        BridgeHandle {
            conns: Arc::default(),
            status: Arc::new(tx),
            retry: Arc::default(),
        }
    }

    /// share an embedder-owned trigger for `retry_now`
    pub fn with_retry(mut self, retry: Arc<tokio::sync::Notify>) -> Self {
        self.retry = retry;
        self
    }

    /// skip the current reconnect wait and start over at the shortest backoff
    /// (a user pressing "reconnect"); no-op while connected
    pub fn retry_now(&self) {
        self.retry.notify_waiters();
    }

    pub fn status(&self) -> watch::Receiver<BridgeStatus> {
        self.status.subscribe()
    }

    pub(crate) fn set_status(&self, s: BridgeStatus) {
        self.status.send_replace(s);
    }

    /// Best-effort relay of an unroutable local frame: sends via the live
    /// device connection — the host resolves the frame's target on its side.
    pub fn relay_to_host(&self, frame: &Frame) -> bool {
        let conns = self.conns.lock().unwrap_or_else(recover_poison);
        let Some(tx) = conns.first() else {
            return false;
        };
        // strip MAC: the bridge write loop re-tags with the host session key
        let stripped = Frame {
            magic: frame.magic,
            flags: frame.flags & !FLAG_MAC_PRESENT,
            length: frame.length,
            target: frame.target,
            crc32: frame.crc32,
            payload: frame.payload.clone(),
            mac: None,
        };
        tx.try_send(out_frame(stripped)).is_ok()
    }

    pub fn register_conn(&self, tx: mpsc::Sender<Outbound>) {
        self.conns.lock().unwrap_or_else(recover_poison).push(tx);
    }

    pub fn unregister_conn(&self, tx: &mpsc::Sender<Outbound>) {
        self.conns
            .lock()
            .unwrap_or_else(recover_poison)
            .retain(|c| !c.same_channel(tx));
    }

    pub fn is_connected(&self) -> bool {
        !self.conns.lock().unwrap_or_else(recover_poison).is_empty()
    }
}

pub struct Bridge {
    config: BridgeConfig,
    device_id: String,
    registry: Arc<PluginRegistry>,
    router_tx: mpsc::Sender<IncomingMessage>,
    handle: BridgeHandle,
    // FND-10: local bus whose plugin.* subscriptions are mirrored to the
    // host; host events arrive back through it
    events: Option<Arc<EventBus>>,
    // last host stream cursor applied locally (persisted in events.db meta)
    cursor: Arc<Mutex<String>>,
}

/// events.db meta key holding the host stream cursor
const CURSOR_META_KEY: &str = "bridge_cursor";

/// Host events a client mirrors for its local subscribers: plugin-published
/// ones only. `system.*` describes the host's own plugins and `*` would pull
/// those in too, so neither crosses.
fn forwardable(pattern: &str) -> bool {
    pattern.starts_with("plugin.")
}

impl Clone for Bridge {
    fn clone(&self) -> Self {
        Bridge {
            config: self.config.clone(),
            device_id: self.device_id.clone(),
            registry: Arc::clone(&self.registry),
            router_tx: self.router_tx.clone(),
            handle: self.handle.clone(),
            events: self.events.clone(),
            cursor: Arc::clone(&self.cursor),
        }
    }
}

impl Bridge {
    /// ping interval; 0 would spin the write loop (load_config clamps too,
    /// this covers configs built in code)
    fn keepalive(&self) -> Duration {
        Duration::from_secs(match self.config.keepalive_secs {
            0 => 15,
            n => n,
        })
    }

    pub fn new(
        config: BridgeConfig,
        device_id: String,
        registry: Arc<PluginRegistry>,
        router_tx: mpsc::Sender<IncomingMessage>,
        handle: BridgeHandle,
    ) -> Self {
        Bridge {
            config,
            device_id,
            registry,
            router_tx,
            handle,
            events: None,
            cursor: Arc::new(Mutex::new(String::new())),
        }
    }

    /// Mirror local `plugin.*` subscriptions to the host and publish the
    /// host's events on `bus` (FND-10).
    pub fn with_events(mut self, bus: Arc<EventBus>) -> Self {
        self.events = Some(bus);
        self
    }

    /// One connection task for the whole device; it outlives every individual
    /// connection (reconnect with backoff).
    pub async fn run(self) {
        let mut backoff = Duration::from_secs(1);
        loop {
            let result = self.one_cycle().await;
            // run_conn leaves Connected in place until we replace it below
            if matches!(*self.handle.status.borrow(), BridgeStatus::Connected { .. }) {
                backoff = Duration::from_secs(1);
            }
            let (kind, detail) = match result {
                Ok(()) => {
                    info!("bridge connection closed");
                    (
                        BridgeFailure::Protocol,
                        "host closed the connection".to_string(),
                    )
                }
                Err(BridgeError::Shutdown) => return,
                Err(e) => {
                    // unsupported transports warn once, where they are tried
                    if !matches!(e, BridgeError::Unsupported(_)) {
                        warn!(error = %e, "bridge connection failed");
                    }
                    (classify(&e), e.to_string())
                }
            };
            self.handle.set_status(BridgeStatus::Failed {
                kind,
                detail,
                retry_in: backoff,
            });
            tokio::select! {
                _ = tokio::time::sleep(backoff) => {
                    backoff = (backoff * 2).min(BRIDGE_MAX_BACKOFF);
                }
                _ = self.handle.retry.notified() => {
                    backoff = Duration::from_secs(1);
                }
            }
        }
    }

    /// walk the transport list in order; the first that connects runs the
    /// session, otherwise the last connect error is returned
    async fn one_cycle(&self) -> Result<(), BridgeError> {
        let token = self.config.token.clone().unwrap_or_default();
        let transports = self.config.effective_transports();
        let mut last_err = None;
        for (i, t) in transports.iter().enumerate() {
            let kind = t.kind();
            self.handle
                .set_status(BridgeStatus::Connecting { transport: kind });
            match transport::connect(t, &token).await {
                Ok(ws) => return self.run_conn(ws, kind).await,
                Err(e) => {
                    // the last one is reported by `run` with the backoff
                    if i + 1 < transports.len() && !matches!(e, BridgeError::Unsupported(_)) {
                        warn!(error = %e, transport = ?kind, "bridge transport failed, trying next");
                    }
                    last_err = Some(e);
                }
            }
        }
        Err(last_err.unwrap_or_else(|| BridgeError::Connect("no transports configured".into())))
    }

    async fn run_conn(&self, ws: WsStream, transport: TransportKind) -> Result<(), BridgeError> {
        let conn_id = BRIDGE_CONN_ID_BASE;
        let caps = self.config.mirror.clone();
        let token = self.config.token.clone().unwrap_or_default();
        let (mut ws_write, mut ws_read) = ws.split();
        // any inbound message (pong included) resets this; see read_loop
        let silence_limit = self.keepalive() * 3;

        // register the device itself, unauthenticated at the frame level (MAC
        // arms only after the ack) — mirrors the SDK register_full flow. One
        // mux register: plugin_id = device_id, every capability at once.
        let manifest = PluginManifest {
            permissions: vec![
                "PERMISSION_IPC_SEND".to_string(),
                "PERMISSION_EVENT_PUBLISH".to_string(),
            ],
            ..Default::default()
        };
        let reg = PluginRegister {
            plugin_id: self.device_id.clone(),
            version: "1.0.0".to_string(),
            manifest: Some(manifest),
            jwt_token: token,
            device_id: self.device_id.clone(),
            capabilities: caps.clone(),
            ..Default::default()
        };
        let env = Envelope {
            payload: Some(envelope::Payload::PluginRegister(reg)),
            ..Default::default()
        };
        let mut payload = Vec::new();
        env.encode(&mut payload)
            .map_err(|_| BridgeError::Wire(VynkorError::Internal("encode register".into())))?;
        let frame = build_frame("kernel", 0, payload);
        ws_write
            .send(WsMessage::binary(frame_to_bytes(&frame)))
            .await
            .map_err(BridgeError::from_ws)?;

        let session_key: Option<[u8; 32]> = loop {
            let bytes = next_binary(&mut ws_read, silence_limit).await?;
            let frame = parse_frame(&bytes).await.map_err(BridgeError::Wire)?;
            let env = Envelope::decode(frame.payload.as_ref()).map_err(|_| {
                BridgeError::Wire(VynkorError::Internal("decode register ack".into()))
            })?;
            match env.payload {
                Some(envelope::Payload::PluginRegisterAck(ack)) => {
                    if !ack.accepted {
                        return Err(BridgeError::Register(ack.reject_reason));
                    }
                    let key = match &self.config.secret {
                        Some(secret) if !ack.session_nonce.is_empty() => Some(derive_session_key(
                            secret.as_bytes(),
                            &ack.session_nonce,
                            &self.device_id,
                        )),
                        _ => None,
                    };
                    // not Connected yet: the ack is sent before the MAC arms,
                    // so it proves the token but not the secret (read_loop)
                    info!(plugin_id = %self.device_id, "device registered on host");
                    break key;
                }
                Some(envelope::Payload::Error(err)) => {
                    return Err(BridgeError::Register(format!(
                        "{}: {}",
                        err.message, err.details
                    )))
                }
                _ => {
                    warn!("unexpected frame before registration ack");
                    continue;
                }
            }
        };

        // one local entry for the device; the router resolves the bare cap
        // names and falls through to this handle for host-bound frames. The
        // entry carries no action surface — it is a routing proxy, never a
        // provider — so host-bound actions never loop back to the host.
        let (host_tx, host_rx) = mpsc::channel::<Outbound>(64);
        let local_manifest = PluginManifest {
            ipc_targets: caps.clone(),
            permissions: vec!["PERMISSION_IPC_SEND".to_string()],
            ..Default::default()
        };
        let meta = DeviceMeta {
            device_id: self.device_id.clone(),
            user_id: "default".to_string(),
            capabilities: caps.clone(),
            ..Default::default()
        };
        self.registry
            .register_with_device(
                self.device_id.clone(),
                conn_id,
                local_manifest,
                host_tx.clone(),
                meta,
            )
            .map_err(|e| BridgeError::Register(e.to_string()))?;
        self.handle.register_conn(host_tx.clone());

        // host-bound frames: the local kernel addresses its peers as "client"
        // (build_outbound), but the host only accepts SDK-style frames that
        // address it as "kernel" — rewrite here, once, on the way out
        // guards: aborting the bridge task (kernel shutdown) drops run_conn
        // mid-await, and a detached writer would keep the host connection
        // (and its pings) alive after the kernel is gone
        let _write_task = AbortOnDrop(tokio::spawn(write_loop(
            ws_write,
            host_rx,
            session_key,
            self.keepalive(),
        )));

        // provoke a MAC'd reply at once: a wrong secret then fails here,
        // before Connected, instead of on the first real frame
        let _ = host_tx.send(out_frame(probe_frame())).await;

        let sink = match &self.events {
            Some(bus) => {
                let empty = self.cursor.lock().unwrap_or_else(recover_poison).is_empty();
                if empty {
                    if let Some(saved) = bus.load_meta(CURSOR_META_KEY).await {
                        *self.cursor.lock().unwrap_or_else(recover_poison) = saved;
                    }
                }
                Some(EventSink {
                    bus: Arc::clone(bus),
                    registry: Arc::clone(&self.registry),
                    cursor: Arc::clone(&self.cursor),
                })
            }
            None => None,
        };
        let _mirror_task = self.events.as_ref().map(|bus| {
            AbortOnDrop(tokio::spawn(mirror_subscriptions(
                Arc::clone(bus),
                host_tx.clone(),
                Arc::clone(&self.cursor),
            )))
        });

        let session_cell: SessionKeyCell = Arc::new(Mutex::new(None));
        let result = read_loop(
            &mut ws_read,
            conn_id,
            &self.device_id,
            session_key,
            host_tx.clone(),
            self.router_tx.clone(),
            session_cell,
            silence_limit,
            Some((&self.handle, transport)),
            sink.as_ref(),
        )
        .await;

        self.registry.unregister(&self.device_id);
        self.handle.unregister_conn(&host_tx);
        result
    }
}

/// http(s):// base URLs get their scheme swapped and default to the /ws
/// gateway path; ws(s):// URLs are used verbatim.
fn resolve_ws_url(host_url: &str) -> Result<String, BridgeError> {
    if host_url.starts_with("ws://") || host_url.starts_with("wss://") {
        return Ok(host_url.to_string());
    }
    let bad = || {
        BridgeError::Wire(VynkorError::Internal(
            "host_url must start with ws://, wss://, http://, or https://".into(),
        ))
    };
    let (scheme, rest) = host_url.split_once("://").ok_or_else(bad)?;
    let ws_scheme = crate::utils::url::ws_scheme_for(scheme).ok_or_else(bad)?;
    let (host, path) = match rest.split_once('/') {
        Some((h, p)) => (h, format!("/{p}")),
        None => (rest, crate::utils::url::DEFAULT_WS_PATH.to_string()),
    };
    Ok(format!("{ws_scheme}://{host}{path}"))
}

async fn next_binary(
    ws_read: &mut futures_util::stream::SplitStream<WsStream>,
    silence_limit: Duration,
) -> Result<Vec<u8>, BridgeError> {
    loop {
        let next = tokio::time::timeout(silence_limit, ws_read.next())
            .await
            .map_err(|_| BridgeError::Timeout)?;
        match next {
            Some(Ok(WsMessage::Binary(b))) => return Ok(b.to_vec()),
            Some(Ok(WsMessage::Close(f))) => return Err(closed(f)),
            None => return Err(BridgeError::Disconnected),
            Some(Ok(_)) => continue,
            Some(Err(e)) => return Err(BridgeError::from_ws(e)),
        }
    }
}

/// a host close carries its reason in the code; anything but a MAC refusal
/// reads as the host going away
fn closed(frame: Option<CloseFrame>) -> BridgeError {
    match frame {
        Some(f) if u16::from(f.code) == CLOSE_MAC_INVALID => {
            BridgeError::Rejected(f.reason.to_string())
        }
        _ => BridgeError::Disconnected,
    }
}

/// kernel Ping: every host answers it, MAC'd once the session is armed
fn probe_frame() -> Frame {
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let env = Envelope {
        payload: Some(envelope::Payload::Ping(Ping { timestamp })),
        ..Default::default()
    };
    build_frame("kernel", 0, env.encode_to_vec())
}

async fn write_loop(
    mut ws_write: futures_util::stream::SplitSink<WsStream, WsMessage>,
    mut rx: mpsc::Receiver<Outbound>,
    key: Option<[u8; 32]>,
    keepalive: Duration,
) {
    // ping only when idle: any outbound frame already proves liveness to the
    // host, and the host's pong (or any frame) feeds read_loop's deadline
    let idle = tokio::time::sleep(keepalive);
    tokio::pin!(idle);
    loop {
        let item = tokio::select! {
            item = rx.recv() => match item {
                Some(item) => item,
                None => break,
            },
            _ = &mut idle => {
                if ws_write.send(WsMessage::Ping(Default::default())).await.is_err() {
                    break;
                }
                idle.as_mut().reset(tokio::time::Instant::now() + keepalive);
                continue;
            }
        };
        let mut frame = match item {
            Outbound::Frame(f) => *f,
            // the local router never arms bridge conns (registration bypasses
            // the register arm) — nothing to do
            Outbound::EnableMac(_, _) => continue,
        };
        if target_as_str(&frame) == Some("client") {
            frame.target = target_bytes("kernel");
        }
        if let Some(k) = &key {
            frame.flags |= FLAG_MAC_PRESENT;
            let header = serialize_header(&frame);
            frame.mac = Some(compute_tag(k, &header, &frame.payload));
        }
        if ws_write
            .send(WsMessage::binary(frame_to_bytes(&frame)))
            .await
            .is_err()
        {
            break;
        }
        idle.as_mut().reset(tokio::time::Instant::now() + keepalive);
    }
}

#[allow(clippy::too_many_arguments)]
async fn read_loop(
    ws_read: &mut futures_util::stream::SplitStream<WsStream>,
    conn_id: u64,
    device_id: &str,
    key: Option<[u8; 32]>,
    host_tx: mpsc::Sender<Outbound>,
    router_tx: mpsc::Sender<IncomingMessage>,
    session_cell: SessionKeyCell,
    silence_limit: Duration,
    // published as Connected on the first host frame that verifies
    mut pending: Option<(&BridgeHandle, TransportKind)>,
    events: Option<&EventSink>,
) -> Result<(), BridgeError> {
    // a host that stops answering without closing tcp (sleep, wifi drop)
    // never errors the socket: bound every read instead
    while let Some(item) = tokio::time::timeout(silence_limit, ws_read.next())
        .await
        .map_err(|_| BridgeError::Timeout)?
    {
        let bytes = match item {
            Ok(WsMessage::Binary(b)) => b,
            Ok(WsMessage::Close(f)) => return Err(closed(f)),
            Ok(_) => continue,
            Err(e) => return Err(BridgeError::from_ws(e)),
        };
        let mut frame = parse_frame(&bytes).await.map_err(BridgeError::Wire)?;
        if let Some(k) = &key {
            let tag_present = frame.flags & FLAG_MAC_PRESENT != 0 && frame.mac.is_some();
            let valid = tag_present
                && verify_tag(
                    k,
                    &serialize_header(&frame),
                    &frame.payload,
                    frame.mac.as_ref().unwrap(),
                );
            if !valid {
                warn!(conn_id, "bridge frame MAC invalid — dropping connection");
                return Err(BridgeError::Mac);
            }
        }
        if let Some((handle, transport)) = pending.take() {
            handle.set_status(BridgeStatus::Connected { transport });
        }
        // the local router re-tags with the local plugin's key on the way
        // out — strip the host's tag here
        frame.flags &= !FLAG_MAC_PRESENT;
        frame.mac = None;
        // FND-10: host events are for the local bus, not the router
        if let Some(sink) = events {
            if let Ok(Envelope {
                payload: Some(envelope::Payload::Event(ev)),
                ..
            }) = Envelope::decode(frame.payload.as_ref())
            {
                sink.accept(ev).await;
                continue;
            }
        }
        // kernel-generated frames go to the local kernel; device traffic is
        // addressed by the host's fully-qualified name (<device_id>.<cap>) and
        // must be stripped to the bare cap so the local router finds the plugin
        let local_target = if is_kernel_routed(&frame) {
            "kernel".to_string()
        } else {
            strip_device_prefix(&frame, device_id)
        };
        frame.target = target_bytes(&local_target);
        let msg = IncomingMessage {
            conn_id,
            frame,
            write_tx: host_tx.clone(),
            session_key: session_cell.clone(),
        };
        if router_tx.send(msg).await.is_err() {
            return Err(BridgeError::Shutdown);
        }
    }
    Err(BridgeError::Disconnected)
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Where host events land on the client (FND-10).
pub(crate) struct EventSink {
    bus: Arc<EventBus>,
    registry: Arc<PluginRegistry>,
    cursor: Arc<Mutex<String>>,
}

impl EventSink {
    /// Publish one host event locally, then advance the cursor: a crash in
    /// between replays the event, and the local store drops it by id.
    async fn accept(&self, mut ev: Event) {
        let cursor = std::mem::take(&mut ev.cursor);
        if ev.event_type != EVENT_CURSOR_TYPE {
            ev.retry_count = 0;
            self.bus.publish_remote(ev, &self.registry).await;
        }
        if !cursor.is_empty() {
            *self.cursor.lock().unwrap_or_else(recover_poison) = cursor.clone();
            self.bus.save_meta(CURSOR_META_KEY, &cursor).await;
        }
    }
}

/// Keep the host's stream subscription equal to the local `plugin.*`
/// subscription set. The first Subscribe of a connection carries the saved
/// cursor so the host replays what this kernel missed; later ones only add
/// patterns to the running stream.
async fn mirror_subscriptions(
    bus: Arc<EventBus>,
    host_tx: mpsc::Sender<Outbound>,
    cursor: Arc<Mutex<String>>,
) {
    let mut generation = bus.watch_subscriptions();
    let mut sent: HashSet<String> = HashSet::new();
    loop {
        generation.borrow_and_update();
        let want: HashSet<String> = bus
            .subscribed_patterns()
            .into_iter()
            .filter(|p| forwardable(p))
            .collect();
        let mut add: Vec<String> = want.difference(&sent).cloned().collect();
        let mut del: Vec<String> = sent.difference(&want).cloned().collect();
        if !add.is_empty() {
            add.sort();
            let since = match cursor.lock().unwrap_or_else(recover_poison).as_str() {
                "" => "now".to_string(),
                c => c.to_string(),
            };
            let env = Envelope {
                payload: Some(envelope::Payload::Subscribe(Subscribe {
                    event_types: add,
                    since,
                })),
                ..Default::default()
            };
            let frame = build_frame("kernel", 0, env.encode_to_vec());
            if host_tx.send(out_frame(frame)).await.is_err() {
                return;
            }
        }
        if !del.is_empty() {
            del.sort();
            let env = Envelope {
                payload: Some(envelope::Payload::Unsubscribe(Unsubscribe {
                    event_types: del,
                })),
                ..Default::default()
            };
            let frame = build_frame("kernel", 0, env.encode_to_vec());
            if host_tx.send(out_frame(frame)).await.is_err() {
                return;
            }
        }
        sent = want;
        if generation.changed().await.is_err() {
            return;
        }
    }
}

/// host->client device frames carry `<device_id>.<cap>`; the local kernel
/// addresses the same plugin by its bare cap name. Strip the prefix. Any other
/// target (bare device id, "client") is not device traffic — hand it to the
/// kernel.
fn strip_device_prefix(frame: &Frame, device_id: &str) -> String {
    let prefix = format!("{device_id}.");
    target_as_str(frame)
        .and_then(|t| t.strip_prefix(&prefix))
        .unwrap_or("kernel")
        .to_string()
}

/// Payloads the host's kernel arms handle (mirrors the local router's
/// "kernel" arm). Everything else (Event, raw binary) is device traffic.
fn is_kernel_routed(frame: &Frame) -> bool {
    Envelope::decode(frame.payload.as_ref())
        .ok()
        .and_then(|env| env.payload)
        .is_some_and(|p| {
            matches!(
                p,
                envelope::Payload::ActionRequest(_)
                    | envelope::Payload::ActionRequestChunk(_)
                    | envelope::Payload::ActionResponse(_)
                    | envelope::Payload::ActionResponseChunk(_)
                    | envelope::Payload::SessionClose(_)
                    | envelope::Payload::ActionStreamAbort(_)
                    | envelope::Payload::Ping(_)
                    | envelope::Payload::Pong(_)
                    | envelope::Payload::Error(_)
                    | envelope::Payload::EventPublishAck(_)
                    | envelope::Payload::KernelCommandAck(_)
                    | envelope::Payload::EventAck(_)
                    | envelope::Payload::PluginRegisterAck(_)
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::vynkor::{Event, PluginRegisterAck};
    use crate::utils::config::TransportConfig;
    use axum::http::HeaderValue;
    use tokio::net::TcpListener;

    fn frame_target(frame: &Frame) -> String {
        target_as_str(frame).unwrap_or_default().to_string()
    }

    /// a local router that swallows frames: a dropped receiver would end the
    /// bridge (Shutdown) on the first host frame
    fn draining_router() -> mpsc::Sender<IncomingMessage> {
        let (tx, mut rx) = mpsc::channel::<IncomingMessage>(64);
        tokio::spawn(async move { while rx.recv().await.is_some() {} });
        tx
    }

    fn plain_frame(target: &str, env: &Envelope) -> Frame {
        let mut payload = Vec::new();
        env.encode(&mut payload).unwrap();
        build_frame(target, 0, payload)
    }

    #[test]
    fn ws_url_resolution() {
        assert_eq!(resolve_ws_url("ws://h:8080/ws").unwrap(), "ws://h:8080/ws");
        assert_eq!(resolve_ws_url("wss://h").unwrap(), "wss://h");
        assert_eq!(resolve_ws_url("http://h:8080").unwrap(), "ws://h:8080/ws");
        assert_eq!(
            resolve_ws_url("http://h:8080/ws").unwrap(),
            "ws://h:8080/ws"
        );
        assert_eq!(
            resolve_ws_url("https://h/custom").unwrap(),
            "wss://h/custom"
        );
        assert!(resolve_ws_url("ftp://h").is_err());
    }

    #[test]
    fn strip_device_prefix_maps_caps_and_kernel_frames() {
        let env = Envelope::default();
        assert_eq!(
            strip_device_prefix(&plain_frame("device-1.geo", &env), "device-1"),
            "geo"
        );
        assert_eq!(
            strip_device_prefix(&plain_frame("device-1", &env), "device-1"),
            "kernel"
        );
        assert_eq!(
            strip_device_prefix(&plain_frame("client", &env), "device-1"),
            "kernel"
        );
    }

    #[test]
    fn only_plugin_events_are_mirrored_to_the_host() {
        assert!(forwardable("plugin.sync.sync.delta"));
        assert!(forwardable("plugin.mqtt.*"));
        assert!(!forwardable("*"));
        assert!(!forwardable("system.plugin_joined"));
        assert!(!forwardable("system.*"));
    }

    #[test]
    fn kernel_routed_classification() {
        let action = Envelope {
            payload: Some(envelope::Payload::ActionRequest(
                crate::proto::vynkor::ActionRequest::default(),
            )),
            ..Default::default()
        };
        assert!(is_kernel_routed(&plain_frame("client", &action)));

        let event = Envelope {
            payload: Some(envelope::Payload::Event(Event::default())),
            ..Default::default()
        };
        assert!(!is_kernel_routed(&plain_frame("client", &event)));

        let garbage = Frame {
            payload: b"not an envelope".to_vec().into(),
            ..plain_frame("client", &event)
        };
        assert!(!is_kernel_routed(&garbage));
    }

    #[tokio::test]
    // accept_hdr_async pins the large tungstenite::Error in the fake-host callback's Result
    #[allow(clippy::result_large_err)]
    async fn bridge_registers_and_shuttles_frames_both_ways() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let host_secret = b"host-secret".to_vec();

        let registry = Arc::new(PluginRegistry::new());
        let (router_tx, mut router_rx) = mpsc::channel::<IncomingMessage>(64);
        let handle = BridgeHandle::new();

        let bridge = Bridge::new(
            BridgeConfig {
                host_url: format!("http://{addr}"),
                token: Some("test-token".to_string()),
                secret: Some(String::from_utf8(host_secret.clone()).unwrap()),
                mirror: vec!["geo".to_string()],
                ca_cert_path: None,
                ..Default::default()
            },
            "device-1".to_string(),
            Arc::clone(&registry),
            router_tx.clone(),
            handle.clone(),
        );
        let bridge_task = tokio::spawn(bridge.run());
        let probe_handle = handle.clone();

        // fake host: accept, read the register, ack with a nonce, then drive
        // the two directions. Must echo the subprotocol the client requested
        // (the real axum host does `ws.protocols(["vynkor"])`) or the client
        // aborts the handshake.
        let host = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let ws = tokio_tungstenite::accept_hdr_async(
                stream,
                |_: &tokio_tungstenite::tungstenite::handshake::server::Request,
                 mut resp: tokio_tungstenite::tungstenite::handshake::server::Response| {
                    resp.headers_mut().insert(
                        "sec-websocket-protocol",
                        HeaderValue::from_static("vynkor"),
                    );
                    Ok(resp)
                },
            )
            .await
            .unwrap();
            let (mut ws_write, mut ws_read) = ws.split();

            let msg = tokio::time::timeout(Duration::from_secs(5), ws_read.next())
                .await
                .expect("register frame timeout")
                .unwrap()
                .unwrap();
            let bytes = match msg {
                WsMessage::Binary(b) => b,
                other => panic!("expected binary register, got {other:?}"),
            };
            let frame = parse_frame(&bytes).await.unwrap();
            let env = Envelope::decode(frame.payload.as_ref()).unwrap();
            let reg = match env.payload {
                Some(envelope::Payload::PluginRegister(r)) => r,
                other => panic!("expected PluginRegister, got {other:?}"),
            };
            assert_eq!(reg.plugin_id, "device-1");
            assert_eq!(reg.capabilities, vec!["geo"]);
            assert_eq!(reg.device_id, "device-1");

            let ack = Envelope {
                payload: Some(envelope::Payload::PluginRegisterAck(PluginRegisterAck {
                    accepted: true,
                    session_nonce: b"nonce-aaaaaaaaaa".to_vec(),
                    ..Default::default()
                })),
                ..Default::default()
            };
            ws_write
                .send(WsMessage::binary(frame_to_bytes(&plain_frame(
                    "client", &ack,
                ))))
                .await
                .unwrap();

            let key = derive_session_key(&host_secret, b"nonce-aaaaaaaaaa", "device-1");

            // device -> host: the probe Ping, MAC'd, addressed to the kernel;
            // nothing verified from the host yet, so not Connected
            let msg = tokio::time::timeout(Duration::from_secs(5), ws_read.next())
                .await
                .expect("probe timeout")
                .unwrap()
                .unwrap();
            let probe = match msg {
                WsMessage::Binary(b) => parse_frame(&b).await.unwrap(),
                other => panic!("expected binary probe, got {other:?}"),
            };
            assert_eq!(frame_target(&probe), "kernel");
            assert!(verify_tag(
                &key,
                &serialize_header(&probe),
                &probe.payload,
                probe.mac.as_ref().expect("probe must be MAC'd")
            ));
            let env = Envelope::decode(probe.payload.as_ref()).unwrap();
            assert!(matches!(env.payload, Some(envelope::Payload::Ping(_))));
            assert!(!matches!(
                *probe_handle.status().borrow(),
                BridgeStatus::Connected { .. }
            ));

            // host kernel -> device: an Event (device traffic)
            let event = Envelope {
                payload: Some(envelope::Payload::Event(Event {
                    event_id: "evt-1".to_string(),
                    event_type: "plugin.geo.updated".to_string(),
                    payload_json: b"{}".to_vec(),
                    retry_count: 0,
                    ..Default::default()
                })),
                ..Default::default()
            };
            let mut event_frame = plain_frame("device-1.geo", &event);
            event_frame.flags |= FLAG_MAC_PRESENT;
            let header = serialize_header(&event_frame);
            event_frame.mac = Some(compute_tag(&key, &header, &event_frame.payload));
            ws_write
                .send(WsMessage::binary(frame_to_bytes(&event_frame)))
                .await
                .unwrap();

            // host kernel -> device: a watchdog Ping (kernel traffic)
            let ping = Envelope {
                payload: Some(envelope::Payload::Ping(crate::proto::vynkor::Ping {
                    timestamp: 1,
                })),
                ..Default::default()
            };
            let mut ping_frame = plain_frame("client", &ping);
            ping_frame.flags |= FLAG_MAC_PRESENT;
            let header = serialize_header(&ping_frame);
            ping_frame.mac = Some(compute_tag(&key, &header, &ping_frame.payload));
            ws_write
                .send(WsMessage::binary(frame_to_bytes(&ping_frame)))
                .await
                .unwrap();

            // device -> host: a kernel reply frame addressed "client" must
            // arrive re-addressed "kernel", MAC'd
            let msg = tokio::time::timeout(Duration::from_secs(5), ws_read.next())
                .await
                .expect("outbound frame timeout")
                .unwrap()
                .unwrap();
            let bytes = match msg {
                WsMessage::Binary(b) => b,
                other => panic!("expected binary outbound, got {other:?}"),
            };
            let out_frame = parse_frame(&bytes).await.unwrap();
            assert_eq!(frame_target(&out_frame), "kernel");
            assert!(out_frame.flags & FLAG_MAC_PRESENT != 0);
            let tag = out_frame.mac.expect("outbound frame must be MAC'd");
            assert!(verify_tag(
                &key,
                &serialize_header(&out_frame),
                &out_frame.payload,
                &tag
            ));

            (ws_write, ws_read)
        });

        // event should arrive locally with target rewritten to the cap
        let msg = tokio::time::timeout(Duration::from_secs(5), router_rx.recv())
            .await
            .expect("inbound event timeout")
            .unwrap();
        assert_eq!(frame_target(&msg.frame), "geo");
        assert!(msg.frame.mac.is_none(), "host MAC must be stripped");
        // the event was the first verified host frame
        assert!(matches!(
            *handle.status().borrow(),
            BridgeStatus::Connected { .. }
        ));
        let env = Envelope::decode(msg.frame.payload.as_ref()).unwrap();
        assert!(matches!(env.payload, Some(envelope::Payload::Event(_))));

        // ping should arrive with target rewritten to the kernel
        let msg = tokio::time::timeout(Duration::from_secs(5), router_rx.recv())
            .await
            .expect("inbound ping timeout")
            .unwrap();
        assert_eq!(frame_target(&msg.frame), "kernel");

        // the local registry now resolves the device (and its caps) to the bridge
        let entry = registry.get("device-1").expect("bridge entry registered");
        assert_eq!(entry.plugin_id, "device-1");
        assert!(entry.manifest.actions.is_empty());
        assert!(
            registry.get_mux("device-1.geo").is_some(),
            "device cap must resolve to the mux device entry"
        );

        // push a kernel-reply frame through the bridge entry's write channel
        // (what the local ActionResponse arm does after resolving a pending)
        let reply = Envelope {
            payload: Some(envelope::Payload::EventPublishAck(
                crate::proto::vynkor::EventPublishAck {
                    event_id: "evt-x".to_string(),
                    status: 0,
                    error: String::new(),
                },
            )),
            ..Default::default()
        };
        entry
            .write_tx
            .send(out_frame(plain_frame("client", &reply)))
            .await
            .unwrap();

        // the host task already verified the relay (re-addressed "kernel",
        // MAC'd with the session key) — awaiting it confirms the shuttling
        let (ws_write, _ws_read) = host.await.unwrap();

        drop(ws_write);
        bridge_task.abort();
    }

    /// rcgen cert for "vynkor-host": (cert pem, tls acceptor)
    fn tls_acceptor() -> (String, tokio_rustls::TlsAcceptor) {
        let ck = rcgen::generate_simple_self_signed(vec!["vynkor-host".to_string()]).unwrap();
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let cfg = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![ck.cert.der().clone()],
                rustls::pki_types::PrivateKeyDer::try_from(ck.signing_key.serialize_der()).unwrap(),
            )
            .unwrap();
        (
            ck.cert.pem(),
            tokio_rustls::TlsAcceptor::from(Arc::new(cfg)),
        )
    }

    fn wss_bridge(port: u16, ca_pem: &str, dir: &tempfile::TempDir) -> Bridge {
        let ca = dir.path().join("host-cert.pem");
        std::fs::write(&ca, ca_pem).unwrap();
        let router_tx = draining_router();
        Bridge::new(
            BridgeConfig {
                host_url: format!("https://127.0.0.1:{port}"),
                token: Some("test-token".to_string()),
                secret: None,
                mirror: vec!["geo".to_string()],
                ca_cert_path: Some(ca),
                ..Default::default()
            },
            "device-1".to_string(),
            Arc::new(PluginRegistry::new()),
            router_tx,
            BridgeHandle::new(),
        )
    }

    #[tokio::test]
    // accept_hdr_async pins the large tungstenite::Error in the fake-host callback's Result
    #[allow(clippy::result_large_err)]
    async fn wss_bridge_registers_with_pinned_cert() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (pem, acceptor) = tls_acceptor();
        let dir = tempfile::tempdir().unwrap();
        let bridge = wss_bridge(port, &pem, &dir);
        let bridge_task = tokio::spawn(bridge.run());

        let (stream, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .expect("no connection")
            .unwrap();
        let tls = acceptor.accept(stream).await.expect("tls handshake");
        let mut ws = tokio_tungstenite::accept_hdr_async(
            tls,
            |_: &tokio_tungstenite::tungstenite::handshake::server::Request,
             mut resp: tokio_tungstenite::tungstenite::handshake::server::Response| {
                resp.headers_mut()
                    .insert("sec-websocket-protocol", HeaderValue::from_static("vynkor"));
                Ok(resp)
            },
        )
        .await
        .unwrap();
        let msg = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("register frame timeout")
            .unwrap()
            .unwrap();
        let bytes = match msg {
            WsMessage::Binary(b) => b,
            other => panic!("expected binary register, got {other:?}"),
        };
        let frame = parse_frame(&bytes).await.unwrap();
        let env = Envelope::decode(frame.payload.as_ref()).unwrap();
        let reg = match env.payload {
            Some(envelope::Payload::PluginRegister(r)) => r,
            other => panic!("expected PluginRegister, got {other:?}"),
        };
        assert_eq!(reg.plugin_id, "device-1");
        assert_eq!(reg.capabilities, vec!["geo"]);
        bridge_task.abort();
    }

    #[tokio::test]
    async fn wss_rejects_unpinned_cert() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (_served_pem, acceptor) = tls_acceptor();
        let (other_pem, _) = tls_acceptor();
        let dir = tempfile::tempdir().unwrap();
        let bridge = wss_bridge(port, &other_pem, &dir);
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            // client aborts the handshake; the error is expected here
            let _ = acceptor.accept(stream).await;
        });
        match bridge.one_cycle().await {
            Err(BridgeError::Tls(msg)) => {
                assert!(msg.contains("does not match the pinned"), "{msg}")
            }
            other => panic!("expected Tls error, got {other:?}"),
        }
    }

    #[test]
    fn classify_io_kinds() {
        use std::io::ErrorKind as K;
        let io = |k| BridgeError::Io(k, String::new());
        let table = [
            (io(K::ConnectionRefused), BridgeFailure::Unreachable),
            (io(K::HostUnreachable), BridgeFailure::NoRoute),
            (io(K::NetworkUnreachable), BridgeFailure::NoRoute),
            (io(K::TimedOut), BridgeFailure::Timeout),
            (BridgeError::Timeout, BridgeFailure::Timeout),
            (BridgeError::Http(401), BridgeFailure::Auth),
            (
                BridgeError::Register("bad token".into()),
                BridgeFailure::Auth,
            ),
            (BridgeError::Tls("x".into()), BridgeFailure::Tls),
            (BridgeError::Mac, BridgeFailure::Auth),
            (
                BridgeError::Rejected("frame MAC invalid".into()),
                BridgeFailure::Auth,
            ),
            (BridgeError::Disconnected, BridgeFailure::Protocol),
        ];
        for (err, want) in table {
            assert_eq!(classify(&err), want, "{err:?}");
        }
    }

    /// accept one ws client, read its register frame, ack it (no nonce) and
    /// answer the probe — the first host frame is what makes it Connected
    async fn accept_and_ack(listener: &TcpListener) -> WebSocketStream<TcpStream> {
        let mut ws = accept_and_ack_with(listener, Vec::new()).await;
        ws.next().await.unwrap().unwrap(); // probe
        let pong = Envelope {
            payload: Some(envelope::Payload::Pong(
                crate::proto::vynkor::Pong::default(),
            )),
            ..Default::default()
        };
        ws.send(WsMessage::binary(frame_to_bytes(&plain_frame(
            "client", &pong,
        ))))
        .await
        .unwrap();
        ws
    }

    async fn accept_and_ack_with(
        listener: &TcpListener,
        session_nonce: Vec<u8>,
    ) -> WebSocketStream<TcpStream> {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_hdr_async(
            stream,
            #[allow(clippy::result_large_err)]
            |_: &tokio_tungstenite::tungstenite::handshake::server::Request,
             mut resp: tokio_tungstenite::tungstenite::handshake::server::Response| {
                resp.headers_mut()
                    .insert("sec-websocket-protocol", HeaderValue::from_static("vynkor"));
                Ok(resp)
            },
        )
        .await
        .unwrap();
        ws.next().await.unwrap().unwrap(); // register
        let ack = Envelope {
            payload: Some(envelope::Payload::PluginRegisterAck(PluginRegisterAck {
                accepted: true,
                session_nonce,
                ..Default::default()
            })),
            ..Default::default()
        };
        ws.send(WsMessage::binary(frame_to_bytes(&plain_frame(
            "client", &ack,
        ))))
        .await
        .unwrap();
        ws
    }

    fn secret_bridge(host_url: String, secret: &str, handle: BridgeHandle) -> Bridge {
        let router_tx = draining_router();
        Bridge::new(
            BridgeConfig {
                host_url,
                token: Some("test-token".to_string()),
                secret: Some(secret.to_string()),
                mirror: vec!["geo".to_string()],
                ..Default::default()
            },
            "device-1".to_string(),
            Arc::new(PluginRegistry::new()),
            router_tx,
            handle,
        )
    }

    #[tokio::test]
    async fn host_mac_refusal_is_auth_and_never_connected() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = BridgeHandle::new();
        let bridge = secret_bridge(format!("http://{addr}"), "wrong-secret", handle.clone());
        // what the real gateway does when the client's tag fails
        let host = tokio::spawn(async move {
            let mut ws = accept_and_ack_with(&listener, b"nonce-aaaaaaaaaa".to_vec()).await;
            ws.next().await.unwrap().unwrap(); // probe, tagged with the wrong key
            ws.send(WsMessage::Close(Some(CloseFrame {
                code: CLOSE_MAC_INVALID.into(),
                reason: "frame MAC invalid".into(),
            })))
            .await
            .unwrap();
            ws
        });
        let err = tokio::time::timeout(Duration::from_secs(5), bridge.one_cycle())
            .await
            .expect("cycle did not end");
        assert!(matches!(err, Err(BridgeError::Rejected(_))), "{err:?}");
        assert_eq!(classify(&err.unwrap_err()), BridgeFailure::Auth);
        assert!(
            !matches!(*handle.status().borrow(), BridgeStatus::Connected { .. }),
            "a refused secret must never read as Connected"
        );
        host.abort();
    }

    #[tokio::test]
    async fn host_frame_under_another_secret_is_auth() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = BridgeHandle::new();
        let bridge = secret_bridge(format!("http://{addr}"), "client-secret", handle.clone());
        let host = tokio::spawn(async move {
            let nonce = b"nonce-aaaaaaaaaa".to_vec();
            let mut ws = accept_and_ack_with(&listener, nonce.clone()).await;
            ws.next().await.unwrap().unwrap(); // probe
            let key = derive_session_key(b"host-secret", &nonce, "device-1");
            let pong = Envelope {
                payload: Some(envelope::Payload::Pong(
                    crate::proto::vynkor::Pong::default(),
                )),
                ..Default::default()
            };
            let mut f = plain_frame("client", &pong);
            f.flags |= FLAG_MAC_PRESENT;
            f.mac = Some(compute_tag(&key, &serialize_header(&f), &f.payload));
            ws.send(WsMessage::binary(frame_to_bytes(&f)))
                .await
                .unwrap();
            ws
        });
        let err = tokio::time::timeout(Duration::from_secs(5), bridge.one_cycle())
            .await
            .expect("cycle did not end");
        assert!(matches!(err, Err(BridgeError::Mac)), "{err:?}");
        assert!(!matches!(
            *handle.status().borrow(),
            BridgeStatus::Connected { .. }
        ));
        host.abort();
    }

    fn test_bridge(host_url: String, keepalive_secs: u64, status: BridgeHandle) -> Bridge {
        let router_tx = draining_router();
        Bridge::new(
            BridgeConfig {
                host_url,
                mirror: vec!["geo".to_string()],
                keepalive_secs,
                ..Default::default()
            },
            "device-1".to_string(),
            Arc::new(PluginRegistry::new()),
            router_tx,
            status,
        )
    }

    #[tokio::test]
    async fn status_goes_connecting_then_connected() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, mut rx) = tokio::sync::watch::channel(BridgeStatus::Disabled);
        let bridge = test_bridge(format!("http://{addr}"), 15, BridgeHandle::with_status(tx));
        let task = tokio::spawn(bridge.run());
        let host = tokio::spawn(async move {
            let ws = accept_and_ack(&listener).await;
            std::future::pending::<()>().await;
            drop(ws);
        });
        let t = Duration::from_secs(5);
        let connecting = BridgeStatus::Connecting {
            transport: TransportKind::Direct,
        };
        tokio::time::timeout(t, rx.wait_for(|s| *s == connecting))
            .await
            .expect("no Connecting")
            .unwrap();
        let connected = BridgeStatus::Connected {
            transport: TransportKind::Direct,
        };
        tokio::time::timeout(t, rx.wait_for(|s| *s == connected))
            .await
            .expect("no Connected")
            .unwrap();
        task.abort();
        host.abort();
    }

    #[tokio::test]
    async fn refused_port_reports_unreachable_with_retry() {
        let port = {
            let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
            l.local_addr().unwrap().port()
        };
        let (tx, mut rx) = tokio::sync::watch::channel(BridgeStatus::Disabled);
        let bridge = test_bridge(
            format!("http://127.0.0.1:{port}"),
            15,
            BridgeHandle::with_status(tx),
        );
        let task = tokio::spawn(bridge.run());
        let st = tokio::time::timeout(
            Duration::from_secs(5),
            rx.wait_for(|s| matches!(s, BridgeStatus::Failed { .. })),
        )
        .await
        .expect("no Failed status")
        .unwrap()
        .clone();
        match st {
            BridgeStatus::Failed { kind, retry_in, .. } => {
                assert_eq!(kind, BridgeFailure::Unreachable);
                assert_eq!(retry_in, Duration::from_secs(1));
            }
            other => panic!("{other:?}"),
        }
        task.abort();
    }
    #[tokio::test]
    async fn silent_host_times_out() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, mut rx) = tokio::sync::watch::channel(BridgeStatus::Disabled);
        let bridge = test_bridge(format!("http://{addr}"), 1, BridgeHandle::with_status(tx));
        let task = tokio::spawn(bridge.run());
        // host acks, then never polls its socket again: no pong, tcp stays open
        let host = tokio::spawn(async move {
            let ws = accept_and_ack(&listener).await;
            std::future::pending::<()>().await;
            drop(ws);
        });
        let st = tokio::time::timeout(
            Duration::from_secs(5),
            rx.wait_for(|s| matches!(s, BridgeStatus::Failed { .. })),
        )
        .await
        .expect("silent host was not detected within 5s")
        .unwrap()
        .clone();
        assert!(
            matches!(
                st,
                BridgeStatus::Failed {
                    kind: BridgeFailure::Timeout,
                    ..
                }
            ),
            "{st:?}"
        );
        task.abort();
        host.abort();
    }
    fn transports_bridge(transports: Vec<TransportConfig>, handle: BridgeHandle) -> Bridge {
        let router_tx = draining_router();
        Bridge::new(
            BridgeConfig {
                transports,
                mirror: vec!["geo".to_string()],
                ..Default::default()
            },
            "device-1".to_string(),
            Arc::new(PluginRegistry::new()),
            router_tx,
            handle,
        )
    }

    #[tokio::test]
    async fn relay_is_skipped_then_direct_connects() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, mut rx) = tokio::sync::watch::channel(BridgeStatus::Disabled);
        let bridge = transports_bridge(
            vec![
                TransportConfig::Relay {
                    url: "wss://127.0.0.1:1".into(),
                    key: None,
                },
                TransportConfig::Direct {
                    url: format!("http://{addr}"),
                    ca_cert_path: None,
                },
            ],
            BridgeHandle::with_status(tx),
        );
        let task = tokio::spawn(bridge.run());
        let host = tokio::spawn(async move {
            let ws = accept_and_ack(&listener).await;
            std::future::pending::<()>().await;
            drop(ws);
        });
        let connected = BridgeStatus::Connected {
            transport: TransportKind::Direct,
        };
        tokio::time::timeout(Duration::from_secs(5), rx.wait_for(|s| *s == connected))
            .await
            .expect("direct never connected after relay was skipped")
            .unwrap();
        task.abort();
        host.abort();
    }

    #[tokio::test]
    async fn only_relay_reports_unsupported() {
        let (tx, mut rx) = tokio::sync::watch::channel(BridgeStatus::Disabled);
        let bridge = transports_bridge(
            vec![TransportConfig::Relay {
                url: "wss://127.0.0.1:1".into(),
                key: None,
            }],
            BridgeHandle::with_status(tx),
        );
        let task = tokio::spawn(bridge.run());
        let t = Duration::from_secs(5);
        let failed = |secs| {
            move |s: &BridgeStatus| {
                matches!(s, BridgeStatus::Failed { kind: BridgeFailure::Unsupported, retry_in, .. }
                    if *retry_in == Duration::from_secs(secs))
            }
        };
        tokio::time::timeout(t, rx.wait_for(failed(1)))
            .await
            .expect("no Unsupported failure")
            .unwrap();
        // the loop keeps retrying: status is published again, with doubled backoff
        tokio::time::timeout(t, rx.wait_for(failed(2)))
            .await
            .expect("loop did not retry")
            .unwrap();
        task.abort();
    }

    #[tokio::test]
    async fn retry_now_cuts_the_backoff_short() {
        let (tx, mut rx) = tokio::sync::watch::channel(BridgeStatus::Disabled);
        let handle = BridgeHandle::with_status(tx);
        let bridge = transports_bridge(
            vec![TransportConfig::Relay {
                url: "wss://127.0.0.1:1".into(),
                key: None,
            }],
            handle.clone(),
        );
        let task = tokio::spawn(bridge.run());
        let failed = |secs| {
            move |s: &BridgeStatus| {
                matches!(s, BridgeStatus::Failed { retry_in, .. }
                    if *retry_in == Duration::from_secs(secs))
            }
        };
        let t = Duration::from_secs(10);
        tokio::time::timeout(t, rx.wait_for(failed(4)))
            .await
            .expect("backoff never reached 4s")
            .unwrap();
        // without the nudge the next attempt is 4s away; with it, immediate,
        // and the backoff starts over
        handle.retry_now();
        tokio::time::timeout(Duration::from_millis(1500), rx.wait_for(failed(1)))
            .await
            .expect("retry_now did not retry promptly")
            .unwrap();
        task.abort();
    }
}
