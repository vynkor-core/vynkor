use crate::plugins::registry::PendingAction;
use crate::plugins::registry::{ActionLookup, PluginRegistry};
use crate::proto::vynkor::ActionStreamAbort;
use crate::proto::vynkor::{envelope, Envelope};
use crate::proto::vynkor::{ActionStatus, DeviceState};
use metrics::counter;
use prost::Message;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;
use tracing::{debug, warn};

use crate::ipc::connection::{out_frame, Outbound};
use crate::ipc::framing::build_frame;
use crate::ipc::framing::Frame;

pub(crate) static MSG_SEQ: AtomicU64 = AtomicU64::new(0);
pub(crate) static ACTION_CORRELATION_SEQ: AtomicU64 = AtomicU64::new(0);
pub(crate) static EVENT_PUBLISH_SEQ: AtomicU64 = AtomicU64::new(0);

/// ma-08: process-wide and never reset in prod — tests that depend on
/// sequence ordering across runs call this in their setup
#[cfg(test)]
pub(crate) fn reset_for_test() {
    MSG_SEQ.store(0, Ordering::Relaxed);
    ACTION_CORRELATION_SEQ.store(0, Ordering::Relaxed);
    EVENT_PUBLISH_SEQ.store(0, Ordering::Relaxed);
}

/// D-10: process-unique trace id for kernel-stamped envelopes. Shared by
/// `build_outbound` and the event bus so the two stamping sites can never
/// collide on the same `k-{ts}-{seq}` value.
pub(crate) fn kernel_message_id() -> String {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let seq = MSG_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("k-{ts}-{seq}")
}

/// D-10: best-effort read of the envelope's `message_id` for the trace logs.
/// Observability only — never gates or alters routing (zero-parse preserved);
/// payloads that aren't envelopes (e.g. `FLAG_RAW_BINARY` audio chunks) simply
/// log an empty id.
pub(crate) fn envelope_message_id(frame: &Frame) -> String {
    if !tracing::enabled!(tracing::Level::DEBUG) {
        return String::new();
    }
    Envelope::decode(frame.payload.as_ref())
        .map(|env| env.message_id)
        .unwrap_or_default()
}

/// Throttled connections drop further messages without a reply to cap
/// amplification (VULN-007). Provider replies must be exempt or a burst of
/// preceding errors (e.g. many `tts_speak` audio chunk forwards denied by
/// `ipc_targets`) would stall the caller: the final `ActionResponse` would
/// be silently dropped, exactly the supervised-stall observed for sherpa
/// TTS. `Pong` is also exempt or the watchdog would SIGKILL a throttled
/// plugin that is otherwise healthy.
pub(crate) fn is_throttle_exempt(frame: &Frame) -> bool {
    let Ok(env) = Envelope::decode(frame.payload.as_ref()) else {
        return false;
    };
    matches!(
        env.payload,
        Some(envelope::Payload::ActionResponse(_))
            | Some(envelope::Payload::ActionResponseChunk(_))
            | Some(envelope::Payload::ActionRequestChunk(_))
            | Some(envelope::Payload::SessionClose(_))
            | Some(envelope::Payload::Pong(_))
    )
}

/// Builds the outbound wire frame for `env`, or `None` if encoding
/// failed — mirrors the original `send_envelope`'s silent early-return
/// on an encode error (unchanged behavior, just factored out so both
/// send paths share it).
pub(crate) fn build_outbound(mut env: Envelope) -> Option<Outbound> {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    // D-10: a caller that already set `message_id` (a trace id preserved
    // from an inbound envelope) keeps it; only stamp a fresh id when
    // there isn't one — otherwise the kernel hop breaks the trace.
    if env.message_id.is_empty() {
        env.message_id = kernel_message_id();
    }
    env.timestamp = ts;
    env.sender_id = "kernel".to_string();
    debug!(
        message_id = %env.message_id,
        sender_id = %env.sender_id,
        target = "client",
        hop = 1,
        "kernel message dispatched"
    );

    let mut payload = Vec::new();
    if env.encode(&mut payload).is_err() {
        return None;
    }
    Some(out_frame(build_frame("client", 0, payload)))
}

/// Kernel→connection envelope send. Non-blocking (PERF-1/T-03): the
/// router task is shared by every connection, so awaiting one peer's
/// full write channel stalls all IPC. A full channel drops the reply
/// (counted); a closed channel means the connection is already gone.
/// Stream forwards that must react to a drop use [`try_send_envelope`].
pub(crate) fn send_envelope(tx: &mpsc::Sender<Outbound>, env: Envelope) {
    if let Some(out) = build_outbound(env) {
        match tx.try_send(out) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                warn!("kernel reply dropped: peer write channel full");
                counter!("kernel_replies_dropped_total").increment(1);
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                debug!("kernel reply dropped: peer write channel closed");
            }
        }
    }
}

/// Non-blocking counterpart of `send_envelope` that reports whether the
/// frame was enqueued, for forwarding to a *different* connection's
/// channel (R6-02 stream chunks); callers are responsible for reacting
/// to a drop (R6-02: abort the whole stream — see `abort_stream`).
pub(crate) fn try_send_envelope(tx: &mpsc::Sender<Outbound>, env: Envelope) -> bool {
    match build_outbound(env) {
        Some(out) => tx.try_send(out).is_ok(),
        None => false,
    }
}

pub(crate) fn send_error(
    tx: &mpsc::Sender<Outbound>,
    code: crate::proto::vynkor::ErrorCode,
    message: &str,
) {
    let env = Envelope {
        payload: Some(envelope::Payload::Error(
            crate::proto::vynkor::ErrorMessage {
                code: code as i32,
                message: message.to_string(),
                details: String::new(),
            },
        )),
        ..Default::default()
    };
    send_envelope(tx, env);
}

// stable wire message, not the Debug variant name — plugins must not see
// kernel-internal enum names; full detail stays in operator logs
pub(crate) fn action_status_message(status: ActionStatus) -> &'static str {
    match status {
        ActionStatus::ActionNotFound => "action not found",
        ActionStatus::ActionPermissionDeny => "permission denied",
        ActionStatus::ActionTimeout => "action timed out",
        ActionStatus::ActionQuotaExceeded => "quota exceeded",
        ActionStatus::ActionStreamBackpressure => "stream backpressure",
        ActionStatus::ActionError => "action failed",
        ActionStatus::ActionOk | ActionStatus::ActionUnknown => "unknown action status",
    }
}

/// CD-06: outcome of checking a plugin's declared `protocol_version`.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ProtocolCheck {
    Supported,
    /// same major, minor newer than this kernel knows — accepted (see router)
    NewerMinor,
    /// wire-visible reject reason, names the supported range
    Rejected(String),
}

/// `major.minor[.patch]`, plain decimal components only (no sign, no
/// whitespace — `u32::from_str` alone would take "+7"). Patch is validated
/// but ignored: patch bumps never change the wire.
pub(crate) fn parse_protocol_version(v: &str) -> Option<(u32, u32)> {
    fn component(s: &str) -> Option<u32> {
        if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        s.parse().ok()
    }
    let mut parts = v.split('.');
    let major = component(parts.next()?)?;
    let minor = component(parts.next()?)?;
    if let Some(patch) = parts.next() {
        component(patch)?;
    }
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor))
}

/// CD-06: supported = [MIN_SUPPORTED_PROTOCOL_VERSION, PROTOCOL_VERSION],
/// compared numerically (1.10 > 1.9). Caller handles the empty/legacy case.
pub(crate) fn check_protocol_version(v: &str) -> ProtocolCheck {
    let min_s = super::MIN_SUPPORTED_PROTOCOL_VERSION;
    let max_s = vynkor_wire::PROTOCOL_VERSION;
    // both are compile-time constants, pinned by a unit test below
    let (Some(min), Some(max)) = (parse_protocol_version(min_s), parse_protocol_version(max_s))
    else {
        return ProtocolCheck::Rejected(format!("kernel protocol range {min_s}–{max_s} invalid"));
    };
    let Some(got) = parse_protocol_version(v) else {
        return ProtocolCheck::Rejected(format!(
            "malformed protocol_version {v:?}; kernel supports {min_s}–{max_s}"
        ));
    };
    if got < min || got.0 != max.0 {
        return ProtocolCheck::Rejected(format!(
            "protocol {v} unsupported; kernel supports {min_s}–{max_s}"
        ));
    }
    if got > max {
        ProtocolCheck::NewerMinor
    } else {
        ProtocolCheck::Supported
    }
}

/// CD-07: honest reason for an ACTION_NOT_FOUND whose action carries a
/// known device's `{device_id}.` prefix — the same naming `register_device`
/// mints and `get_mux` already routes on. Reads only the kernel's own
/// device lifecycle record; the capability suffix is never interpreted
pub(crate) fn offline_device_reason(registry: &PluginRegistry, action: &str) -> Option<String> {
    let (device_id, _) = action.split_once('.')?;
    let state = registry.get_device(device_id)?.state;
    match DeviceState::try_from(state) {
        Ok(DeviceState::Offline) => Some(format!("device {device_id} offline")),
        Ok(DeviceState::Revoked) => Some(format!("device {device_id} revoked")),
        _ => None,
    }
}

/// FND-01: honest reason for an ACTION_NOT_FOUND when the caller's
/// `target_plugin` or the operator's configured provider does not serve the
/// action right now — otherwise it reads as "not installed" while another
/// plugin declares it.
pub(crate) fn chosen_provider_reason(
    registry: &PluginRegistry,
    action: &str,
    target: &str,
) -> Option<String> {
    if !target.is_empty() {
        return Some(format!(
            "target plugin {target} is not running or does not declare {action}"
        ));
    }
    registry.preferred_provider(action).map(|p| {
        format!(
            "{action} is configured to be served by {p} (providers:/action_providers:), \
             which is not running or does not declare it"
        )
    })
}

/// honest reason for an ACTION_NOT_FOUND caused by two or more providers
/// declaring the same action — otherwise the caller sees "action not found"
/// for an action that is very much installed. Ids sorted so the text does
/// not depend on registration order
pub(crate) fn ambiguous_action_reason(registry: &PluginRegistry, action: &str) -> Option<String> {
    match registry.find_action_provider(action) {
        ActionLookup::Ambiguous(mut providers) => {
            providers.sort();
            Some(format!(
                "action {action} is ambiguous: declared by {}",
                providers.join(", ")
            ))
        }
        _ => None,
    }
}

/// CD-07: fail every action still waiting on `provider_id` now that it's
/// gone, instead of leaving requesters to the timeout sweep. Unaccepted
/// requests get their one expected `ActionResponse`; accepted streaming
/// sessions already had theirs, so they only get `ActionStreamAbort`
/// (same split as `notify_forced_termination`). Non-blocking sends
pub(crate) fn fail_pending_for_provider(registry: &PluginRegistry, provider_id: &str) {
    let reason = format!("provider {provider_id} disconnected");
    for (internal_id, pending) in registry.take_pending_actions_for_provider(provider_id) {
        debug!(action_id = %internal_id, provider_id, "failing in-flight action: provider gone");
        counter!("action_provider_gone_total").increment(1);
        let payload = if pending.session_accepted {
            envelope::Payload::ActionStreamAbort(ActionStreamAbort {
                action_id: pending.original_action_id,
                reason: reason.clone(),
            })
        } else {
            envelope::Payload::ActionResponse(crate::proto::vynkor::ActionResponse {
                action_id: pending.original_action_id,
                status: ActionStatus::ActionError as i32,
                data_json: vec![],
                error: reason.clone(),
            })
        };
        let env = Envelope {
            payload: Some(payload),
            ..Default::default()
        };
        send_envelope(&pending.requester_write_tx, env);
    }
}

pub(crate) fn send_register_reject(tx: &mpsc::Sender<Outbound>, reason: &str) {
    let ack = crate::proto::vynkor::PluginRegisterAck {
        accepted: false,
        reject_reason: reason.to_string(),
        granted_permissions: vec![],
        session_nonce: Vec::new(),
    };
    let env = Envelope {
        payload: Some(envelope::Payload::PluginRegisterAck(ack)),
        ..Default::default()
    };
    send_envelope(tx, env);
}

/// R6-02/R6-04: abort an in-flight stream — remove its pending-action
/// slot and notify both sides. Called whenever `try_send_envelope` fails
/// while forwarding a stream chunk in either direction, so a full/closed
/// channel never means a silently dropped (and therefore corrupting)
/// chunk — the whole stream dies instead, loudly, on both ends.
pub(crate) async fn abort_stream(registry: &PluginRegistry, internal_id: &str, reason: &str) {
    let Some(pending) = registry.take_pending_action(internal_id) else {
        return;
    };
    notify_forced_termination(registry, internal_id, pending, reason).await;
}

/// Shared by `abort_stream` (backpressure/disconnect, R6-02) and the
/// idle-timeout sweep (R6-04). Sends `ActionStreamAbort` to both sides.
///
/// R6-04: `pending.session_accepted` decides whether the requester also
/// gets a terminal `ActionResponse{ACTION_STREAM_BACKPRESSURE}`. Before
/// acceptance the requester is still awaiting its *first* (and only
/// expected) `ActionResponse`, so one must be synthesized here — this is
/// unchanged R6-02 behavior. Once a session is accepted, the requester
/// already received the real accepting `ActionResponse{OK}`; sending a
/// second `ActionResponse` for the same `action_id` would be a
/// surprising duplicate the requester never expects, so only
/// `ActionStreamAbort` is sent. The idle-timeout sweep only ever finds
/// accepted sessions (see `sweep_idle_sessions`), so this branch is
/// always taken for that caller — no special-casing needed there.
///
/// Both notification sends are non-blocking (`try_send_envelope`): this
/// is invoked from the shared router loop, which must never block on
/// any single connection's channel (see the non-blocking-in-shared-loop
/// invariant at `forward()`). Best-effort delivery is acceptable: there
/// is no further fallback if even the abort notice can't be sent.
pub(crate) async fn notify_forced_termination(
    registry: &PluginRegistry,
    internal_id: &str,
    pending: PendingAction,
    reason: &str,
) {
    counter!("action_stream_aborted_total", "reason" => reason.to_string()).increment(1);

    let abort_to_requester = Envelope {
        payload: Some(envelope::Payload::ActionStreamAbort(ActionStreamAbort {
            action_id: pending.original_action_id.clone(),
            reason: reason.to_string(),
        })),
        ..Default::default()
    };
    let _ = try_send_envelope(&pending.requester_write_tx, abort_to_requester);

    if !pending.session_accepted {
        let terminal_response = Envelope {
            payload: Some(envelope::Payload::ActionResponse(
                crate::proto::vynkor::ActionResponse {
                    action_id: pending.original_action_id,
                    status: ActionStatus::ActionStreamBackpressure as i32,
                    data_json: vec![],
                    error: reason.to_string(),
                },
            )),
            ..Default::default()
        };
        let _ = try_send_envelope(&pending.requester_write_tx, terminal_response);
    }

    if let Some(provider_entry) = registry.get(&pending.provider_id) {
        let abort_to_provider = Envelope {
            payload: Some(envelope::Payload::ActionStreamAbort(ActionStreamAbort {
                action_id: internal_id.to_string(),
                reason: reason.to_string(),
            })),
            ..Default::default()
        };
        // Best-effort — if the provider's channel is also the one that's
        // full, it'll simply never see this notice and will discover the
        // stream is dead the next time it tries to send a chunk.
        let _ = try_send_envelope(&provider_entry.write_tx, abort_to_provider);
    }
}

/// D-06: identity of an ActionRequest arriving over a device connection.
/// The device names the local plugin behind the call in caller_plugin_id;
/// the kernel scopes it under the authenticated device id, so a device can
/// only ever claim its own plugins — `laptop` can say `daemon`, never
/// `phone.daemon` or a host plugin.
pub(crate) struct DeviceCaller {
    /// what providers see as caller_plugin_id: `<device>.<plugin>`, or the
    /// bare device id when it called as itself
    pub(crate) scoped: String,
    plugin: Option<String>,
}

impl DeviceCaller {
    pub(crate) fn new(device_id: &str, claimed: &str) -> Self {
        // a garbage claim (dots, uppercase, oversized) or the device's own
        // id downgrades to an unnamed call instead of failing it
        if is_plugin_slug(claimed) && claimed != device_id {
            DeviceCaller {
                scoped: format!("{device_id}.{claimed}"),
                plugin: Some(claimed.to_string()),
            }
        } else {
            DeviceCaller {
                scoped: device_id.to_string(),
                plugin: None,
            }
        }
    }

    /// `device_callers` policy: listed devices admit the named plugins,
    /// `"*"` admits everything incl. unnamed calls, unlisted devices nothing
    pub(crate) fn allowed_by(
        &self,
        device_id: &str,
        rules: &std::collections::HashMap<String, Vec<String>>,
    ) -> bool {
        rules.get(device_id).is_some_and(|names| {
            names
                .iter()
                .any(|n| n == "*" || self.plugin.as_deref() == Some(n.as_str()))
        })
    }
}

fn is_plugin_slug(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The id is only ever logged at debug; decoding every frame for it while
    /// debug is off is work nobody sees.
    #[test]
    fn message_id_is_decoded_only_when_debug_logging_is_on() {
        let env = Envelope {
            message_id: "m-1".to_string(),
            ..Default::default()
        };
        let frame = crate::ipc::framing::build_frame("kernel", 0, env.encode_to_vec());
        let at = |level: tracing::Level| {
            let sub = tracing_subscriber::fmt()
                .with_max_level(level)
                .with_writer(std::io::sink)
                .finish();
            tracing::subscriber::with_default(sub, || envelope_message_id(&frame))
        };
        assert_eq!(at(tracing::Level::DEBUG), "m-1");
        assert_eq!(at(tracing::Level::INFO), "");
    }

    #[test]
    fn device_caller_scopes_claims_under_the_device() {
        assert_eq!(
            DeviceCaller::new("laptop", "daemon").scoped,
            "laptop.daemon"
        );
        // no claim, the device's own id, or a claim trying to escape the
        // prefix all collapse to the bare device
        for claim in [
            "",
            "laptop",
            "phone.daemon",
            "Daemon",
            "../x",
            &"a".repeat(65),
        ] {
            let c = DeviceCaller::new("laptop", claim);
            assert_eq!(c.scoped, "laptop", "claim {claim:?}");
        }
    }

    #[test]
    fn device_caller_policy_is_default_deny() {
        let rules: std::collections::HashMap<String, Vec<String>> = [
            ("laptop".to_string(), vec!["daemon".to_string()]),
            ("phone".to_string(), vec!["*".to_string()]),
        ]
        .into();
        assert!(DeviceCaller::new("laptop", "daemon").allowed_by("laptop", &rules));
        assert!(!DeviceCaller::new("laptop", "clipboard").allowed_by("laptop", &rules));
        assert!(!DeviceCaller::new("laptop", "").allowed_by("laptop", &rules));
        assert!(DeviceCaller::new("phone", "").allowed_by("phone", &rules));
        assert!(DeviceCaller::new("phone", "anything").allowed_by("phone", &rules));
        assert!(!DeviceCaller::new("tv", "daemon").allowed_by("tv", &rules));
    }

    #[test]
    fn kernel_protocol_range_constants_parse() {
        let min = parse_protocol_version(crate::ipc::protocol::MIN_SUPPORTED_PROTOCOL_VERSION);
        let max = parse_protocol_version(vynkor_wire::PROTOCOL_VERSION);
        assert!(min.is_some() && max.is_some());
        assert!(min <= max, "min supported must not exceed wire version");
        assert_eq!(parse_protocol_version("1.10.3"), Some((1, 10)));
        assert_eq!(parse_protocol_version("1.+7"), None);
    }

    #[test]
    fn reset_for_test_zeroes_all_sequence_atomics() {
        // drive all three past zero first
        let _ = kernel_message_id();
        let _ = ACTION_CORRELATION_SEQ.fetch_add(1, Ordering::Relaxed);
        let _ = EVENT_PUBLISH_SEQ.fetch_add(1, Ordering::Relaxed);
        assert_ne!(MSG_SEQ.load(Ordering::Relaxed), 0);

        reset_for_test();

        // tight window: a concurrent lib-test bump between store and load is
        // theoretically possible but the counters only move per envelope
        assert_eq!(MSG_SEQ.load(Ordering::Relaxed), 0);
        assert_eq!(ACTION_CORRELATION_SEQ.load(Ordering::Relaxed), 0);
        assert_eq!(EVENT_PUBLISH_SEQ.load(Ordering::Relaxed), 0);
    }
}
