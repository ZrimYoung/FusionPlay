use aes::Aes128;
use aes::cipher::{BlockModeDecrypt, BlockModeEncrypt, KeyIvInit, block_padding::NoPadding};
use anyhow::{Context, Result, bail};
use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD},
};
use cbc::{Decryptor, Encryptor};
use hmac::{Hmac, Mac};
use md5::{Digest, Md5};
use rand::RngCore;
use serde_json::{Value, json};
use sha2::Sha256;
use std::collections::HashMap;
use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::MiPlayDeviceType;
use crate::media::{EventEmitter, PlaybackGate, StreamKeys, spawn_rtsp_receiver};

mod track_metadata;
use track_metadata::TrackMetadata;

const CONTROL_PORT: u16 = 8899;
const PROTOCOL_VERSION: &str = "2.1.5071614";

const GET_VERSION: u8 = 0x36;
const GET_VERSION_ACK: u8 = 0x37;
const DEVICE_ID: u8 = 0x28;
const AUTH_ACK: u8 = 0x29;
const SAFETY_INFO: u8 = 0x00;
const SAFETY_INFO_ACK: u8 = 0x01;
const SAFETY_AUTH: u8 = 0x02;
const SAFETY_AUTH_ACK: u8 = 0x03;
const GET_DEVICE_INFO: u8 = 0x1e;
const GET_DEVICE_INFO_ACK: u8 = 0x1f;
const SET_DEVICE_INFO: u8 = 0x58;
const SET_DEVICE_INFO_ACK: u8 = 0x59;
const GET_MIRROR_MODE: u8 = 0x34;
const GET_MIRROR_MODE_ACK: u8 = 0x35;
const SET_MIRROR_KEY: u8 = 0x6c;
const SET_MIRROR_KEY_ACK: u8 = 0x6d;
const OPEN: u8 = 0x00;
const OPEN_ACK: u8 = 0x01;
const PAUSE: u8 = 0x04;
const PAUSE_ACK: u8 = 0x05;
const RESUME: u8 = 0x06;
const RESUME_ACK: u8 = 0x07;
const SET_VOLUME: u8 = 0x0c;
const SET_VOLUME_ACK: u8 = 0x0d;
const GET_VOLUME: u8 = 0x0e;
const GET_VOLUME_ACK: u8 = 0x0f;
const SET_MEDIA_INFO: u8 = 0x12;
const SET_MEDIA_INFO_ACK: u8 = 0x13;
const GET_MEDIA_INFO: u8 = 0x14;
const HEART_BEAT: u8 = 0x1a;
const HEART_BEAT_ACK: u8 = 0x1b;
const GET_STATE: u8 = 0x1c;
const GET_STATE_ACK: u8 = 0x1d;
const NOTIFY: u8 = 0x22;
const SET_PLAY_SOURCE: u8 = 0x40;
const SET_PLAY_SOURCE_ACK: u8 = 0x41;
const PAUSE_MEDIA_PLAYER_ACK: u8 = 0x45;
const RESUME_MEDIA_PLAYER_ACK: u8 = 0x47;
const SEEK_MEDIA_PLAYER_ACK: u8 = 0x49;
const PREVIOUS_MEDIA_PLAYER_ACK: u8 = 0x4b;
const NEXT_MEDIA_PLAYER_ACK: u8 = 0x4d;
const SET_POSITION: u8 = 0x56;
const SET_POSITION_ACK: u8 = 0x57;
const SET_MEDIA_STATE: u8 = 0x5e;
const SET_MEDIA_STATE_ACK: u8 = 0x5f;
const MOBILE_AUDIO_STREAMING_MODE_ACK: [u8; 5] = [0, 0, 0, 0, 1];
// MiPCAudio uses one monotonically increasing sequence space for unsolicited
// receiver-originated frames. Captured HyperOS sessions start with
// mode/mediaInfoEx/state at 5..7. FusionPlay publishes media notifications and
// receiver controls from 8 onward. Reusing a fixed sequence makes later
// pause/previous/next/seek frames look like duplicates and they are silently
// discarded by CmdSource.
const FIRST_ENCRYPTED_NOTIFICATION_SEQUENCE: u32 = 8;
// A phone may report the seek result after command confirmation has timed out.
// Keep a bounded, one-shot attribution window without extending confirmation.
const SEEK_JUMP_GUARD_WINDOW: Duration = Duration::from_secs(10);
const MAX_RECENT_SEEK_JUMPS: usize = 16;
const NAVIGATION_PRIOR_POSITION_MS: u64 = 5_000;
const NAVIGATION_START_POSITION_MS: u64 = 1_500;
// A companion may finish sending metadata just before OPEN on another socket.
// Bound how long an inactive source can leave a pending projection behind.
const PENDING_METADATA_WINDOW: Duration = Duration::from_secs(15);

// Xiaomi encodes the standalone-player command family in the high byte of
// the 16-bit command id. Keeping the namespace separate is important: for
// example 0x0416 is not the ordinary low-byte command 0x16.
const ALONE_MEDIA_PLAYER_NAMESPACE: u8 = 0x04;
const ALONE_MEDIA_PLAYER_SET_STATE: u8 = 0x14;
const ALONE_MEDIA_PLAYER_SET_STATE_ACK: u8 = 0x15;
const ALONE_MEDIA_PLAYER_GET_STATE: u8 = 0x16;
const ALONE_MEDIA_PLAYER_GET_STATE_ACK: u8 = 0x17;
const ALONE_MEDIA_PLAYER_SET_MEDIA_INFO: u8 = 0x18;
const ALONE_MEDIA_PLAYER_SET_MEDIA_INFO_ACK: u8 = 0x19;

#[derive(Clone, Copy, Debug)]
pub enum MediaAction {
    Toggle,
    Pause,
    Resume,
    Previous,
    Next,
    Seek(u64),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MediaControlOutcome {
    pub dispatched: bool,
    pub confirmed: bool,
}

/// Observable stages of the HyperConnect-compatible receiver path.
///
/// A transport connection and the legacy SafetyAuth exchange are deliberately
/// not treated as a playable route.  Xiaomi's public HyperOS architecture puts
/// device trust and capability negotiation between discovery and the media
/// session, so callers must wait for `MediaSessionEstablished` before exposing
/// playback controls.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InterconnectStage {
    TransportConnected,
    SecureChannelEstablished,
    IdentityExchanged,
    CapabilitiesExchanged,
    MediaSessionEstablished,
    TransportDisconnected,
}

impl InterconnectStage {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TransportConnected => "transport_connected",
            Self::SecureChannelEstablished => "secure_channel_established",
            Self::IdentityExchanged => "identity_exchanged",
            Self::CapabilitiesExchanged => "capabilities_exchanged",
            Self::MediaSessionEstablished => "media_session_established",
            Self::TransportDisconnected => "transport_disconnected",
        }
    }
}

#[derive(Clone, Debug)]
pub struct DeviceIdentity {
    pub device_id: String,
    pub device_name: String,
    pub model: String,
    pub platform: String,
    pub device_type: MiPlayDeviceType,
}

#[derive(Clone)]
pub struct ControlHub {
    active: Arc<Mutex<Option<ActiveSession>>>,
    sessions: Arc<Mutex<HashMap<u64, TcpStream>>>,
    control_routes: Arc<Mutex<HashMap<u64, ControlRoute>>>,
    stream_keys: Arc<Mutex<HashMap<IpAddr, SharedStreamKeys>>>,
    media_generation: Arc<AtomicU64>,
    next_effect_id: Arc<AtomicU64>,
    remote_effects: Arc<Mutex<RemoteEffectState>>,
    control_dispatch: Arc<Mutex<ControlDispatchState>>,
    volume_percent: Arc<AtomicU32>,
    output_suspended: Arc<AtomicBool>,
}

#[derive(Default)]
struct ControlDispatchState {
    recent_playback: Option<RecentPlaybackDispatch>,
}

struct RecentPlaybackDispatch {
    session_id: u64,
    paused: bool,
    sent_at: Instant,
}

#[derive(Clone)]
struct ControlRoute {
    remote_ip: IpAddr,
    sender: Sender<Outgoing>,
    next_notification_sequence: Arc<AtomicU32>,
    reverse_control_ready: bool,
    play_source_registered: bool,
    updated_at: Instant,
}

#[derive(Clone)]
struct ActiveSession {
    id: u64,
    remote_ip: IpAddr,
    sender: Sender<Outgoing>,
    playback_gate: PlaybackGate,
    reported_playback_state: bool,
    next_notification_sequence: Arc<AtomicU32>,
}

#[derive(Default)]
struct RemoteEffectState {
    track_revision: u64,
    position_revision: u64,
    track_identity: Option<String>,
    active_metadata: Option<(u64, SourceMetadata)>,
    pending_metadata: Option<(Instant, SourceMetadata)>,
    last_position: Option<(u64, u64)>,
    pending: HashMap<u64, PendingRemoteEffect>,
    recent_seek_jumps: Vec<RecentSeekJump>,
    // Identifies the outstanding navigation whose direct progress restarted.
    restarted_navigation: Option<u64>,
}

impl RemoteEffectState {
    fn pending_navigation(&self, session_id: u64) -> Option<u64> {
        self.pending.iter().filter_map(|(&effect_id, pending)| {
            (pending.session_id == session_id
                && matches!(pending.expected, ExpectedRemoteEffect::TrackChange { baseline_revision }
                    if baseline_revision == self.track_revision))
                    .then_some(effect_id)
        }).max()
    }
}

struct SourceMetadata {
    source: IpAddr,
    track_id: Option<String>,
    projection: TrackMetadata,
}

impl SourceMetadata {
    fn new(source: IpAddr) -> Self {
        Self {
            source,
            track_id: None,
            projection: TrackMetadata::default(),
        }
    }
}

struct RecentSeekJump {
    effect_id: u64,
    session_id: u64,
    track_revision: u64,
    target_ms: u64,
    sent_at: Instant,
}

struct PendingRemoteEffect {
    session_id: u64,
    expected: ExpectedRemoteEffect,
    completion: Sender<bool>,
}

enum ExpectedRemoteEffect {
    Playback {
        paused: bool,
    },
    TrackChange {
        baseline_revision: u64,
    },
    Position {
        target_ms: u64,
        baseline_revision: u64,
        track_revision: u64,
    },
}

#[derive(Clone)]
struct SharedStreamKeys {
    keys: StreamKeys,
    session_id: u64,
}

impl ControlHub {
    fn new(volume_percent: Arc<AtomicU32>) -> Self {
        Self {
            active: Arc::new(Mutex::new(None)),
            sessions: Arc::new(Mutex::new(HashMap::new())),
            control_routes: Arc::new(Mutex::new(HashMap::new())),
            stream_keys: Arc::new(Mutex::new(HashMap::new())),
            media_generation: Arc::new(AtomicU64::new(0)),
            next_effect_id: Arc::new(AtomicU64::new(1)),
            remote_effects: Arc::new(Mutex::new(RemoteEffectState::default())),
            control_dispatch: Arc::new(Mutex::new(ControlDispatchState::default())),
            volume_percent,
            output_suspended: Arc::new(AtomicBool::new(false)),
        }
    }

    fn register_session(&self, id: u64, stream: &TcpStream) -> Result<()> {
        let shutdown_stream = stream
            .try_clone()
            .context("clone MiPlay control socket for shutdown")?;
        self.sessions
            .lock()
            .map_err(|_| anyhow::anyhow!("MiPlay control session registry is poisoned"))?
            .insert(id, shutdown_stream);
        Ok(())
    }

    fn register_control_route(
        &self,
        id: u64,
        remote_ip: IpAddr,
        sender: Sender<Outgoing>,
        next_notification_sequence: Arc<AtomicU32>,
    ) {
        if let Ok(mut routes) = self.control_routes.lock() {
            routes.insert(
                id,
                ControlRoute {
                    remote_ip,
                    sender,
                    next_notification_sequence,
                    reverse_control_ready: false,
                    play_source_registered: false,
                    updated_at: Instant::now(),
                },
            );
        }
    }

    fn mark_play_source_registered(&self, id: u64) {
        if let Ok(mut routes) = self.control_routes.lock()
            && let Some(route) = routes.get_mut(&id)
        {
            route.play_source_registered = true;
            route.updated_at = Instant::now();
        }
    }

    fn mark_reverse_control_ready(&self, id: u64) {
        if let Ok(mut routes) = self.control_routes.lock()
            && let Some(route) = routes.get_mut(&id)
        {
            route.reverse_control_ready = true;
            route.updated_at = Instant::now();
        }
    }

    fn preferred_control_route(&self, active: &ActiveSession) -> Option<ControlRoute> {
        // MiPlay Desktop listens on the stream's own runtime control socket.
        // A newer discovery connection from the same IP must not take it over.
        if active.reported_playback_state {
            return None;
        }
        self.control_routes.lock().ok().and_then(|routes| {
            routes
                .iter()
                .filter(|(_, route)| route.remote_ip == active.remote_ip)
                .max_by_key(|(id, route)| {
                    (
                        route.reverse_control_ready,
                        route.play_source_registered,
                        route.updated_at,
                        **id == active.id,
                    )
                })
                .map(|(_, route)| route.clone())
        })
    }

    pub(crate) fn shutdown_sessions(&self) {
        self.media_generation.fetch_add(1, Ordering::AcqRel);
        let sessions = self
            .sessions
            .lock()
            .ok()
            .map(|mut sessions| {
                sessions
                    .drain()
                    .map(|(_, stream)| stream)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        for stream in sessions {
            let _ = stream.shutdown(Shutdown::Both);
        }
        if let Ok(mut routes) = self.control_routes.lock() {
            routes.clear();
        }
        if let Ok(mut effects) = self.remote_effects.lock() {
            effects.active_metadata = None;
            effects.pending_metadata = None;
            effects.track_identity = None;
        }
    }

    pub fn send_confirmed(
        &self,
        action: MediaAction,
        timeout: Duration,
    ) -> Result<MediaControlOutcome> {
        // Keep action resolution, duplicate detection and queueing atomic. JNI
        // calls can arrive concurrently when the UI receives a rapid click
        // burst, while the first caller is still waiting for the phone's state
        // confirmation.
        let mut dispatch = self
            .control_dispatch
            .lock()
            .map_err(|_| anyhow::anyhow!("MiPlay control-dispatch lock poisoned"))?;
        let resolved_action = match action {
            MediaAction::Toggle if self.is_paused() => MediaAction::Resume,
            MediaAction::Toggle => MediaAction::Pause,
            action => action,
        };
        // MiPCAudio's receiver UI controls the source-side MediaSession through
        // ServerApp::notifyCtrlCommand. Direct MediaPlayer commands (0x44..0x4c)
        // belong to the opposite direction and only affect the receiver/local
        // state when sent here. HyperOS consumes these NOTIFY keys in
        // CmdSource::onRecvNotify and forwards them to the phone MediaSession.
        let body = match resolved_action {
            MediaAction::Toggle => unreachable!("toggle is resolved above"),
            MediaAction::Pause => receiver_control_boolean(b"key-pause"),
            MediaAction::Resume => receiver_control_boolean(b"key-resume"),
            MediaAction::Previous => receiver_control_boolean(b"key-prev"),
            MediaAction::Next => receiver_control_boolean(b"key-next"),
            MediaAction::Seek(position_ms) => receiver_control_u64(b"key-seek", position_ms),
        };
        let active = self
            .active
            .lock()
            .map_err(|_| anyhow::anyhow!("MiPlay control lock poisoned"))?
            .clone()
            .context("no active Xiaomi MiPlay source")?;
        let control_route = self.preferred_control_route(&active);
        let control_sender = control_route
            .as_ref()
            .map(|route| &route.sender)
            .unwrap_or(&active.sender);
        let notification_sequence = control_route
            .as_ref()
            .map(|route| &route.next_notification_sequence)
            .unwrap_or(&active.next_notification_sequence);
        let expected_paused = match resolved_action {
            MediaAction::Pause => Some(true),
            MediaAction::Resume => Some(false),
            _ => None,
        };
        if !matches!(action, MediaAction::Toggle)
            && expected_paused
                .is_some_and(|paused| active.playback_gate.is_source_paused() == paused)
        {
            return Ok(MediaControlOutcome {
                dispatched: false,
                confirmed: true,
            });
        }
        if let Some(paused) = expected_paused
            && dispatch.recent_playback.as_ref().is_some_and(|recent| {
                recent.session_id == active.id
                    && recent.paused == paused
                    && recent.sent_at.elapsed() < Duration::from_millis(750)
            })
        {
            // The matching frame is already on the transport. Report it as
            // dispatched so callers do not surface a false failure, but keep
            // confirmed=false until the phone publishes the authoritative
            // playback state.
            return Ok(MediaControlOutcome {
                dispatched: true,
                confirmed: false,
            });
        }
        let effect_id = self.next_effect_id.fetch_add(1, Ordering::Relaxed);
        let (completion, confirmation) = mpsc::channel();
        {
            let mut effects = self
                .remote_effects
                .lock()
                .map_err(|_| anyhow::anyhow!("MiPlay remote-effect lock poisoned"))?;
            let expected = match resolved_action {
                MediaAction::Toggle => unreachable!("toggle is resolved above"),
                MediaAction::Pause => ExpectedRemoteEffect::Playback { paused: true },
                MediaAction::Resume => ExpectedRemoteEffect::Playback { paused: false },
                MediaAction::Previous | MediaAction::Next => ExpectedRemoteEffect::TrackChange {
                    baseline_revision: effects.track_revision,
                },
                MediaAction::Seek(target_ms) => ExpectedRemoteEffect::Position {
                    target_ms,
                    baseline_revision: effects.position_revision,
                    track_revision: effects.track_revision,
                },
            };
            if let MediaAction::Seek(target_ms) = resolved_action {
                effects
                    .recent_seek_jumps
                    .retain(|seek| seek.sent_at.elapsed() < SEEK_JUMP_GUARD_WINDOW);
                if effects.recent_seek_jumps.len() >= MAX_RECENT_SEEK_JUMPS {
                    effects.recent_seek_jumps.remove(0);
                }
                let track_revision = effects.track_revision;
                effects.recent_seek_jumps.push(RecentSeekJump {
                    effect_id,
                    session_id: active.id,
                    track_revision,
                    target_ms,
                    sent_at: Instant::now(),
                });
            }
            effects.pending.insert(
                effect_id,
                PendingRemoteEffect {
                    session_id: active.id,
                    expected,
                    completion,
                },
            );
        }

        let sequence = allocate_notification_sequence(notification_sequence);
        if let Err(error) = control_sender.send(Outgoing::encrypted(NOTIFY, sequence, body)) {
            self.remove_pending_effect(effect_id);
            if let Ok(mut effects) = self.remote_effects.lock() {
                effects
                    .recent_seek_jumps
                    .retain(|seek| seek.effect_id != effect_id);
            }
            return Err(error).context("send Xiaomi MiPlay receiver-control notification");
        }

        if let Some(paused) = expected_paused {
            // Some HyperOS senders apply a reverse-control key without echoing
            // a PAUSE/RESUME frame. Project the successfully queued command so
            // the next toggle resolves in the opposite direction instead of
            // becoming permanently stuck on the same key. Any later source
            // state or advancing position still reconciles this value after
            // the pause settling window has excluded queued stale progress.
            // Desktop sources send SET_MEDIA_STATE on actual player changes.
            // A queued key alone must never mute just this receiver.
            if !active.reported_playback_state {
                active.playback_gate.set_paused(paused);
            }
            dispatch.recent_playback = Some(RecentPlaybackDispatch {
                session_id: active.id,
                paused,
                sent_at: Instant::now(),
            });
        }
        drop(dispatch);

        let confirmed = confirmation.recv_timeout(timeout).unwrap_or(false);
        self.remove_pending_effect(effect_id);
        Ok(MediaControlOutcome {
            dispatched: true,
            confirmed,
        })
    }

    pub fn send(&self, action: MediaAction) -> Result<()> {
        self.send_confirmed(action, Duration::from_secs(3))?;
        Ok(())
    }

    /// Publishes a receiver-originated volume change to the active MiPlay
    /// source. Before a source connects, this sets the receiver gain for the
    /// upcoming route. HyperOS consumes the same type-7 notification used to
    /// confirm a sender-originated SET_VOLUME command.
    pub fn set_volume(&self, percent: u8) -> Result<()> {
        let percent = u32::from(percent.min(100));
        let active = {
            let route = self.active
                .lock()
                .map_err(|_| anyhow::anyhow!("MiPlay control lock poisoned"))?;
            let Some(active) = route.as_ref() else {
                self.volume_percent.store(percent, Ordering::Release);
                return Ok(());
            };
            active.clone()
        };
        let control_route = self.preferred_control_route(&active);
        let control_sender = control_route
            .as_ref()
            .map(|route| &route.sender)
            .unwrap_or(&active.sender);
        let notification_sequence = control_route
            .as_ref()
            .map(|route| &route.next_notification_sequence)
            .unwrap_or(&active.next_notification_sequence);
        let sequence = allocate_notification_sequence(notification_sequence);
        control_sender
            .send(Outgoing::encrypted(
                NOTIFY,
                sequence,
                volume_notification(percent),
            ))
            .context("send Xiaomi MiPlay receiver-volume notification")?;
        self.volume_percent.store(percent, Ordering::Release);
        Ok(())
    }

    pub(crate) fn volume_percent(&self) -> u32 {
        self.volume_percent.load(Ordering::Acquire)
    }

    fn activate(
        &self,
        id: u64,
        remote_ip: IpAddr,
        sender: Sender<Outgoing>,
        next_notification_sequence: Arc<AtomicU32>,
    ) -> PlaybackGate {
        let Ok(mut active) = self.active.lock() else {
            return PlaybackGate::with_output_suspension(Arc::clone(&self.output_suspended));
        };
        // Construct and publish the gate while holding the same lock used by
        // suspend_output/resume_output. This closes the race where a gate was
        // initialized from the old ownership flag and installed only after a
        // competing source had already changed that flag.
        let playback_gate =
            PlaybackGate::with_output_suspension(Arc::clone(&self.output_suspended));
        *active = Some(ActiveSession {
            id,
            remote_ip,
            sender,
            playback_gate: playback_gate.clone(),
            reported_playback_state: false,
            next_notification_sequence,
        });
        if let Ok(mut effects) = self.remote_effects.lock() {
            let pending = match effects.pending_metadata.take() {
                Some((updated, _)) if updated.elapsed() >= PENDING_METADATA_WINDOW => None,
                Some((_, metadata)) if metadata.source == remote_ip => Some(metadata),
                pending => {
                    effects.pending_metadata = pending;
                    None
                }
            };
            let previous = effects
                .active_metadata
                .take()
                .and_then(|(_, metadata)| (metadata.source == remote_ip).then_some(metadata));
            let metadata = pending
                .or(previous)
                .unwrap_or_else(|| SourceMetadata::new(remote_ip));
            effects.track_identity = metadata.track_id.clone();
            effects.active_metadata = Some((id, metadata));
            effects.last_position = None;
            effects.restarted_navigation = None;
            effects.recent_seek_jumps.clear();
        }
        playback_gate
    }

    fn remove_pending_effect(&self, effect_id: u64) {
        if let Ok(mut effects) = self.remote_effects.lock() {
            effects.pending.remove(&effect_id);
        }
    }

    fn observe_playback(&self, id: u64, paused: bool) -> bool {
        let target = self.active.lock().ok().and_then(|active| {
            active
                .as_ref()
                .filter(|session| session.id == id)
                .map(|session| session.playback_gate.clone())
        });
        let Some(target) = target else {
            return false;
        };
        target.set_paused(paused);
        self.complete_matching_effects(id, |expected| {
            matches!(expected, ExpectedRemoteEffect::Playback { paused: value } if *value == paused)
        });
        true
    }

    pub(crate) fn uses_reported_playback_state(&self) -> bool {
        self.active.lock().is_ok_and(|active| {
            active.as_ref().is_some_and(|session| session.reported_playback_state)
        })
    }

    fn observe_media_state(&self, sender: u64, active_id: u64, paused: bool) -> bool {
        if self.uses_reported_playback_state() {
            // Only the socket that opened this desktop stream owns its state.
            return sender == active_id && self.observe_playback(active_id, paused);
        }
        self.observe_playback_snapshot(active_id, paused)
    }

    fn observe_playback_snapshot(&self, id: u64, paused: bool) -> bool {
        let target = self.active.lock().ok().and_then(|active| {
            active
                .as_ref()
                .filter(|session| session.id == id)
                .map(|session| session.playback_gate.clone())
        });
        let Some(target) = target else {
            return false;
        };
        // HyperOS replays cached SET_MEDIA_STATE=paused frames while restoring
        // a route, even though position updates and RTP audio keep advancing.
        // Snapshot messages are consequently safe as a resume hint but not as
        // local mute authority. Real pauses still arrive as the explicit
        // PAUSE command or an RTSP PAUSE request and use observe_playback.
        if paused {
            return false;
        }
        if !target.accepts_weak_resume() {
            return false;
        }
        self.complete_matching_effects(id, |expected| {
            matches!(expected, ExpectedRemoteEffect::Playback { paused: false })
        });
        true
    }

    fn project_media_info(&self, id: u64, source: IpAddr, body: &[u8]) -> Option<Value> {
        let value = media_info_value(body)?;
        let desktop = cfg!(target_os = "macos") && is_desktop_media(&value);
        // The desktop system-audio placeholder carries no song identity.
        let desktop_song = desktop && value["id"].as_str().is_some_and(|id| !id.is_empty());
        if desktop
            && let Ok(mut active) = self.active.lock()
            && let Some(session) = active.as_mut().filter(|session| session.id == id)
        {
            session.reported_playback_state = true;
        }
        let mut event = media_info_event(value);
        let completions = {
            let Ok(mut effects) = self.remote_effects.lock() else {
                return Some(event);
            };
            let active_session =
                effects
                    .active_metadata
                    .as_ref()
                    .and_then(|(active_id, metadata)| {
                        (*active_id == id || source == metadata.source).then_some(*active_id)
                    });
            let navigation_position = active_session.and_then(|session_id| {
                let pending = effects.pending_navigation(session_id)?;
                if effects.restarted_navigation != Some(pending) { return None; }
                effects.last_position
                    .filter(|(position_session, _)| *position_session == session_id)
                    .map(|(_, position)| position)
            });
            let metadata = if let Some((_, active)) = effects.active_metadata.as_mut()
                && active_session.is_some()
            {
                active
            } else {
                let now = Instant::now();
                if !effects
                    .pending_metadata
                    .as_ref()
                    .is_some_and(|(updated, metadata)| {
                        metadata.source == source
                            && now.duration_since(*updated) < PENDING_METADATA_WINDOW
                    })
                {
                    effects.pending_metadata = Some((now, SourceMetadata::new(source)));
                }
                let (updated, pending) = effects.pending_metadata.as_mut().unwrap();
                *updated = now;
                pending
            };
            metadata.projection.apply_with_navigation(
                &mut event, navigation_position.is_some(), desktop_song,
            );
            if event["track_transition"] == "new"
                && event["position_ms"].as_u64().is_none_or(|position| position == 0)
                && let Some(position) = navigation_position
            {
                // The independent restart can arrive before the track packet.
                event["position_ms"] = position.into();
                metadata.projection.observe_position(position);
            }
            if let Some(identity) = event["track_id"].as_str().filter(|id| !id.is_empty()) {
                metadata.track_id = Some(identity.to_owned());
            }
            let Some(active_session) = active_session else {
                return Some(event);
            };
            let identity = metadata.track_id.clone();
            let changed = identity.is_some()
                && match event["track_transition"].as_str() {
                    Some("new") => true,
                    Some("same") => false,
                    _ => identity != effects.track_identity,
                };
            effects.track_identity = identity;
            if changed {
                effects.track_revision = effects.track_revision.wrapping_add(1);
                effects.last_position = None;
                effects.restarted_navigation = None;
                effects.recent_seek_jumps.clear();
            }
            let revision = effects.track_revision;
            drain_matching_effects(&mut effects, active_session, |expected| {
                matches!(
                    expected,
                    ExpectedRemoteEffect::TrackChange { baseline_revision }
                        if revision > *baseline_revision
                )
            })
        };
        complete_remote_effects(completions, true);
        Some(event)
    }

    fn observe_position(&self, id: u64, position_ms: u64) -> (bool, bool) {
        let (completions, changed, advancing, seek_jump) = {
            let Ok(mut effects) = self.remote_effects.lock() else {
                return (false, false);
            };
            if let Some((active_id, metadata)) = effects.active_metadata.as_mut()
                && *active_id == id
            {
                metadata.projection.observe_position(position_ms);
            }
            let advancing = effects
                .last_position
                .is_some_and(|(session_id, previous_ms)| {
                    session_id == id && position_ms > previous_ms.saturating_add(250)
                });
            let restarted = position_ms <= NAVIGATION_START_POSITION_MS
                && effects.last_position.is_some_and(|(session_id, previous_ms)| {
                    session_id == id && previous_ms >= NAVIGATION_PRIOR_POSITION_MS
                });
            let changed = effects.last_position != Some((id, position_ms));
            effects.last_position = Some((id, position_ms));
            effects.position_revision = effects.position_revision.wrapping_add(1);
            let revision = effects.position_revision;
            let current_track_revision = effects.track_revision;
            let mut seek_jump = false;
            effects.recent_seek_jumps.retain(|seek| {
                if seek.sent_at.elapsed() >= SEEK_JUMP_GUARD_WINDOW {
                    return false;
                }
                if changed
                    && seek.session_id == id
                    && seek.track_revision == current_track_revision
                    && position_ms.abs_diff(seek.target_ms) <= 2_000
                {
                    seek_jump = true;
                    return false;
                }
                true
            });
            let completions = drain_matching_effects(&mut effects, id, |expected| {
                matches!(
                    expected,
                    ExpectedRemoteEffect::Position { target_ms, baseline_revision, track_revision }
                        if revision > *baseline_revision
                            && current_track_revision == *track_revision
                            && position_ms.abs_diff(*target_ms) <= 2_000
                )
            });
            if seek_jump || !completions.is_empty() {
                if effects.restarted_navigation == effects.pending_navigation(id) {
                    effects.restarted_navigation = None;
                }
            } else if restarted
                && let Some(effect_id) = effects.pending_navigation(id)
            {
                effects.restarted_navigation = Some(effect_id);
            }
            (completions, changed, advancing, seek_jump)
        };
        // A seek acknowledgment is a position jump, not evidence of resumed
        // playback. Rebase last_position above, then allow subsequent real
        // progression or explicit playback messages to resume as before.
        let seek_acknowledged = !completions.is_empty();
        complete_remote_effects(completions, true);
        let resumed = advancing && !seek_acknowledged && !seek_jump && self.resume_if_paused(id);
        (changed, resumed)
    }

    fn resume_if_paused(&self, id: u64) -> bool {
        let target = self.active.lock().ok().and_then(|active| {
            active
                .as_ref()
                .filter(|session| session.id == id)
                .map(|session| session.playback_gate.clone())
        });
        let Some(target) = target else {
            return false;
        };
        if !target.is_paused() || !target.accepts_weak_resume() {
            return false;
        }
        self.complete_matching_effects(id, |expected| {
            matches!(expected, ExpectedRemoteEffect::Playback { paused: false })
        });
        true
    }

    fn complete_matching_effects(
        &self,
        id: u64,
        predicate: impl Fn(&ExpectedRemoteEffect) -> bool,
    ) {
        let completions = {
            let Ok(mut effects) = self.remote_effects.lock() else {
                return;
            };
            drain_matching_effects(&mut effects, id, predicate)
        };
        complete_remote_effects(completions, true);
    }

    fn deactivate(&self, id: u64) {
        if let Ok(mut sessions) = self.sessions.lock() {
            sessions.remove(&id);
        }
        if let Ok(mut routes) = self.control_routes.lock() {
            routes.remove(&id);
        }
        if let Ok(mut active) = self.active.lock()
            && active.as_ref().is_some_and(|current| current.id == id)
        {
            *active = None;
        }
        let completions = self
            .remote_effects
            .lock()
            .ok()
            .map(|mut effects| {
                if effects
                    .active_metadata
                    .as_ref()
                    .is_some_and(|(active_id, _)| *active_id == id)
                {
                    effects.active_metadata = None;
                    effects.track_identity = None;
                }
                if effects
                    .last_position
                    .is_some_and(|(session_id, _)| session_id == id)
                {
                    effects.last_position = None;
                }
                let matching: Vec<u64> = effects
                    .pending
                    .iter()
                    .filter_map(|(effect_id, pending)| {
                        (pending.session_id == id).then_some(*effect_id)
                    })
                    .collect();
                matching
                    .into_iter()
                    .filter_map(|effect_id| effects.pending.remove(&effect_id))
                    .map(|pending| pending.completion)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        complete_remote_effects(completions, false);
    }

    fn remember_stream_keys(
        &self,
        remote: IpAddr,
        session_id: u64,
        keys: StreamKeys,
    ) -> Result<()> {
        self.stream_keys
            .lock()
            .map_err(|_| anyhow::anyhow!("MiPlay stream-key lock poisoned"))?
            .insert(remote, SharedStreamKeys { keys, session_id });
        Ok(())
    }

    fn stream_keys_for(&self, remote: IpAddr) -> Result<Option<SharedStreamKeys>> {
        Ok(self
            .stream_keys
            .lock()
            .map_err(|_| anyhow::anyhow!("MiPlay stream-key lock poisoned"))?
            .get(&remote)
            .cloned())
    }

    fn begin_media_session(&self) -> u64 {
        self.media_generation.fetch_add(1, Ordering::AcqRel) + 1
    }

    fn active_source_session_id(&self, id: u64, remote_ip: IpAddr) -> Option<u64> {
        self.active.lock().ok().and_then(|active| {
            active.as_ref().and_then(|session| {
                (session.id == id || session.remote_ip == remote_ip).then_some(session.id)
            })
        })
    }

    fn playback_state_for(&self, id: u64, remote_ip: IpAddr) -> u32 {
        let active = self.active.lock().ok().and_then(|active| active.clone());
        let Some(active) =
            active.filter(|session| session.id == id || session.remote_ip == remote_ip)
        else {
            return 0;
        };
        if active.playback_gate.is_paused() {
            3
        } else {
            2
        }
    }

    fn is_paused(&self) -> bool {
        self.active
            .lock()
            .ok()
            .and_then(|active| {
                active
                    .as_ref()
                    .map(|session| session.playback_gate.is_source_paused())
            })
            .unwrap_or(false)
    }

    pub(crate) fn suspend_output(&self) {
        self.output_suspended.store(true, Ordering::Release);
        if let Some(gate) = self
            .active
            .lock()
            .ok()
            .and_then(|active| active.as_ref().map(|session| session.playback_gate.clone()))
        {
            gate.set_output_suspended(true);
        }
    }

    pub(crate) fn resume_output(&self) {
        self.output_suspended.store(false, Ordering::Release);
        if let Some(gate) = self
            .active
            .lock()
            .ok()
            .and_then(|active| active.as_ref().map(|session| session.playback_gate.clone()))
        {
            gate.set_output_suspended(false);
        }
    }
}

fn allocate_notification_sequence(counter: &AtomicU32) -> u32 {
    counter
        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
            Some(if current >= u32::from(u16::MAX) {
                1
            } else {
                current + 1
            })
        })
        .expect("notification sequence update cannot fail")
}

fn drain_matching_effects(
    effects: &mut RemoteEffectState,
    session_id: u64,
    predicate: impl Fn(&ExpectedRemoteEffect) -> bool,
) -> Vec<Sender<bool>> {
    let matching: Vec<u64> = effects
        .pending
        .iter()
        .filter_map(|(effect_id, pending)| {
            (pending.session_id == session_id && predicate(&pending.expected)).then_some(*effect_id)
        })
        .collect();
    matching
        .into_iter()
        .filter_map(|effect_id| effects.pending.remove(&effect_id))
        .map(|pending| pending.completion)
        .collect()
}

fn complete_remote_effects(completions: Vec<Sender<bool>>, confirmed: bool) {
    for completion in completions {
        let _ = completion.send(confirmed);
    }
}

fn receiver_control_boolean(key: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(key.len() + 3);
    body.push(u8::try_from(key.len()).expect("MiPlay receiver-control key is too long"));
    body.extend_from_slice(key);
    body.extend_from_slice(&[0x00, 0x01]);
    body
}

fn receiver_control_u64(key: &[u8], value: u64) -> Vec<u8> {
    let mut body = Vec::with_capacity(key.len() + 10);
    body.push(u8::try_from(key.len()).expect("MiPlay receiver-control key is too long"));
    body.extend_from_slice(key);
    body.push(0x09);
    body.extend_from_slice(&value.to_be_bytes());
    body
}

fn empty_media_info_notification() -> Vec<u8> {
    vec![
        0x0b, b'm', b'e', b'd', b'i', b'a', b'I', b'n', b'f', b'o', b'E', b'x', 0x16, 0x00, 0x00,
        0x00, 0x0c, 0x06, b'm', b'T', b'i', b't', b'l', b'e', 0x14, 0x00, 0x00, 0x00, 0x00,
    ]
}

fn bind_control_listener(local_ip: Ipv4Addr, preferred_port: u16) -> std::io::Result<TcpListener> {
    match TcpListener::bind((local_ip, preferred_port)) {
        // Android TVs may already run Xiaomi's system receiver on port 8899.
        // Keep the allocated listener open so no other process can claim its
        // port between selection and the Lyra peer-port negotiation.
        Err(error) if error.kind() == ErrorKind::AddrInUse => TcpListener::bind((local_ip, 0)),
        result => result,
    }
}

pub fn start_control_server(
    local_ip: Ipv4Addr,
    identity: DeviceIdentity,
    output_device: Option<String>,
    volume_percent: Arc<AtomicU32>,
    shutdown: Arc<AtomicBool>,
    events: EventEmitter,
    preferred_control_port: Option<u16>,
) -> Result<(ControlHub, u16)> {
    let preferred_port = preferred_control_port
        .filter(|port| *port != 0)
        .unwrap_or(CONTROL_PORT);
    let listener = bind_control_listener(local_ip, preferred_port).with_context(|| {
        format!("bind Xiaomi MiPlay control socket {local_ip}:{preferred_port}")
    })?;
    let control_port = listener
        .local_addr()
        .context("read MiPlay control address")?
        .port();
    listener.set_nonblocking(true)?;
    events(json!({
        "event": "control_listener_ready",
        "protocol": "xiaomi_miplay",
        "address": local_ip.to_string(),
        "port": control_port,
        "preferred_port": preferred_port,
        "port_fallback": control_port != preferred_port,
    }));
    let hub = ControlHub::new(volume_percent);
    let server_hub = hub.clone();
    thread::Builder::new()
        .name("miplay-control-listener".to_owned())
        .spawn(move || {
            let ids = AtomicU64::new(1);
            while !shutdown.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, remote)) => {
                        let session_id = ids.fetch_add(1, Ordering::Relaxed);
                        if let Err(error) = server_hub.register_session(session_id, &stream) {
                            events(json!({
                                "event": "error",
                                "code": "miplay_control_session_failed",
                                "message": format!("小米妙播控制会话登记失败：{error:#}"),
                            }));
                            continue;
                        }
                        if shutdown.load(Ordering::Acquire) {
                            server_hub.shutdown_sessions();
                            continue;
                        }
                        let session_hub = server_hub.clone();
                        let session_events = Arc::clone(&events);
                        let session_identity = identity.clone();
                        let session_output_device = output_device.clone();
                        if let Err(error) = thread::Builder::new()
                            .name(format!("miplay-control-{session_id}"))
                            .spawn(move || {
                                session_events(json!({
                                    "event": "interconnect_stage",
                                    "protocol": "xiaomi_miplay",
                                    "stage": InterconnectStage::TransportConnected.as_str(),
                                    "remote": remote.to_string(),
                                    "playable": false,
                                    "vendor_attestation_verified": false,
                                    "message": format!("小米妙播发现探测已连接：{remote}"),
                                }));
                                if let Err(error) = run_session(
                                    session_id,
                                    stream,
                                    session_identity,
                                    session_output_device,
                                    session_hub.clone(),
                                    Arc::clone(&session_events),
                                ) {
                                    if is_normal_peer_disconnect(&error) {
                                        session_events(json!({
                                            "event": "interconnect_diagnostic",
                                            "protocol": "xiaomi_miplay",
                                            "stage": "probe_finished",
                                            "remote": remote.to_string(),
                                            "message": "妙播来源端结束了发现或控制连接",
                                        }));
                                    } else {
                                        session_events(json!({
                                            "event": "error",
                                            "code": "miplay_control_session_failed",
                                            "message": format!("小米妙播控制会话失败：{error:#}"),
                                        }));
                                    }
                                }
                                session_hub.deactivate(session_id);
                                session_events(json!({
                                    "event": "interconnect_stage",
                                    "protocol": "xiaomi_miplay",
                                    "stage": InterconnectStage::TransportDisconnected.as_str(),
                                    "remote": remote.to_string(),
                                    "playable": false,
                                    "vendor_attestation_verified": false,
                                }));
                            })
                        {
                            server_hub.deactivate(session_id);
                            events(json!({
                                "event": "error",
                                "code": "miplay_control_session_failed",
                                "message": format!("启动小米妙播控制会话失败：{error}"),
                            }));
                        }
                    }
                    Err(error) if error.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(50));
                    }
                    Err(error) => {
                        events(json!({
                            "event": "error",
                            "code": "miplay_control_accept_failed",
                            "message": format!("小米妙播控制端接受连接失败：{error}"),
                        }));
                        thread::sleep(Duration::from_millis(250));
                    }
                }
            }
        })
        .context("spawn Xiaomi MiPlay control listener")?;
    Ok((hub, control_port))
}

#[derive(Clone, Copy)]
enum WireMode {
    Raw,
    PlainWrapper,
    EncryptedRaw,
    EncryptedWrapper,
}

struct Outgoing {
    outer_type_override: Option<u8>,
    command: u8,
    sequence: u32,
    body: Vec<u8>,
    mode: WireMode,
    wrapper_key: &'static str,
}

impl Outgoing {
    fn raw(command: u8, sequence: u32, body: impl Into<Vec<u8>>) -> Self {
        Self {
            outer_type_override: None,
            command,
            sequence,
            body: body.into(),
            mode: WireMode::Raw,
            wrapper_key: "",
        }
    }

    fn plain_ack(command: u8, sequence: u32, body: impl Into<Vec<u8>>) -> Self {
        Self {
            outer_type_override: None,
            command,
            sequence,
            body: body.into(),
            mode: WireMode::PlainWrapper,
            wrapper_key: "ack",
        }
    }

    fn encrypted(command: u8, sequence: u32, body: impl Into<Vec<u8>>) -> Self {
        Self {
            outer_type_override: None,
            command,
            sequence,
            body: body.into(),
            mode: WireMode::EncryptedRaw,
            wrapper_key: "",
        }
    }

    fn encrypted_wrapper(
        command: u8,
        sequence: u32,
        key: &'static str,
        body: impl Into<Vec<u8>>,
    ) -> Self {
        Self {
            outer_type_override: None,
            command,
            sequence,
            body: body.into(),
            mode: WireMode::EncryptedWrapper,
            wrapper_key: key,
        }
    }

    fn encrypted_namespaced(
        outer_type: u8,
        command: u8,
        sequence: u32,
        body: impl Into<Vec<u8>>,
    ) -> Self {
        Self {
            outer_type_override: Some(outer_type),
            command,
            sequence,
            body: body.into(),
            mode: WireMode::EncryptedRaw,
            wrapper_key: "",
        }
    }
}

fn run_session(
    session_id: u64,
    stream: TcpStream,
    identity: DeviceIdentity,
    output_device: Option<String>,
    hub: ControlHub,
    events: EventEmitter,
) -> Result<()> {
    // Accepted sockets inherit the listener's nonblocking state on Windows.
    // The framed protocol uses read_exact, so restore blocking mode before
    // reading frames; otherwise a temporary empty receive buffer becomes
    // WSAEWOULDBLOCK (10035) and incorrectly tears down a healthy session.
    stream
        .set_nonblocking(false)
        .context("restore blocking MiPlay control socket")?;
    stream.set_nodelay(true).ok();
    // A paused source can legitimately leave this socket silent for longer
    // than 30 seconds. The registered shutdown clone interrupts this blocking
    // read when the listener is explicitly stopped, so an idle timeout is both
    // unnecessary and harmful here.
    stream.set_read_timeout(None).ok();
    let local = stream.local_addr().context("read MiPlay local address")?;
    let remote = stream.peer_addr().context("read MiPlay peer address")?;
    let auth_key = generate_auth_key(local, remote);
    let mut key = [0_u8; 16];
    key.copy_from_slice(&auth_key.as_bytes()[..16]);

    let (tx, rx) = mpsc::channel::<Outgoing>();
    let mut writer = stream.try_clone().context("clone MiPlay control socket")?;
    let writer_events = Arc::clone(&events);
    let writer_key = key;
    thread::Builder::new()
        .name(format!("miplay-control-writer-{session_id}"))
        .spawn(move || {
            if let Err(error) = writer_loop(&mut writer, rx, writer_key, &writer_events) {
                writer_events(json!({
                    "event": "error",
                    "code": "miplay_control_write_failed",
                    "message": format!("小米妙播控制命令发送失败：{error:#}"),
                }));
            }
        })?;

    let stable_numeric_id = numeric_device_id(&identity.device_id);
    tx.send(Outgoing::raw(DEVICE_ID, 4, stable_numeric_id.into_bytes()))?;

    let mut reader = stream;
    let mut cipher = ControlCipher::new(key);
    let mut mirror_keys: Option<StreamKeys> = None;
    let own_auth_message = random_hex_32();
    let own_auth_payload =
        format!("{{\n\t\"authMsg\": \"{own_auth_message}\" \n}} \n").into_bytes();
    let mut auth_challenge_sent = false;
    let mut pending_peer_auth_ack: Option<(u32, Vec<u8>)> = None;
    // MiPCAudio owns one unsolicited NOTIFY sequence per control session.
    // Values 5..7 are the pre-authentication mode/mediaInfoEx/state
    // announcements. The first encrypted notification is sequence 8 and is
    // normally emitted as the response to GetMediaInfo (0x14), before OPEN.
    // Receiver controls continue in the same sequence space after OPEN.
    let next_notification_sequence =
        Arc::new(AtomicU32::new(FIRST_ENCRYPTED_NOTIFICATION_SEQUENCE));
    hub.register_control_route(
        session_id,
        remote.ip(),
        tx.clone(),
        Arc::clone(&next_notification_sequence),
    );
    let mut initial_media_info_notification_sent = false;
    loop {
        let frame = read_frame(&mut reader, &mut cipher)?;
        let (payload_key, payload_type, payload_text) = diagnostic_payload(&frame.body);
        events(json!({
            "event": "protocol_trace",
            "direction": "in",
            "outer_type": frame.outer_type,
            "command_id": frame.command,
            "sequence": frame.sequence,
            "encrypted": frame.encrypted,
            "body_length": frame.body.len(),
            "wire_body_length": frame.wire_body_length,
            "wire_body_hex": diagnostic_hex(&frame.wire_body_prefix),
            "wire_body_hex_truncated": frame.wire_body_length > DIAGNOSTIC_BYTE_LIMIT,
            "payload_key": payload_key,
            "payload_type": payload_type,
            "payload_utf8": payload_text,
        }));

        // The high byte is part of the command id, not a generic wrapper.
        // HyperOS uses this 0x04xx family on a companion socket while the
        // ordinary OPEN/media stream remains on the source session. Handling
        // it before the low-byte match prevents 0x0404 from being mistaken
        // for the normal receiver PAUSE command.
        if frame.outer_type == ALONE_MEDIA_PLAYER_NAMESPACE {
            match frame.command {
                ALONE_MEDIA_PLAYER_SET_STATE => {
                    tx.send(Outgoing::encrypted_namespaced(
                        ALONE_MEDIA_PLAYER_NAMESPACE,
                        ALONE_MEDIA_PLAYER_SET_STATE_ACK,
                        frame.sequence,
                        Vec::new(),
                    ))?;
                    if let Some(active_session_id) =
                        hub.active_source_session_id(session_id, remote.ip())
                        && let Some(playing) = decode_playback_state(&frame.body)
                        && hub.observe_playback_snapshot(active_session_id, !playing)
                    {
                        emit_playback(playing, true, &events);
                    }
                }
                ALONE_MEDIA_PLAYER_GET_STATE => {
                    let mut body = Vec::with_capacity(5);
                    body.push(0);
                    body.extend_from_slice(
                        &hub.playback_state_for(session_id, remote.ip())
                            .to_be_bytes(),
                    );
                    tx.send(Outgoing::encrypted_namespaced(
                        ALONE_MEDIA_PLAYER_NAMESPACE,
                        ALONE_MEDIA_PLAYER_GET_STATE_ACK,
                        frame.sequence,
                        body,
                    ))?;
                }
                ALONE_MEDIA_PLAYER_SET_MEDIA_INFO => {
                    tx.send(Outgoing::encrypted_namespaced(
                        ALONE_MEDIA_PLAYER_NAMESPACE,
                        ALONE_MEDIA_PLAYER_SET_MEDIA_INFO_ACK,
                        frame.sequence,
                        Vec::new(),
                    ))?;
                    // Metadata may arrive on a companion socket before OPEN.
                    if let Some(event) = hub.project_media_info(session_id, remote.ip(), &frame.body) {
                        events(event);
                    }
                }
                _ => {
                    events(json!({
                        "event": "protocol_trace",
                        "direction": "unhandled",
                        "outer_type": frame.outer_type,
                        "command_id": frame.command,
                        "full_command_id":
                            (u16::from(frame.outer_type) << 8) | u16::from(frame.command),
                        "sequence": frame.sequence,
                        "body_hex": hex::encode(&frame.body[..frame.body.len().min(96)]),
                    }));
                }
            }
            continue;
        }

        match frame.command {
            GET_VERSION => {
                tx.send(Outgoing::raw(
                    GET_VERSION_ACK,
                    frame.sequence,
                    format!("{PROTOCOL_VERSION}\0").into_bytes(),
                ))?;
            }
            AUTH_ACK => {
                // MiPCAudio publishes capabilities only after the peer has
                // acknowledged DEVICE_ID.  Sending them optimistically before
                // Auth_Ack (and sending a duplicate version response) causes
                // Xiaomi clients to discard the candidate after SafetyAuth.
                tx.send(Outgoing::raw(
                    NOTIFY,
                    5,
                    vec![4, b'm', b'o', b'd', b'e', 3, 2],
                ))?;
                tx.send(Outgoing::raw(NOTIFY, 6, empty_media_info_notification()))?;
                tx.send(Outgoing::raw(
                    NOTIFY,
                    7,
                    vec![5, b's', b't', b'a', b't', b'e', 3, 0],
                ))?;
            }
            SAFETY_INFO if !frame.encrypted => {
                let response = concat!(
                    "{\n\t\"aesIvType\": \"2\",\n\t\"aesKeyType\": \"1\",\n",
                    "\t\"authAlgorithmType\": \"4\",\n\t\"authKeyType\": \"1\",\n",
                    "\t\"integrityType\": \"1\",\n\t\"result\": \"0\" \n} \n"
                );
                tx.send(Outgoing::plain_ack(
                    SAFETY_INFO_ACK,
                    frame.sequence,
                    response.as_bytes().to_vec(),
                ))?;
                // Captured MiPCAudio ordering is a mutual challenge exchange:
                //   C SafetyInfo
                //   S SafetyInfoAck + SafetyAuth(challenge)
                //   C SafetyAuth(challenge) + SafetyAuthAck
                //   S SafetyAuthAck
                // Sending our challenge only after the peer's SafetyAuth, or
                // sending our final ack before verifying the peer's ack, makes
                // current Xiaomi clients close the socket immediately.
                tx.send(Outgoing::encrypted_wrapper(
                    SAFETY_AUTH,
                    0,
                    "cmd",
                    own_auth_payload.clone(),
                ))?;
                auth_challenge_sent = true;
                events(json!({
                    "event": "authentication_diagnostic",
                    "stage": "safety_challenge_sent",
                    "local_endpoint": local.to_string(),
                    "remote_endpoint": remote.to_string(),
                    "auth_key": auth_key,
                    "own_auth_message": own_auth_message,
                }));
            }
            SAFETY_AUTH => {
                let value = parse_json_payload(&frame.body).unwrap_or(Value::Null);
                let peer_auth = value
                    .get("authMsg")
                    .and_then(Value::as_str)
                    .context("SafetyAuth is missing authMsg")?;
                let ack = hmac_sha256_hex(auth_key.as_bytes(), peer_auth.as_bytes());
                events(json!({
                    "event": "authentication_diagnostic",
                    "stage": "safety_auth_received",
                    "local_endpoint": local.to_string(),
                    "remote_endpoint": remote.to_string(),
                    "auth_key": auth_key,
                    "peer_auth_message": peer_auth,
                    "own_auth_message": own_auth_message,
                    "peer_auth_ack": ack,
                }));
                // Defensive compatibility for senders that omit SafetyInfo.
                // The normal MiPCAudio-compatible path already sent this
                // challenge immediately after SafetyInfoAck.
                if !auth_challenge_sent {
                    tx.send(Outgoing::encrypted_wrapper(
                        SAFETY_AUTH,
                        0,
                        "cmd",
                        own_auth_payload.clone(),
                    ))?;
                    auth_challenge_sent = true;
                }
                let response =
                    format!("{{\n\t\"authMsgAck\": \"{ack}\",\n\t\"result\": \"0\" \n}} \n");
                // Do not send the final ack yet. MiPCAudio first verifies the
                // peer's SafetyAuthAck for our challenge, then acknowledges
                // the peer challenge. This ordering is observable in cap4.
                pending_peer_auth_ack = Some((frame.sequence, response.into_bytes()));
            }
            SAFETY_AUTH_ACK => {
                if let Some(received) = parse_json_payload(&frame.body).and_then(|value| {
                    value
                        .get("authMsgAck")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                }) {
                    let expected =
                        hmac_sha256_hex(auth_key.as_bytes(), own_auth_message.as_bytes());
                    events(json!({
                        "event": "authentication_diagnostic",
                        "stage": "safety_auth_ack_received",
                        "received_auth_ack": received,
                        "expected_auth_ack": expected,
                        "matches": received == expected,
                    }));
                    if received != expected {
                        bail!("SafetyAuth_Ack HMAC mismatch");
                    }
                    let (peer_sequence, response) = pending_peer_auth_ack
                        .take()
                        .context("SafetyAuth_Ack arrived before SafetyAuth")?;
                    tx.send(Outgoing::encrypted_wrapper(
                        SAFETY_AUTH_ACK,
                        peer_sequence,
                        "ack",
                        response,
                    ))?;
                    events(json!({
                        "event": "status",
                        "state": "secure_channel_established",
                        "message": "小米妙播链路鉴权已通过，正在等待设备准入和媒体会话",
                    }));
                    events(json!({
                        "event": "interconnect_stage",
                        "protocol": "xiaomi_miplay",
                        "stage": InterconnectStage::SecureChannelEstablished.as_str(),
                        "remote": remote.to_string(),
                        "playable": false,
                        "authentication_scope": "legacy_session_hmac",
                        "vendor_attestation_verified": false,
                    }));
                }
            }
            GET_DEVICE_INFO => {
                tx.send(Outgoing::encrypted(
                    GET_DEVICE_INFO_ACK,
                    frame.sequence,
                    build_device_info(&identity),
                ))?;
                events(json!({
                    "event": "interconnect_stage",
                    "protocol": "xiaomi_miplay",
                    "stage": InterconnectStage::IdentityExchanged.as_str(),
                    "remote": remote.to_string(),
                    "playable": false,
                    "identity_provenance": "local_system",
                    "account_bound": false,
                    "vendor_attestation_verified": false,
                }));
            }
            SET_DEVICE_INFO => {
                tx.send(Outgoing::encrypted(
                    SET_DEVICE_INFO_ACK,
                    frame.sequence,
                    Vec::new(),
                ))?;
                emit_source_info(&frame.body, &events);
                events(json!({
                    "event": "interconnect_stage",
                    "protocol": "xiaomi_miplay",
                    "stage": InterconnectStage::CapabilitiesExchanged.as_str(),
                    "remote": remote.to_string(),
                    "playable": false,
                    "vendor_attestation_verified": false,
                }));
            }
            GET_MIRROR_MODE => {
                tx.send(Outgoing::encrypted(
                    GET_MIRROR_MODE_ACK,
                    frame.sequence,
                    // Mode 1 is Xiaomi's active mobile-audio-streaming route.
                    // Mode 2 can carry audio but HyperOS rejects receiver-side
                    // media controls because that route has no mobile stream.
                    MOBILE_AUDIO_STREAMING_MODE_ACK.to_vec(),
                ))?;
            }
            SET_MIRROR_KEY => {
                let value = parse_json_payload(&frame.body).context("parse SetMirrorKey JSON")?;
                let get = |name: &str| {
                    value
                        .get(name)
                        .and_then(Value::as_str)
                        .with_context(|| format!("SetMirrorKey is missing {name}"))
                };
                let keys =
                    StreamKeys::from_strings(get("authKey")?, get("streamKey")?, get("streamIV")?)?;
                mirror_keys = Some(keys.clone());
                hub.remember_stream_keys(remote.ip(), session_id, keys.clone())?;
                events(json!({
                    "event": "stream_keys_ready",
                    "protocol": "xiaomi_miplay",
                    "remote": remote.to_string(),
                    "session_id": session_id,
                    "key_fingerprint": keys.fingerprint(),
                }));
                tx.send(Outgoing::encrypted(
                    SET_MIRROR_KEY_ACK,
                    frame.sequence,
                    vec![0],
                ))?;
            }
            GET_VOLUME => {
                let percent = hub.volume_percent();
                tx.send(Outgoing::encrypted(
                    GET_VOLUME_ACK,
                    frame.sequence,
                    encode_get_volume_ack(percent),
                ))?;
                emit_volume(percent, &events);
            }
            HEART_BEAT => {
                // CmdSource::sendHeartBeat uses command 0x1a and requires the
                // matching 0x1b reply with the same sequence. HyperOS sends a
                // heartbeat immediately after consuming reverse-control
                // notifications, so leaving it unhandled makes an otherwise
                // valid phone-side pause/next request appear to hang and then
                // tears down the control route.
                tx.send(Outgoing::encrypted(
                    HEART_BEAT_ACK,
                    frame.sequence,
                    Vec::new(),
                ))?;
            }
            GET_STATE => {
                // MiPCAudio answers the pre-OPEN probe with idle (0), then
                // reports playing (2) or paused (3) after OPEN. Returning
                // idle forever makes HyperOS discard state transitions after
                // a reverse-control notification.
                let mut body = Vec::with_capacity(5);
                body.push(0);
                body.extend_from_slice(
                    &hub.playback_state_for(session_id, remote.ip())
                        .to_be_bytes(),
                );
                tx.send(Outgoing::encrypted(GET_STATE_ACK, frame.sequence, body))?;
            }
            SET_PLAY_SOURCE => {
                // HyperOS publishes the Control Center source context before
                // it accepts receiver-originated key-pause/key-next NOTIFY
                // values. MiPCAudio acknowledges this registration with 0x41.
                tx.send(Outgoing::encrypted(
                    SET_PLAY_SOURCE_ACK,
                    frame.sequence,
                    Vec::new(),
                ))?;
                hub.mark_play_source_registered(session_id);
                events(json!({
                    "event": "play_source",
                    "source": "xiaomi",
                    "context": parse_json_payload(&frame.body),
                }));
            }
            OPEN if frame.encrypted => {
                let url = String::from_utf8_lossy(&frame.body)
                    .trim_matches(char::from(0))
                    .to_owned();
                let (host, port) = parse_wfd_url(&url)?;
                let (keys, key_session_id, key_scope) = if let Some(keys) = mirror_keys.clone() {
                    (Some(keys), Some(session_id), "same_control_session")
                } else if let Some(shared) = hub.stream_keys_for(remote.ip())? {
                    (
                        Some(shared.keys),
                        Some(shared.session_id),
                        "shared_source_address",
                    )
                } else {
                    // TV receivers do not participate in the Xiaomi-account
                    // PC key exchange. HyperOS therefore opens the WFD/RTSP
                    // route directly and sends an unprotected MPEG-TS audio
                    // stream. Requiring SetMirrorKey here incorrectly turns a
                    // valid TV session into an immediate disconnect.
                    (None, None, "tv_unprotected_stream")
                };
                events(json!({
                    "event": "media_key_selected",
                    "protocol": "xiaomi_miplay",
                    "remote": remote.to_string(),
                    "open_session_id": session_id,
                    "key_session_id": key_session_id,
                    "key_scope": key_scope,
                    "key_fingerprint": keys.as_ref().map(StreamKeys::fingerprint),
                    "encrypted_media_expected": keys.is_some(),
                }));
                tx.send(Outgoing::encrypted(
                    OPEN_ACK,
                    frame.sequence,
                    vec![0, 0, 0, 0, 0],
                ))?;
                // Current HyperOS normally requests media info before OPEN.
                // Keep a defensive fallback for older senders that omit the
                // request, while never publishing the same sequence twice.
                if !initial_media_info_notification_sent {
                    let sequence = allocate_notification_sequence(&next_notification_sequence);
                    tx.send(Outgoing::encrypted(
                        NOTIFY,
                        sequence,
                        empty_media_info_notification(),
                    ))?;
                    initial_media_info_notification_sent = true;
                }
                // A background discovery probe is not an active media route.
                // Publish the session to playback controls only after the
                // source explicitly opens a media stream.
                let media_generation = hub.begin_media_session();
                let media_paused = hub.activate(
                    session_id,
                    remote.ip(),
                    tx.clone(),
                    Arc::clone(&next_notification_sequence),
                );
                spawn_rtsp_receiver(
                    host,
                    port,
                    keys,
                    output_device.clone(),
                    media_paused,
                    Arc::clone(&hub.volume_percent),
                    media_generation,
                    Arc::clone(&hub.media_generation),
                    Arc::clone(&events),
                );
                events(json!({
                    "event": "status",
                    "state": "media_opening",
                    "message": format!("正在打开小米妙播媒体流：{host}:{port}"),
                }));
                events(json!({
                    "event": "interconnect_stage",
                    "protocol": "xiaomi_miplay",
                    "stage": InterconnectStage::MediaSessionEstablished.as_str(),
                    "remote": remote.to_string(),
                    "media_generation": media_generation,
                    "playable": true,
                    "route_acceptance": "source_open_command",
                    "vendor_attestation_verified": false,
                }));
            }
            PAUSE => {
                tx.send(Outgoing::encrypted(PAUSE_ACK, frame.sequence, Vec::new()))?;
                if let Some(active_session_id) =
                    hub.active_source_session_id(session_id, remote.ip())
                {
                    hub.observe_playback(active_session_id, true);
                    emit_playback(false, true, &events);
                }
            }
            RESUME => {
                tx.send(Outgoing::encrypted(RESUME_ACK, frame.sequence, Vec::new()))?;
                if let Some(active_session_id) =
                    hub.active_source_session_id(session_id, remote.ip())
                {
                    hub.observe_playback(active_session_id, false);
                    emit_playback(true, true, &events);
                }
            }
            PAUSE_ACK
            | RESUME_ACK
            | PAUSE_MEDIA_PLAYER_ACK
            | RESUME_MEDIA_PLAYER_ACK
            | SEEK_MEDIA_PLAYER_ACK
            | PREVIOUS_MEDIA_PLAYER_ACK
            | NEXT_MEDIA_PLAYER_ACK => {
                events(json!({
                    "event": "media_control_acknowledgement",
                    "protocol": "xiaomi_miplay",
                    "command_id": frame.command,
                    "sequence": frame.sequence,
                    "accepted": false,
                    "reason": "receiver_notify_controls_are_confirmed_by_remote_state",
                    "body_hex": diagnostic_hex(&frame.body),
                }));
            }
            SET_VOLUME => {
                // On iOS the saved receiver level owns startup. An incomplete
                // request or a source that has not opened playback can only
                // synchronize with the current level.
                let percent = if cfg!(target_os = "ios")
                    && (frame.body.len() < 4 || hub.active_source_session_id(session_id, remote.ip()).is_none())
                {
                    hub.volume_percent()
                } else {
                    let percent = decode_volume_percent(&frame.body);
                    hub.volume_percent.store(percent, Ordering::Release);
                    percent
                };
                // MiPCAudio acknowledges SET_VOLUME with an empty body. HyperOS
                // treats this command as a status-only acknowledgement, so the
                // applied value must not be placed in the ACK body.
                tx.send(Outgoing::encrypted(
                    SET_VOLUME_ACK,
                    frame.sequence,
                    encode_set_volume_ack(),
                ))?;
                // HyperOS keeps a separate receiver-volume cache and restores it
                // shortly after a slider gesture unless the receiver publishes
                // the applied value. Keep the ACK first, then mirror MiPCAudio's
                // type-7 big-endian `volume` notification wire format.
                let sequence = allocate_notification_sequence(&next_notification_sequence);
                tx.send(Outgoing::encrypted(
                    NOTIFY,
                    sequence,
                    volume_notification(percent),
                ))?;
                emit_volume(percent, &events);
            }
            SET_MEDIA_INFO => {
                tx.send(Outgoing::encrypted(
                    SET_MEDIA_INFO_ACK,
                    frame.sequence,
                    Vec::new(),
                ))?;
                // Both metadata command families share the same projection.
                // Publish pre-OPEN metadata so consumers can cache it for the session.
                if let Some(event) = hub.project_media_info(session_id, remote.ip(), &frame.body) {
                    events(event);
                }
            }
            GET_MEDIA_INFO => {
                // MiPCAudio does not answer GetMediaInfo with command 0x15.
                // It publishes the receiver's `mediaInfoEx` value through an
                // unsolicited NOTIFY instead.  HyperOS installs the reverse
                // media-control callback while consuming this notification;
                // delaying it until OPEN makes key-pause/key-next/etc. vanish
                // without an acknowledgement on current phones.
                let sequence = allocate_notification_sequence(&next_notification_sequence);
                tx.send(Outgoing::encrypted(
                    NOTIFY,
                    sequence,
                    empty_media_info_notification(),
                ))?;
                hub.mark_reverse_control_ready(session_id);
                initial_media_info_notification_sent = true;
            }
            SET_POSITION => {
                if let Some(active_session_id) =
                    hub.active_source_session_id(session_id, remote.ip())
                    && frame.body.len() >= 8
                {
                    let position_ms = u64::from_be_bytes(frame.body[..8].try_into().unwrap());
                    let (changed, resumed) = hub.observe_position(active_session_id, position_ms);
                    if resumed {
                        emit_playback(true, true, &events);
                    }
                    if changed {
                        events(json!({
                            "event": "progress",
                            "source": "xiaomi",
                            "position_ms": position_ms,
                        }));
                    }
                }
                tx.send(Outgoing::encrypted(
                    SET_POSITION_ACK,
                    frame.sequence,
                    Vec::new(),
                ))?;
            }
            SET_MEDIA_STATE => {
                tx.send(Outgoing::encrypted(
                    SET_MEDIA_STATE_ACK,
                    frame.sequence,
                    Vec::new(),
                ))?;
                if let Some(active_session_id) =
                    hub.active_source_session_id(session_id, remote.ip())
                    && let Some(playing) = decode_playback_state(&frame.body)
                    && hub.observe_media_state(session_id, active_session_id, !playing)
                {
                    emit_playback(playing, true, &events);
                }
            }
            _ => {
                events(json!({
                    "event": "protocol_trace",
                    "direction": "unhandled",
                    "outer_type": frame.outer_type,
                    "command_id": frame.command,
                    "full_command_id":
                        (u16::from(frame.outer_type) << 8) | u16::from(frame.command),
                    "sequence": frame.sequence,
                    "body_hex": hex::encode(&frame.body[..frame.body.len().min(96)]),
                }));
            }
        }
    }
}

fn writer_loop(
    stream: &mut TcpStream,
    receiver: Receiver<Outgoing>,
    key: [u8; 16],
    events: &EventEmitter,
) -> Result<()> {
    let mut cipher = ControlCipher::new(key);
    while let Ok(outgoing) = receiver.recv() {
        let plaintext_body_hex = diagnostic_hex(&outgoing.body);
        let plaintext_body_utf8 = diagnostic_utf8(&outgoing.body);
        let wrapper_key = outgoing.wrapper_key;
        let (default_outer_type, body) = match outgoing.mode {
            WireMode::Raw => (0x00, outgoing.body),
            WireMode::PlainWrapper => (0x14, wrap_payload(outgoing.wrapper_key, &outgoing.body)?),
            WireMode::EncryptedRaw => (0x00, cipher.encrypt(&outgoing.body)?),
            WireMode::EncryptedWrapper => {
                let plain = wrap_payload(outgoing.wrapper_key, &outgoing.body)?;
                // MiPCAudio keeps the outer wrapper marker for SafetyAuth and
                // SafetyAuth_Ack even though their payload is AES encrypted.
                // Sending 0x00 here makes Xiaomi clients reject the receiver
                // during their background compatibility probe.
                (0x14, cipher.encrypt(&plain)?)
            }
        };
        let outer_type = outgoing.outer_type_override.unwrap_or(default_outer_type);
        events(json!({
            "event": "protocol_trace",
            "direction": "out",
            "outer_type": outer_type,
            "command_id": outgoing.command,
            "sequence": outgoing.sequence,
            "body_length": body.len(),
            "encrypted": body.starts_with(&[0x00, 0x07, 0x01, 0xe0]),
            "wrapper_key": if wrapper_key.is_empty() { None } else { Some(wrapper_key) },
            "plaintext_body_hex": plaintext_body_hex,
            "plaintext_body_utf8": plaintext_body_utf8,
            "wire_body_hex": diagnostic_hex(&body),
            "wire_body_hex_truncated": body.len() > DIAGNOSTIC_BYTE_LIMIT,
        }));
        write_frame(
            stream,
            outer_type,
            outgoing.command,
            outgoing.sequence,
            &body,
        )?;
    }
    Ok(())
}

fn is_normal_peer_disconnect(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io_error| {
                matches!(
                    io_error.kind(),
                    ErrorKind::UnexpectedEof
                        | ErrorKind::ConnectionReset
                        | ErrorKind::ConnectionAborted
                        | ErrorKind::TimedOut
                )
            })
    })
}

struct Incoming {
    outer_type: u8,
    command: u8,
    sequence: u32,
    encrypted: bool,
    body: Vec<u8>,
    wire_body_length: usize,
    wire_body_prefix: Vec<u8>,
}

fn read_frame(stream: &mut TcpStream, cipher: &mut ControlCipher) -> Result<Incoming> {
    let mut header = [0_u8; 9];
    stream
        .read_exact(&mut header)
        .context("read MiPlay control header")?;
    if header[0] != 0x24 {
        bail!("invalid MiPlay control header {}", hex::encode(header));
    }
    // Official CmdSource::getCmdData writes the header as:
    //   '$' | command:u16(be) | value_type:u16(be) | length:u32(be)
    // The command high byte is the wrapper namespace (0x00/0x14). Older
    // FusionPlay builds mistook value_type's high byte for a reserved zero and
    // the final two length bytes for the whole length. HyperOS eventually uses
    // value_type 0x0100, at which point that parser terminated a valid session.
    let length = u32::from_be_bytes([header[5], header[6], header[7], header[8]]) as usize;
    if length > MAX_CONTROL_BODY_LENGTH {
        bail!("invalid MiPlay body length {length}");
    }
    let mut body = vec![0_u8; length];
    stream
        .read_exact(&mut body)
        .context("read MiPlay control body")?;
    let wire_body_length = body.len();
    let wire_body_prefix = body[..body.len().min(DIAGNOSTIC_BYTE_LIMIT)].to_vec();
    let encrypted = body.starts_with(&[0x00, 0x07, 0x01, 0xe0]);
    if encrypted {
        body = cipher.decrypt(&body)?;
    } else if header[1] == 0x14 {
        body = unwrap_payload(&body)?.2;
    }
    Ok(Incoming {
        outer_type: header[1],
        command: header[2],
        sequence: u32::from(u16::from_be_bytes([header[3], header[4]])),
        encrypted,
        body,
        wire_body_length,
        wire_body_prefix,
    })
}

const DIAGNOSTIC_BYTE_LIMIT: usize = 512;
const MAX_CONTROL_BODY_LENGTH: usize = 16 * 1024 * 1024;

fn diagnostic_hex(bytes: &[u8]) -> String {
    hex::encode(&bytes[..bytes.len().min(DIAGNOSTIC_BYTE_LIMIT)])
}

fn diagnostic_utf8(bytes: &[u8]) -> String {
    String::from_utf8_lossy(&bytes[..bytes.len().min(DIAGNOSTIC_BYTE_LIMIT)]).into_owned()
}

fn diagnostic_payload(body: &[u8]) -> (Option<String>, Option<u32>, String) {
    if let Ok((key, payload_type, payload)) = unwrap_payload(body) {
        return (Some(key), Some(payload_type), diagnostic_utf8(&payload));
    }
    (None, None, diagnostic_utf8(body))
}

fn write_frame(
    stream: &mut TcpStream,
    outer_type: u8,
    command: u8,
    sequence: u32,
    body: &[u8],
) -> Result<()> {
    if body.len() > MAX_CONTROL_BODY_LENGTH {
        bail!("MiPlay control body is too large: {} bytes", body.len());
    }
    let length = u32::try_from(body.len()).context("MiPlay control body is too large")?;
    let value_type = u16::try_from(sequence).context("MiPlay value type exceeds 16 bits")?;
    let header = [
        0x24,
        outer_type,
        command,
        (value_type >> 8) as u8,
        value_type as u8,
        (length >> 24) as u8,
        (length >> 16) as u8,
        (length >> 8) as u8,
        length as u8,
    ];
    stream.write_all(&header)?;
    stream.write_all(body)?;
    stream.flush().context("flush MiPlay control frame")
}

struct ControlCipher {
    key: [u8; 16],
    iv: [u8; 16],
}

impl ControlCipher {
    fn new(key: [u8; 16]) -> Self {
        Self { key, iv: key }
    }

    fn encrypt(&mut self, plain: &[u8]) -> Result<Vec<u8>> {
        let pad = 16 - (plain.len() % 16);
        let mut padded = Vec::with_capacity(plain.len() + pad);
        padded.extend_from_slice(plain);
        // Xiaomi records the padding length in the safety envelope but fills
        // the AES block tail with zeroes rather than PKCS#7 bytes.  This is
        // covered by a byte-for-byte MiPCAudio capture regression test below.
        padded.resize(plain.len() + pad, 0);
        let encryptor = Encryptor::<Aes128>::new_from_slices(&self.key, &self.iv)
            .context("initialize MiPlay control encryption")?;
        let padded_len = padded.len();
        encryptor
            .encrypt_padded::<NoPadding>(&mut padded, padded_len)
            .map_err(|_| anyhow::anyhow!("encrypt MiPlay control frame"))?;
        self.iv.copy_from_slice(&padded[padded.len() - 16..]);
        let mut output = Vec::with_capacity(9 + padded.len());
        output.extend_from_slice(&[0x00, 0x07, 0x01, 0xe0, pad as u8]);
        // integrityType=1 is Xiaomi's byte-swapped, table-driven CRC-32.
        // MiPlay validates this field before it attempts to decrypt the
        // SafetyAuth payload, so random placeholder bytes make the phone
        // silently close the control socket after sending its challenge.
        output.extend_from_slice(&miplay_integrity(&padded).to_be_bytes());
        output.extend_from_slice(&padded);
        Ok(output)
    }

    fn decrypt(&mut self, body: &[u8]) -> Result<Vec<u8>> {
        if body.len() < 25 || !(body.len() - 9).is_multiple_of(16) {
            bail!("invalid encrypted MiPlay body length {}", body.len());
        }
        let padding = usize::from(body[4]);
        let mut ciphertext = body[9..].to_vec();
        let received_integrity = u32::from_be_bytes(body[5..9].try_into().unwrap());
        let expected_integrity = miplay_integrity(&ciphertext);
        if received_integrity != expected_integrity {
            bail!(
                "MiPlay encrypted-body integrity mismatch: received {received_integrity:08x}, expected {expected_integrity:08x}"
            );
        }
        let next_iv: [u8; 16] = ciphertext[ciphertext.len() - 16..].try_into().unwrap();
        let decryptor = Decryptor::<Aes128>::new_from_slices(&self.key, &self.iv)
            .context("initialize MiPlay control decryption")?;
        decryptor
            .decrypt_padded::<NoPadding>(&mut ciphertext)
            .map_err(|_| anyhow::anyhow!("decrypt MiPlay control frame"))?;
        self.iv = next_iv;
        if padding == 0 || padding > 16 || padding > ciphertext.len() {
            bail!("invalid MiPlay zero-padding length {padding}");
        }
        ciphertext.truncate(ciphertext.len() - padding);
        Ok(ciphertext)
    }
}

/// MiPlay integrityType=1, recovered from MiPCAudio's SafetyDataDeal.
///
/// Its lookup table is the ordinary non-reflected CRC-32 polynomial
/// 0x04c11db7 with every table word byte-swapped. The running value starts at
/// 0xffffffff and is intentionally returned without the usual final XOR.
fn miplay_integrity(bytes: &[u8]) -> u32 {
    let mut value = u32::MAX;
    for byte in bytes {
        let index = (value as u8) ^ byte;
        value = miplay_integrity_table_entry(index) ^ (value >> 8);
    }
    value
}

fn miplay_integrity_table_entry(index: u8) -> u32 {
    let mut value = u32::from(index) << 24;
    for _ in 0..8 {
        value = if value & 0x8000_0000 != 0 {
            (value << 1) ^ 0x04c1_1db7
        } else {
            value << 1
        };
    }
    value.swap_bytes()
}

fn wrap_payload(key: &str, data: &[u8]) -> Result<Vec<u8>> {
    if key.len() > u8::MAX as usize || data.len() > u8::MAX as usize {
        bail!("MiPlay wrapped payload exceeds one-byte length field");
    }
    let mut body = Vec::with_capacity(key.len() + data.len() + 6);
    body.push(key.len() as u8);
    body.extend_from_slice(key.as_bytes());
    body.extend_from_slice(&30_u32.to_le_bytes());
    body.push(data.len() as u8);
    body.extend_from_slice(data);
    Ok(body)
}

fn unwrap_payload(body: &[u8]) -> Result<(String, u32, Vec<u8>)> {
    let key_len = usize::from(*body.first().context("empty MiPlay wrapper")?);
    if body.len() < key_len + 6 {
        bail!("truncated MiPlay wrapper");
    }
    let key = String::from_utf8_lossy(&body[1..1 + key_len]).to_string();
    let data_type = u32::from_le_bytes(body[1 + key_len..5 + key_len].try_into().unwrap());
    let data_len = usize::from(body[5 + key_len]);
    if body.len() < 6 + key_len + data_len {
        bail!("truncated MiPlay wrapped data");
    }
    Ok((
        key,
        data_type,
        body[6 + key_len..6 + key_len + data_len].to_vec(),
    ))
}

fn generate_auth_key(local: SocketAddr, remote: SocketAddr) -> String {
    let value = format!(
        "{}{}{}{}",
        local.ip(),
        local.port(),
        remote.ip(),
        remote.port()
    );
    let mapped: String = value
        .chars()
        .map(|character| {
            if character.is_ascii_digit() {
                char::from_u32(character as u32 + 0x31).unwrap()
            } else {
                character
            }
        })
        .collect();
    hex::encode(Md5::digest(mapped.as_bytes()))
}

fn numeric_device_id(device_id: &str) -> String {
    let digest = Md5::digest(device_id.as_bytes());
    let mut bytes = [0_u8; 8];
    bytes.copy_from_slice(&digest[..8]);
    format!("{:014}", u64::from_be_bytes(bytes) % 100_000_000_000_000)
}

fn hmac_sha256_hex(key: &[u8], message: &[u8]) -> String {
    let mut hmac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts arbitrary keys");
    hmac.update(message);
    hex::encode(hmac.finalize().into_bytes())
}

fn random_hex_32() -> String {
    let mut bytes = [0_u8; 16];
    rand::thread_rng().fill_bytes(&mut bytes);
    hex::encode(bytes)
}

fn parse_json_payload(body: &[u8]) -> Option<Value> {
    let candidate = if body.first().is_some_and(|byte| *byte <= 8) {
        unwrap_payload(body)
            .ok()
            .map(|(_, _, data)| data)
            .unwrap_or_else(|| body.to_vec())
    } else {
        body.to_vec()
    };
    serde_json::from_slice(&candidate).ok()
}

fn parse_wfd_url(value: &str) -> Result<(Ipv4Addr, u16)> {
    let authority = value
        .strip_prefix("wfd://")
        .context("Open URL does not start with wfd://")?
        .split('?')
        .next()
        .unwrap_or("");
    let (host, port) = authority
        .rsplit_once(':')
        .context("Open URL is missing a port")?;
    Ok((
        host.parse().context("parse Open IPv4 address")?,
        port.parse().context("parse Open RTSP port")?,
    ))
}

fn build_device_info(identity: &DeviceIdentity) -> Vec<u8> {
    // Keep a single canonical route identity. Extra aliases such as `miName`,
    // `sn` and `sourceName` make current HyperOS builds retain the Lyra and
    // IDM records as separate routes instead of merging them into one target.
    let device_id = short_device_id(&identity.device_id);
    let device_type = identity.device_type.protocol_value().to_string();
    let entries = [
        ("alonePlayCapacity", "0"),
        ("canAlonePlayCtrl", "0"),
        ("canHeadsetCtrl", "0"),
        ("canRevCtrl", "1"),
        ("channel", ""),
        ("deviceId", device_id.as_str()),
        // Keep the authenticated command session aligned with the category
        // selected by the user and published by `_mi-connect` discovery.
        ("deviceType", device_type.as_str()),
        ("model", identity.model.as_str()),
        ("needAblum", "1"),
        ("needLrc", "1"),
        ("needPos", "1"),
        ("romVersion", ""),
        ("support", "audio"),
    ];
    // MiPCAudio's command-31 payload begins with this value envelope. The
    // Android native command layer consumes it before forwarding the key/value
    // table to DeviceManager.analysisDeviceInfo. Omitting it shifts the table
    // by three bytes, leaving deviceId/deviceType unset and turning the first
    // usable callback into an invalid deviceUpdate instead of deviceFound.
    let mut body = vec![0x00, 0x01, 0x55];
    for (key, value) in entries {
        let key_bytes = key.as_bytes();
        let value_bytes = value.as_bytes();
        body.push(key_bytes.len() as u8);
        body.extend_from_slice(key_bytes);
        body.push(0x0c);
        body.extend_from_slice(&(value_bytes.len() as u16).to_be_bytes());
        body.extend_from_slice(value_bytes);
    }
    body
}

fn short_device_id(device_id: &str) -> String {
    // MiPCAudio uses the same three-character account-scoped identifier in
    // both `_mi-connect idHash` and the post-authentication GetDeviceInfo
    // response.  Keep the normal machine-derived identity for production,
    // while allowing packet-comparison diagnostics to reproduce an observed
    // account identity consistently across both discovery and control.
    if let Ok(value) = std::env::var("FUSIONPLAY_MIPLAY_DIAGNOSTIC_ACCOUNT_ID") {
        let value = value.trim();
        if value.len() == 3
            && value
                .chars()
                .all(|character| character.is_ascii_alphanumeric())
        {
            return value.to_owned();
        }
    }
    if device_id.len() == 3
        && device_id
            .chars()
            .all(|character| character.is_ascii_alphanumeric())
    {
        return device_id.to_owned();
    }
    let hex_digits: String = device_id
        .chars()
        .filter(|character| character.is_ascii_hexdigit())
        .map(|character| character.to_ascii_uppercase())
        .collect();
    if hex_digits.len() >= 8 {
        return hex_digits[hex_digits.len() - 8..].to_owned();
    }
    hex::encode_upper(&Md5::digest(device_id.as_bytes())[..4])
}

fn emit_source_info(body: &[u8], events: &EventEmitter) {
    if let Some(value) = parse_json_payload(body)
        && let Some(name) = value.get("sourceName").and_then(Value::as_str)
    {
        events(json!({
            "event": "source_info",
            "source": "xiaomi",
            "source_name": name,
            "raw": value,
        }));
    }
}

fn json_string_field<'a>(value: &'a Value, names: &[&str]) -> Option<&'a str> {
    names.iter().find_map(|name| {
        value
            .get(*name)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
    })
}

fn json_u64_field(value: &Value, names: &[&str]) -> Option<u64> {
    names.iter().find_map(|name| {
        value.get(*name).and_then(|field| {
            field
                .as_u64()
                .or_else(|| field.as_str().and_then(|text| text.trim().parse().ok()))
        })
    })
}

fn media_info_value(body: &[u8]) -> Option<Value> {
    let value = parse_json_payload(body)?;
    for key in ["mediaInfo", "mediaInfoEx", "metadata"] {
        match value.get(key) {
            Some(Value::Object(nested)) => return Some(Value::Object(nested.clone())),
            Some(Value::String(nested)) => {
                if let Ok(parsed) = serde_json::from_str(nested) {
                    return Some(parsed);
                }
            }
            _ => {}
        }
    }
    Some(value)
}

#[cfg(test)]
fn media_identity(body: &[u8]) -> Option<String> {
    let value = media_info_value(body)?;
    let lyrics = media_lyrics(&value);
    media_track_id(&value, lyrics.as_deref()).0
}

// Lyrics belong to the current media snapshot only. Bound the decoded text
// before forwarding it to platform UIs, and never add it to diagnostic events.
const MAX_LYRICS_BYTES: usize = 256 * 1024;
const MAX_ENCODED_LYRICS_BYTES: usize = MAX_LYRICS_BYTES.div_ceil(3) * 4;

fn media_lyrics(value: &Value) -> Option<String> {
    if let Some(encoded) = json_string_field(value, &["mLrc"]) {
        // HyperOS MediaMetaData.mLrc is Base64-encoded UTF-8, not literal LRC.
        // An invalid encoded value must not become visible as gibberish lyrics.
        if encoded.len() > MAX_ENCODED_LYRICS_BYTES {
            return None;
        }
        let bytes = STANDARD
            .decode(encoded)
            .or_else(|_| STANDARD_NO_PAD.decode(encoded))
            .ok()?;
        if bytes.len() > MAX_LYRICS_BYTES {
            return None;
        }
        let text = String::from_utf8(bytes).ok()?;
        return (!text.trim().is_empty()).then_some(text);
    }
    // Explicit text aliases are used by non-Xiaomi callers. Do not guess that
    // arbitrary untagged text is Base64; valid plain lyrics may look like it.
    json_string_field(value, &["lrc", "lyrics"])
        .filter(|text| text.len() <= MAX_LYRICS_BYTES)
        .map(str::to_owned)
}

/// Read bounded LRC metadata without exposing platform UIs to diagnostic JSON.
pub fn lyric_header<'a>(lyrics: &'a str, key: &str) -> Option<&'a str> {
    if lyrics.len() > MAX_LYRICS_BYTES {
        return None;
    }
    lyrics.lines().find_map(|line| {
        let line = line.trim().trim_start_matches('\u{feff}');
        let tag = line.strip_prefix('[')?.split_once(']')?.0;
        let (name, text) = tag.split_once(':')?;
        (name.eq_ignore_ascii_case(key) && !text.trim().is_empty()).then_some(text.trim())
    })
}

/// Only an exact timed lyric row is a caption. Do not infer from short titles,
/// punctuation, or frequently changing metadata alone.
pub fn is_lyric_caption(title: &str, lyrics: &str) -> bool {
    let title = title.trim();
    if title.is_empty() || lyrics.len() > MAX_LYRICS_BYTES {
        return false;
    }
    lyrics.lines().any(|line| {
        let mut row = line.trim();
        let mut timed = false;
        while let Some(rest) = row.strip_prefix('[') {
            let Some((tag, body)) = rest.split_once(']') else {
                break;
            };
            let Some((minutes, seconds)) = tag.split_once(':') else {
                break;
            };
            if minutes.is_empty()
                || !minutes.bytes().all(|byte| byte.is_ascii_digit())
                || seconds
                    .parse::<f64>()
                    .ok()
                    .is_none_or(|value| !(0.0..60.0).contains(&value))
            {
                break;
            }
            row = body;
            timed = true;
        }
        timed && row.trim() == title
    })
}

fn metadata_identity(title: &str, artist: &str, album: &str) -> Option<String> {
    if title.is_empty() && artist.is_empty() && album.is_empty() {
        return None;
    }
    let mut digest = Sha256::new();
    for part in [title, artist, album] {
        digest.update(part.trim().as_bytes());
        digest.update([0]);
    }
    Some(format!(
        "metadata:{}",
        hex::encode(&digest.finalize()[..16])
    ))
}

fn media_track_id(value: &Value, lyrics: Option<&str>) -> (Option<String>, &'static str) {
    if let Some(id) = json_string_field(value, &["mAudioId", "audioId", "mId", "id", "mediaId"]) {
        return (Some(id.to_owned()), "explicit");
    }
    let title = json_string_field(value, &["mTitle", "title"]).unwrap_or("");
    let artist = json_string_field(value, &["mArtist", "artist"]).unwrap_or("");
    let album = json_string_field(value, &["mAlbum", "album"]).unwrap_or("");
    if let Some(lyrics) = lyrics {
        if let Some(title) = lyric_header(lyrics, "ti") {
            return (
                metadata_identity(
                    title,
                    lyric_header(lyrics, "ar").unwrap_or(artist),
                    lyric_header(lyrics, "al").unwrap_or(album),
                ),
                "lyrics_metadata",
            );
        }
        // A headerless full document is still stable while mTitle is a caption.
        return (
            Some(format!(
                "lyrics:{}",
                hex::encode(&Sha256::digest(lyrics.as_bytes())[..16])
            )),
            "lyrics",
        );
    }
    (metadata_identity(title, artist, album), "metadata")
}

// Match MiPlayMediaSnapshot.TrackId, not a device name, user language, or
// a 64-character ID alone. The desktop source emits this record after OPEN.
// HyperOS can replay obsolete paused snapshots and keeps its existing policy.
fn is_desktop_media(value: &Value) -> bool {
    let (Some(id), Some(source), Some(title), Some(artist), Some(album)) = (
        value["id"].as_str(), value["mSourceName"].as_str(), value["mTitle"].as_str(),
        value["mArtist"].as_str(), value["mAlbum"].as_str(),
    ) else { return false };
    if id.is_empty() {
        return source == "MiPlay Desktop" && title == "System Audio" && artist.is_empty() && album.is_empty();
    }
    id.len() == 64 && id == hex::encode_upper(Sha256::digest([source, title, artist, album].join("\u{1f}")))
}

fn media_info_event(value: Value) -> Value {
    let lyrics = media_lyrics(&value);
    let raw_title = json_string_field(&value, &["mTitle", "title"]).unwrap_or("");
    let raw_artist = json_string_field(&value, &["mArtist", "artist"]).unwrap_or("");
    let raw_album = json_string_field(&value, &["mAlbum", "album"]).unwrap_or("");
    let caption = lyrics
        .as_deref()
        .is_some_and(|lyrics| is_lyric_caption(raw_title, lyrics));
    let title = if caption || raw_title.is_empty() {
        lyrics
            .as_deref()
            .and_then(|lyrics| lyric_header(lyrics, "ti"))
            .unwrap_or("")
    } else {
        raw_title
    };
    let artist = if caption {
        lyrics
            .as_deref()
            .and_then(|lyrics| lyric_header(lyrics, "ar"))
    } else {
        None
    }
    .unwrap_or(raw_artist);
    let album = if caption {
        lyrics
            .as_deref()
            .and_then(|lyrics| lyric_header(lyrics, "al"))
    } else {
        None
    }
    .unwrap_or(raw_album);
    let duration_ms = json_u64_field(
        &value,
        &["mDuration", "duration", "durationMs", "duration_ms"],
    )
    .unwrap_or(0);
    // MediaMetaData.volume is not a receiver-volume notification. HyperOS and
    // several sender apps serialize it as zero when the field is unspecified.
    // Treating that placeholder as authoritative repeatedly muted the native
    // audio gain after connection and after every metadata refresh. Receiver
    // volume is synchronized exclusively through SET_VOLUME / GET_VOLUME.
    // Stable song IDs have precedence. Header metadata/document identity must
    // not vary when a sender uses the current lyric line as its display title.
    let (track_id, track_id_source) = media_track_id(&value, lyrics.as_deref());
    let artwork = json_string_field(
        &value,
        &["mArt", "mCoverUrl", "artwork", "artworkUrl", "coverUrl"],
    )
    .map(|artwork| Value::String(artwork.to_owned()))
    .unwrap_or(Value::Null);
    json!({
        "event": "media_info",
        "source": "xiaomi",
        "track_id": track_id,
        "track_id_source": track_id_source,
        "title_is_lyric": caption,
        "title": title,
        "artist": artist,
        "album": album,
        "raw_title": raw_title,
        "raw_artist": raw_artist,
        "raw_album": raw_album,
        "duration_ms": duration_ms,
        "position_ms": json_u64_field(
            &value,
            &["mPosition", "position", "positionMs", "position_ms"],
        ),
        "artwork": artwork,
        "lyrics_text": lyrics,
        "metadata_change_type": json_u64_field(
            &value,
            &["mMetaChangeType", "metaChangeType"],
        ),
    })
}

#[cfg(test)]
fn emit_media_info(body: &[u8], events: &EventEmitter) {
    if let Some(value) = media_info_value(body) {
        events(media_info_event(value));
    }
}

fn decode_playback_state(body: &[u8]) -> Option<bool> {
    let state = if body.len() == 4 {
        Some(u32::from_be_bytes(body.try_into().ok()?))
    } else if body.len() >= 5 && body[0] == 0 {
        Some(u32::from_be_bytes(body[1..5].try_into().ok()?))
    } else {
        let value = parse_json_payload(body)?;
        ["setState", "state", "mediaState", "playState"]
            .into_iter()
            .find_map(|name| {
                value.get(name).and_then(|field| {
                    field
                        .as_u64()
                        .or_else(|| field.as_str()?.trim().parse().ok())
                })
            })
            .and_then(|state| u32::try_from(state).ok())
    }?;
    match state {
        2 => Some(true),
        3 => Some(false),
        _ => None,
    }
}

fn decode_volume_percent(body: &[u8]) -> u32 {
    if body.len() < 4 {
        return 100;
    }
    i32::from_be_bytes(body[..4].try_into().unwrap()).clamp(0, 100) as u32
}

fn encode_get_volume_ack(percent: u32) -> Vec<u8> {
    let mut body = Vec::with_capacity(5);
    body.push(0);
    body.extend_from_slice(&percent.min(100).to_be_bytes());
    body
}

fn encode_set_volume_ack() -> Vec<u8> {
    Vec::new()
}

fn volume_notification(percent: u32) -> Vec<u8> {
    let mut body = Vec::with_capacity(12);
    body.push(6);
    body.extend_from_slice(b"volume");
    body.push(7);
    body.extend_from_slice(&percent.min(100).to_be_bytes());
    body
}

fn emit_volume(percent: u32, events: &EventEmitter) {
    events(json!({
        "event": "volume",
        "source": "xiaomi",
        "percent": percent.min(100),
    }));
}

fn emit_playback(playing: bool, session_active: bool, events: &EventEmitter) {
    events(json!({
        "event": "playback_state",
        "raw_state": if playing { 2 } else { 3 },
        "playing": playing,
        "session_active": session_active,
    }));
}

#[cfg(test)]
mod tests {
    use super::{
        ControlCipher, ControlHub, DeviceIdentity, FIRST_ENCRYPTED_NOTIFICATION_SEQUENCE,
        GET_MEDIA_INFO, MAX_LYRICS_BYTES, MOBILE_AUDIO_STREAMING_MODE_ACK, MediaAction,
        MediaControlOutcome, NOTIFY, SAFETY_AUTH, SAFETY_AUTH_ACK, SAFETY_INFO, SAFETY_INFO_ACK,
        allocate_notification_sequence, bind_control_listener, build_device_info,
        decode_playback_state, decode_volume_percent, emit_media_info,
        empty_media_info_notification, encode_get_volume_ack, encode_set_volume_ack,
        generate_auth_key, hmac_sha256_hex, media_lyrics, parse_json_payload, parse_wfd_url,
        read_frame, run_session, unwrap_payload, volume_notification, wrap_payload, write_frame,
    };
    use crate::MiPlayDeviceType;
    use crate::media::{EventEmitter, StreamKeys};
    use serde_json::Value;
    use std::io::{ErrorKind, Read};
    use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{Arc, Mutex, mpsc};
    use std::thread;
    use std::time::{Duration, Instant};

    fn control_notification_sequence() -> Arc<AtomicU32> {
        Arc::new(AtomicU32::new(FIRST_ENCRYPTED_NOTIFICATION_SEQUENCE + 1))
    }

    #[test]
    fn occupied_control_port_falls_back_to_a_connectable_listener() {
        let occupied = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let preferred = occupied.local_addr().unwrap().port();
        let fallback = bind_control_listener(Ipv4Addr::LOCALHOST, preferred).unwrap();
        let fallback_address = fallback.local_addr().unwrap();
        assert_ne!(fallback_address.port(), preferred);
        let _client = TcpStream::connect(fallback_address).unwrap();
        let _accepted = fallback.accept().unwrap();
        // The original service is still listening and remains reachable.
        let _original_client = TcpStream::connect(occupied.local_addr().unwrap()).unwrap();
        let _original_accepted = occupied.accept().unwrap();
    }

    #[test]
    fn fallback_control_port_can_be_reused_on_restart() {
        let occupied = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let first =
            bind_control_listener(Ipv4Addr::LOCALHOST, occupied.local_addr().unwrap().port())
                .unwrap();
        let cached_port = first.local_addr().unwrap().port();
        drop(first);
        let restarted = bind_control_listener(Ipv4Addr::LOCALHOST, cached_port).unwrap();
        assert_eq!(restarted.local_addr().unwrap().port(), cached_port);
        let _client = TcpStream::connect(restarted.local_addr().unwrap()).unwrap();
        let _accepted = restarted.accept().unwrap();
    }

    #[test]
    fn available_control_port_is_preserved() {
        let reservation = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let preferred = reservation.local_addr().unwrap().port();
        drop(reservation);
        let listener = bind_control_listener(Ipv4Addr::LOCALHOST, preferred).unwrap();
        assert_eq!(listener.local_addr().unwrap().port(), preferred);
    }

    #[test]
    fn shutting_down_control_hub_closes_registered_sessions() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();

        let hub = ControlHub::new(Arc::new(AtomicU32::new(100)));
        let generation = hub.media_generation.load(Ordering::Acquire);
        hub.register_session(1, &server).unwrap();
        hub.shutdown_sessions();

        assert!(hub.sessions.lock().unwrap().is_empty());
        assert!(hub.media_generation.load(Ordering::Acquire) > generation);
        let mut byte = [0u8; 1];
        match client.read(&mut byte) {
            Ok(0) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::ConnectionAborted | ErrorKind::ConnectionReset
                ) => {}
            result => panic!("MiPlay peer should observe immediate disconnect, got {result:?}"),
        }
    }

    #[test]
    fn receiver_volume_can_be_set_before_a_source_connects() {
        let volume = Arc::new(AtomicU32::new(100));
        let hub = ControlHub::new(Arc::clone(&volume));
        hub.set_volume(23).unwrap();
        assert_eq!(volume.load(Ordering::Acquire), 23);
        hub.set_volume(0).unwrap();
        assert_eq!(volume.load(Ordering::Acquire), 0);
    }

    #[test]
    fn receiver_volume_is_sent_to_the_active_source_and_committed() {
        let stored_volume = Arc::new(AtomicU32::new(100));
        let hub = ControlHub::new(Arc::clone(&stored_volume));
        let (sender, receiver) = mpsc::channel();
        let sequence = control_notification_sequence();
        hub.activate(
            7,
            "127.0.0.1".parse().unwrap(),
            sender,
            Arc::clone(&sequence),
        );

        hub.set_volume(42).unwrap();

        let outgoing = receiver.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(outgoing.command, NOTIFY);
        assert_eq!(outgoing.sequence, FIRST_ENCRYPTED_NOTIFICATION_SEQUENCE + 1);
        assert_eq!(outgoing.body, volume_notification(42));
        assert_eq!(stored_volume.load(Ordering::Acquire), 42);
    }

    #[test]
    fn reverse_controls_use_mobile_audio_mode_and_unique_sequences() {
        assert_eq!(MOBILE_AUDIO_STREAMING_MODE_ACK, [0, 0, 0, 0, 1]);

        let sequence = AtomicU32::new(FIRST_ENCRYPTED_NOTIFICATION_SEQUENCE);
        assert_eq!(allocate_notification_sequence(&sequence), 8);
        assert_eq!(allocate_notification_sequence(&sequence), 9);
        assert_eq!(allocate_notification_sequence(&sequence), 10);
    }

    #[test]
    fn matches_captured_gen_auth_key() {
        let local: SocketAddr = "192.168.31.128:8899".parse().unwrap();
        let remote: SocketAddr = "192.168.31.207:49668".parse().unwrap();
        assert_eq!(
            generate_auth_key(local, remote),
            "b0175093fe7e51f8ac3cdeb42cd9f513"
        );
    }

    #[test]
    fn wrapper_matches_wire_shape() {
        let body = wrap_payload("cmd", br#"{"ok":true}"#).unwrap();
        let (key, kind, data) = unwrap_payload(&body).unwrap();
        assert_eq!(key, "cmd");
        assert_eq!(kind, 30);
        assert_eq!(data, br#"{"ok":true}"#);
    }

    #[test]
    fn stream_keys_are_shared_between_control_sessions_from_the_same_source() {
        let hub = ControlHub::new(Arc::new(AtomicU32::new(100)));
        let source = "192.168.31.220".parse().unwrap();
        let keys =
            StreamKeys::from_strings("1234567890abcdef", "0123456789abcdef", "fedcba9876543210")
                .unwrap();

        hub.remember_stream_keys(source, 41, keys.clone()).unwrap();
        let shared = hub.stream_keys_for(source).unwrap().unwrap();

        assert_eq!(shared.session_id, 41);
        assert_eq!(shared.keys.fingerprint(), keys.fingerprint());
        assert!(
            hub.stream_keys_for("192.168.31.221".parse().unwrap())
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn companion_control_sessions_share_the_active_phone_source() {
        let hub = ControlHub::new(Arc::new(AtomicU32::new(100)));
        let source: std::net::IpAddr = "192.168.31.207".parse().unwrap();
        let other_source: std::net::IpAddr = "192.168.31.220".parse().unwrap();
        let (outgoing_sender, _outgoing_receiver) = std::sync::mpsc::channel();

        assert_eq!(hub.playback_state_for(42, source), 0);
        let paused = hub.activate(41, source, outgoing_sender, control_notification_sequence());

        assert_eq!(hub.active_source_session_id(41, source), Some(41));
        assert_eq!(hub.active_source_session_id(42, source), Some(41));
        assert_eq!(hub.active_source_session_id(42, other_source), None);
        assert_eq!(hub.playback_state_for(42, source), 2);
        paused.set_paused(true);
        assert_eq!(hub.playback_state_for(42, source), 3);
    }

    #[test]
    fn reverse_controls_use_the_companion_route_that_registered_the_callback() {
        let hub = ControlHub::new(Arc::new(AtomicU32::new(100)));
        let source = "192.168.31.207".parse().unwrap();
        let (media_sender, media_receiver) = std::sync::mpsc::channel();
        hub.activate(41, source, media_sender, control_notification_sequence());

        let (companion_sender, companion_receiver) = std::sync::mpsc::channel();
        hub.register_control_route(42, source, companion_sender, Arc::new(AtomicU32::new(21)));
        hub.mark_play_source_registered(42);
        hub.mark_reverse_control_ready(42);

        hub.send_confirmed(MediaAction::Pause, Duration::ZERO)
            .unwrap();

        assert!(media_receiver.try_recv().is_err());
        let pause = companion_receiver.try_recv().unwrap();
        assert_eq!(pause.command, NOTIFY);
        assert_eq!(pause.sequence, 21);
        assert_eq!(pause.body, b"\x09key-pause\x00\x01");
    }

    #[test]
    fn disconnected_companion_route_falls_back_to_the_media_session() {
        let hub = ControlHub::new(Arc::new(AtomicU32::new(100)));
        let source = "192.168.31.207".parse().unwrap();
        let (media_sender, media_receiver) = std::sync::mpsc::channel();
        hub.activate(41, source, media_sender, control_notification_sequence());

        let (companion_sender, _companion_receiver) = std::sync::mpsc::channel();
        hub.register_control_route(42, source, companion_sender, Arc::new(AtomicU32::new(21)));
        hub.mark_reverse_control_ready(42);
        hub.deactivate(42);

        hub.send_confirmed(MediaAction::Pause, Duration::ZERO)
            .unwrap();

        let pause = media_receiver.try_recv().unwrap();
        assert_eq!(pause.command, NOTIFY);
        assert_eq!(pause.sequence, 9);
        assert_eq!(pause.body, b"\x09key-pause\x00\x01");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn desktop_transport_waits_for_source_playback_and_never_implicitly_mutes() {
        let hub = ControlHub::new(Arc::new(AtomicU32::new(100)));
        let source = Ipv4Addr::LOCALHOST.into();
        let (sender, frames) = mpsc::channel();
        let gate = hub.activate(41, source, sender, control_notification_sequence());
        use sha2::Digest;
        let metadata = serde_json::to_vec(&serde_json::json!({
            "mSourceName": "Example Player", "mTitle": "Song", "mArtist": "Artist", "mAlbum": "",
            "id": hex::encode_upper(sha2::Sha256::digest(b"Example Player\x1fSong\x1fArtist\x1f")),
            "mDeviceState": 2, "mPosition": 1000
        })).unwrap();
        hub.project_media_info(42, source, &metadata).unwrap();
        assert!(!hub.uses_reported_playback_state(), "a probe cannot reclassify the active session");
        hub.project_media_info(41, source, &metadata).unwrap();
        assert!(hub.uses_reported_playback_state());
        let (probe, probe_frames) = mpsc::channel();
        hub.register_control_route(42, source, probe, control_notification_sequence());
        hub.mark_reverse_control_ready(42);
        for (action, key) in [(MediaAction::Next, b"\x08key-next\x00\x01"), (MediaAction::Previous, b"\x08key-prev\x00\x01")] {
            let result = hub.send_confirmed(action, Duration::ZERO).unwrap();
            assert!(result.dispatched && !result.confirmed);
            assert_eq!(frames.try_recv().unwrap().body, key);
            assert!(frames.try_recv().is_err());
        }
        assert!(probe_frames.try_recv().is_err());
        let outcome = hub.send_confirmed(MediaAction::Pause, Duration::ZERO).unwrap();
        assert!(outcome.dispatched && !outcome.confirmed);
        assert_eq!(frames.try_recv().unwrap().body, b"\x09key-pause\x00\x01");
        assert!(!gate.is_paused());
        assert!(!hub.observe_media_state(42, 41, true));
        assert!(!gate.is_paused());
        // A late, genuine transition still updates playback after the request timeout.
        assert!(hub.observe_media_state(41, 41, true));
        assert!(gate.is_paused());
        for (action, paused) in [(MediaAction::Resume, false), (MediaAction::Pause, true)] {
            let worker_hub = hub.clone();
            let worker = thread::spawn(move || worker_hub.send_confirmed(action, Duration::from_secs(2)).unwrap());
            let frame = frames.recv_timeout(Duration::from_secs(1)).unwrap();
            assert_eq!(frame.command, NOTIFY);
            assert_ne!(gate.is_paused(), paused, "queueing a command must not change output");
            assert!(hub.observe_media_state(41, 41, paused));
            assert!(worker.join().unwrap().confirmed);
            assert_eq!(gate.is_paused(), paused);
        }
        let (replacement, _) = mpsc::channel();
        let other = hub.activate(43, source, replacement, control_notification_sequence());
        hub.project_media_info(43, source, br#"{"mSourceName":"Phone","mTitle":"Song","mArtist":"Artist","mAlbum":"","id":"unrelated"}"#).unwrap();
        assert!(!hub.uses_reported_playback_state());
        assert!(!hub.observe_media_state(43, 43, true));
        assert!(!other.is_paused());
    }

    #[test]
    fn restored_paused_snapshot_cannot_mute_an_active_session() {
        let hub = ControlHub::new(Arc::new(AtomicU32::new(100)));
        let source = "192.168.31.207".parse().unwrap();
        let (outgoing_sender, _outgoing_receiver) = std::sync::mpsc::channel();
        let paused = hub.activate(41, source, outgoing_sender, control_notification_sequence());

        assert!(!hub.observe_playback_snapshot(41, true));
        assert!(!paused.is_paused());
        assert_eq!(hub.playback_state_for(41, source), 2);

        assert!(hub.observe_playback(41, true));
        assert!(paused.is_paused());
        assert_eq!(hub.playback_state_for(41, source), 3);

        // A cached playing snapshot can race with the pause in the opposite
        // direction too. It must not reopen the gate during settling.
        assert!(!hub.observe_playback_snapshot(41, false));
        assert!(paused.is_paused());

        assert!(hub.observe_playback(41, false));
        assert!(!paused.is_paused());
    }

    #[test]
    fn replacement_media_session_gets_an_isolated_pause_gate() {
        let hub = ControlHub::new(Arc::new(AtomicU32::new(100)));
        let source = "192.168.31.207".parse().unwrap();
        let (first_sender, _first_receiver) = std::sync::mpsc::channel();
        let first_paused = hub.activate(41, source, first_sender, control_notification_sequence());
        first_paused.set_paused(true);

        let (second_sender, _second_receiver) = std::sync::mpsc::channel();
        let second_paused =
            hub.activate(41, source, second_sender, control_notification_sequence());

        assert!(first_paused.is_paused());
        assert!(!second_paused.is_paused());
        assert_eq!(hub.playback_state_for(41, source), 2);
    }

    #[test]
    fn receiver_output_suspension_survives_media_session_replacement() {
        let hub = ControlHub::new(Arc::new(AtomicU32::new(100)));
        let source = "192.168.31.207".parse().unwrap();
        let (first_sender, _first_receiver) = std::sync::mpsc::channel();
        let first_gate = hub.activate(41, source, first_sender, control_notification_sequence());

        hub.suspend_output();
        assert!(first_gate.is_paused());
        assert!(!first_gate.is_source_paused());

        let (replacement_sender, _replacement_receiver) = std::sync::mpsc::channel();
        let replacement_gate = hub.activate(
            42,
            source,
            replacement_sender,
            control_notification_sequence(),
        );
        replacement_gate.set_paused(false);

        assert!(replacement_gate.is_paused());
        assert!(!replacement_gate.is_source_paused());

        hub.resume_output();
        assert!(!replacement_gate.is_paused());
    }

    #[test]
    fn releasing_output_ownership_preserves_a_source_side_pause() {
        let hub = ControlHub::new(Arc::new(AtomicU32::new(100)));
        let source = "192.168.31.207".parse().unwrap();
        let (sender, _receiver) = std::sync::mpsc::channel();
        let gate = hub.activate(41, source, sender, control_notification_sequence());
        gate.set_paused(true);

        hub.suspend_output();
        hub.resume_output();

        assert!(gate.is_paused());
        assert!(gate.is_source_paused());
    }

    #[test]
    fn media_controls_use_receiver_notify_keys_and_project_dispatched_state() {
        let hub = ControlHub::new(Arc::new(AtomicU32::new(100)));
        let (outgoing_sender, outgoing_receiver) = std::sync::mpsc::channel();
        let paused = hub.activate(
            7,
            "192.168.31.207".parse().unwrap(),
            outgoing_sender,
            control_notification_sequence(),
        );

        hub.send_confirmed(MediaAction::Toggle, Duration::ZERO)
            .unwrap();
        let pause = outgoing_receiver.try_recv().unwrap();
        assert_eq!(pause.command, NOTIFY);
        assert_eq!(pause.sequence, 9);
        assert_eq!(pause.body, b"\x09key-pause\x00\x01");
        assert!(paused.is_paused());

        // HyperOS does not always echo PAUSE after applying key-pause. The
        // projected state must therefore make the next toggle send resume;
        // subsequent source frames remain authoritative and can reconcile it.
        hub.send_confirmed(MediaAction::Toggle, Duration::ZERO)
            .unwrap();
        let resume = outgoing_receiver.try_recv().unwrap();
        assert_eq!(resume.command, NOTIFY);
        assert_eq!(resume.sequence, 10);
        assert_eq!(resume.body, b"\x0akey-resume\x00\x01");
        assert!(!paused.is_paused());

        hub.send_confirmed(MediaAction::Seek(123_456), Duration::ZERO)
            .unwrap();
        let seek = outgoing_receiver.try_recv().unwrap();
        assert_eq!(seek.command, NOTIFY);
        assert_eq!(seek.sequence, 11);
        assert_eq!(seek.body, b"\x08key-seek\x09\x00\x00\x00\x00\x00\x01\xe2@");

        hub.send_confirmed(MediaAction::Previous, Duration::ZERO)
            .unwrap();
        let previous = outgoing_receiver.try_recv().unwrap();
        assert_eq!(previous.command, NOTIFY);
        assert_eq!(previous.sequence, 12);
        assert_eq!(previous.body, b"\x08key-prev\x00\x01");

        hub.send_confirmed(MediaAction::Next, Duration::ZERO)
            .unwrap();
        let next = outgoing_receiver.try_recv().unwrap();
        assert_eq!(next.command, NOTIFY);
        assert_eq!(next.sequence, 13);
        assert_eq!(next.body, b"\x08key-next\x00\x01");
    }

    fn seek_confirmation_fixture() -> (ControlHub, mpsc::Receiver<super::Outgoing>) {
        let hub = ControlHub::new(Arc::new(AtomicU32::new(100)));
        let (sender, receiver) = mpsc::channel();
        hub.activate(
            17,
            "127.0.0.1".parse().unwrap(),
            sender,
            control_notification_sequence(),
        );
        hub.project_media_info(
            17,
            Ipv4Addr::LOCALHOST.into(),
            br#"{"mAudioId":"track-a","mTitle":"Song A"}"#,
        );
        hub.observe_position(17, 1_000);
        (hub, receiver)
    }

    #[test]
    fn seek_confirmation_requires_the_same_session_and_current_track_position() {
        let (hub, outgoing) = seek_confirmation_fixture();
        let dispatched = hub.clone();
        let worker = thread::spawn(move || {
            dispatched
                .send_confirmed(MediaAction::Seek(123_456), Duration::from_secs(1))
                .unwrap()
        });
        let frame = outgoing.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(frame.command, NOTIFY);
        assert_eq!(frame.body, b"\x08key-seek\x09\x00\x00\x00\x00\x00\x01\xe2@");
        // Merely dispatching a request cannot project a fabricated position.
        assert_eq!(
            hub.remote_effects.lock().unwrap().last_position,
            Some((17, 1_000))
        );
        hub.observe_position(99, 123_456);
        assert_eq!(hub.remote_effects.lock().unwrap().pending.len(), 1);
        hub.observe_position(17, 123_456);
        assert_eq!(
            worker.join().unwrap(),
            MediaControlOutcome {
                dispatched: true,
                confirmed: true
            }
        );
        assert!(hub.remote_effects.lock().unwrap().pending.is_empty());
    }

    #[test]
    fn seek_confirmation_cannot_be_satisfied_by_a_different_track_at_the_target() {
        let (hub, outgoing) = seek_confirmation_fixture();
        let dispatched = hub.clone();
        let worker = thread::spawn(move || {
            dispatched
                .send_confirmed(MediaAction::Seek(12_345), Duration::from_millis(150))
                .unwrap()
        });
        outgoing.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(hub.remote_effects.lock().unwrap().pending.len(), 1);
        hub.project_media_info(17, Ipv4Addr::LOCALHOST.into(), br#"{"mAudioId":"track-b","mTitle":"Song B"}"#);
        hub.observe_position(17, 12_345);
        // Before this regression fix, that new track's matching position drained
        // the old seek and falsely reported confirmation immediately.
        assert_eq!(hub.remote_effects.lock().unwrap().pending.len(), 1);
        assert_eq!(
            worker.join().unwrap(),
            MediaControlOutcome {
                dispatched: true,
                confirmed: false
            }
        );
        assert!(hub.remote_effects.lock().unwrap().pending.is_empty());
    }

    #[test]
    fn seek_timeout_reports_dispatched_without_faking_confirmation_or_position() {
        let (hub, outgoing) = seek_confirmation_fixture();
        let outcome = hub
            .send_confirmed(MediaAction::Seek(20_000), Duration::from_millis(10))
            .unwrap();
        assert_eq!(
            outcome,
            MediaControlOutcome {
                dispatched: true,
                confirmed: false
            }
        );
        assert_eq!(outgoing.try_iter().count(), 1);
        let effects = hub.remote_effects.lock().unwrap();
        assert_eq!(effects.last_position, Some((17, 1_000)));
        assert!(effects.pending.is_empty());
    }

    #[test]
    fn paused_seek_position_jump_does_not_resume_but_later_progress_still_can() {
        let (hub, outgoing) = seek_confirmation_fixture();
        let paused = hub
            .active
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .playback_gate
            .clone();
        assert!(hub.observe_playback(17, true));
        // Exercise a genuinely settled pause; the existing 1.5s stale-position
        // guard must not accidentally make this regression test pass by itself.
        thread::sleep(Duration::from_millis(1510));
        let dispatched = hub.clone();
        let worker = thread::spawn(move || {
            dispatched
                .send_confirmed(MediaAction::Seek(20_000), Duration::from_secs(1))
                .unwrap()
        });
        outgoing.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(hub.observe_position(17, 20_000), (true, false));
        assert!(paused.is_paused());
        assert_eq!(
            worker.join().unwrap(),
            MediaControlOutcome {
                dispatched: true,
                confirmed: true
            }
        );
        assert_eq!(hub.observe_position(17, 21_000), (true, true));
        assert!(!paused.is_paused());
    }

    #[test]
    fn paused_seek_late_target_after_timeout_does_not_resume_playback() {
        let (hub, outgoing) = seek_confirmation_fixture();
        let paused = hub
            .active
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .playback_gate
            .clone();
        assert!(hub.observe_playback(17, true));
        thread::sleep(Duration::from_millis(1510));
        let outcome = hub
            .send_confirmed(MediaAction::Seek(20_000), Duration::ZERO)
            .unwrap();
        assert_eq!(
            outcome,
            MediaControlOutcome {
                dispatched: true,
                confirmed: false
            }
        );
        assert_eq!(outgoing.try_iter().count(), 1);
        assert!(hub.remote_effects.lock().unwrap().pending.is_empty());
        // No pending confirmation remains. The one-shot attribution still knows
        // this target jump came from our seek rather than source-side Resume.
        assert_eq!(hub.observe_position(17, 20_000), (true, false));
        assert!(paused.is_paused());
        assert!(
            hub.remote_effects
                .lock()
                .unwrap()
                .recent_seek_jumps
                .is_empty()
        );
        assert_eq!(hub.observe_position(17, 21_000), (true, true));
        assert!(!paused.is_paused());
    }

    #[test]
    fn expired_seek_jump_attribution_does_not_block_normal_position_resume() {
        let (hub, _outgoing) = seek_confirmation_fixture();
        assert!(hub.observe_playback(17, true));
        thread::sleep(Duration::from_millis(1510));
        hub.send_confirmed(MediaAction::Seek(20_000), Duration::ZERO)
            .unwrap();
        {
            let mut effects = hub.remote_effects.lock().unwrap();
            for seek in &mut effects.recent_seek_jumps {
                seek.sent_at =
                    Instant::now() - super::SEEK_JUMP_GUARD_WINDOW - Duration::from_secs(1);
            }
        }
        assert_eq!(hub.observe_position(17, 20_000), (true, true));
        assert!(
            hub.remote_effects
                .lock()
                .unwrap()
                .recent_seek_jumps
                .is_empty()
        );
    }

    #[test]
    fn paused_short_seek_duplicate_position_cannot_consume_the_late_jump_guard() {
        let (hub, _outgoing) = seek_confirmation_fixture();
        assert!(hub.observe_playback(17, true));
        thread::sleep(Duration::from_millis(1510));
        hub.send_confirmed(MediaAction::Seek(2_500), Duration::ZERO)
            .unwrap();
        // The ordinary pre-seek position is inside the protocol's 2s tolerance,
        // but repeating it is not the seek result and must not use up attribution.
        assert_eq!(hub.observe_position(17, 1_000), (false, false));
        assert_eq!(hub.observe_position(17, 2_500), (true, false));
        assert_eq!(hub.observe_position(17, 3_500), (true, true));
    }

    #[test]
    fn rapid_duplicate_pause_is_a_noop_after_the_first_dispatch() {
        let hub = ControlHub::new(Arc::new(AtomicU32::new(100)));
        let (outgoing_sender, outgoing_receiver) = std::sync::mpsc::channel();
        hub.activate(
            7,
            "192.168.31.207".parse().unwrap(),
            outgoing_sender,
            control_notification_sequence(),
        );

        let first = hub
            .send_confirmed(MediaAction::Pause, Duration::ZERO)
            .unwrap();
        let second = hub
            .send_confirmed(MediaAction::Pause, Duration::ZERO)
            .unwrap();

        assert_eq!(
            first,
            MediaControlOutcome {
                dispatched: true,
                confirmed: false
            }
        );
        assert_eq!(
            second,
            MediaControlOutcome {
                dispatched: false,
                confirmed: true
            }
        );
        assert_eq!(outgoing_receiver.try_iter().count(), 1);
    }

    #[test]
    fn explicit_pause_is_a_confirmed_noop_after_remote_pause() {
        let hub = ControlHub::new(Arc::new(AtomicU32::new(100)));
        let (outgoing_sender, outgoing_receiver) = std::sync::mpsc::channel();
        hub.activate(
            7,
            "192.168.31.207".parse().unwrap(),
            outgoing_sender,
            control_notification_sequence(),
        );
        assert!(hub.observe_playback(7, true));

        let outcome = hub
            .send_confirmed(MediaAction::Pause, Duration::ZERO)
            .unwrap();

        assert_eq!(
            outcome,
            MediaControlOutcome {
                dispatched: false,
                confirmed: true
            }
        );
        assert!(outgoing_receiver.try_recv().is_err());
    }

    #[test]
    fn get_media_info_notification_matches_captured_mipcaudio_media_info_ex() {
        assert_eq!(
            empty_media_info_notification(),
            hex::decode("0b6d65646961496e666f4578160000000c066d5469746c651400000000").unwrap(),
        );
    }

    #[test]
    fn duplicate_position_frames_are_not_republished_to_the_ui() {
        let hub = ControlHub::new(Arc::new(AtomicU32::new(100)));
        let (outgoing_sender, _outgoing_receiver) = std::sync::mpsc::channel();
        hub.activate(
            17,
            "192.168.31.207".parse().unwrap(),
            outgoing_sender,
            control_notification_sequence(),
        );

        assert_eq!(hub.observe_position(17, 42_000), (true, false));
        assert_eq!(hub.observe_position(17, 42_000), (false, false));
        assert_eq!(hub.observe_position(17, 42_500), (true, false));
    }

    #[test]
    fn advancing_source_position_cannot_cancel_a_recent_pause() {
        let hub = ControlHub::new(Arc::new(AtomicU32::new(100)));
        let source = "192.168.31.207".parse().unwrap();
        let (outgoing_sender, _outgoing_receiver) = std::sync::mpsc::channel();
        let paused = hub.activate(17, source, outgoing_sender, control_notification_sequence());
        assert!(hub.observe_playback(17, true));

        assert_eq!(hub.observe_position(17, 42_000), (true, false));
        assert!(paused.is_paused());
        assert_eq!(hub.observe_position(17, 43_000), (true, false));
        assert!(paused.is_paused());
        assert_eq!(hub.playback_state_for(17, source), 3);

        assert!(hub.observe_playback(17, false));
        assert!(!paused.is_paused());
        assert_eq!(hub.playback_state_for(17, source), 2);
    }

    #[test]
    fn device_info_reports_the_selected_device_type() {
        let identity = DeviceIdentity {
            device_id: "A0-36-BC-25-05-43".to_owned(),
            device_name: "FusionPlay".to_owned(),
            model: "Android TV".to_owned(),
            platform: "Android".to_owned(),
            device_type: MiPlayDeviceType::Television,
        };
        let body = build_device_info(&identity);
        let mut entries = std::collections::BTreeMap::new();
        assert_eq!(&body[..3], &[0x00, 0x01, 0x55]);
        let mut offset = 3;
        while offset < body.len() {
            let key_length = usize::from(body[offset]);
            offset += 1;
            let key = String::from_utf8(body[offset..offset + key_length].to_vec()).unwrap();
            offset += key_length;
            assert_eq!(body[offset], 0x0c);
            offset += 1;
            let value_length = u16::from_be_bytes(body[offset..offset + 2].try_into().unwrap());
            offset += 2;
            let value_length = usize::from(value_length);
            let value = String::from_utf8(body[offset..offset + value_length].to_vec()).unwrap();
            offset += value_length;
            entries.insert(key, value);
        }
        assert_eq!(entries["deviceId"], "BC250543");
        assert_eq!(entries["deviceType"], "2");
        assert_eq!(entries["model"], "Android TV");
        assert_eq!(entries["canAlonePlayCtrl"], "0");
        assert_eq!(entries["canHeadsetCtrl"], "0");
        assert_eq!(entries["canRevCtrl"], "1");
        assert_eq!(entries["needLrc"], "1");
        assert_eq!(entries["romVersion"], "");
        assert_eq!(entries["support"], "audio");
        assert_eq!(entries.len(), 13);
    }

    #[test]
    fn control_device_info_preserves_mi_connect_short_id() {
        let identity = DeviceIdentity {
            device_id: "sly".to_owned(),
            device_name: "ASUS".to_owned(),
            model: "Windows PC".to_owned(),
            platform: "Windows".to_owned(),
            device_type: MiPlayDeviceType::Television,
        };
        let body = build_device_info(&identity);

        assert!(
            body.windows(b"deviceId\x0c\x00\x03sly".len())
                .any(|window| { window == b"deviceId\x0c\x00\x03sly" })
        );
        assert!(
            body.windows(b"deviceType\x0c\x00\x012".len())
                .any(|window| { window == b"deviceType\x0c\x00\x012" })
        );
    }

    #[test]
    fn command_session_reports_every_user_selectable_device_type() {
        for device_type in [
            MiPlayDeviceType::Vehicle,
            MiPlayDeviceType::Television,
            MiPlayDeviceType::Tablet,
            MiPlayDeviceType::Speaker,
            MiPlayDeviceType::DisplaySpeaker,
        ] {
            let identity = DeviceIdentity {
                device_id: "sly".to_owned(),
                device_name: "FusionPlay".to_owned(),
                model: device_type.model_name().to_owned(),
                platform: "Android".to_owned(),
                device_type,
            };
            let body = build_device_info(&identity);
            let value = identity.device_type.protocol_value().to_string();
            let mut expected = b"deviceType\x0c".to_vec();
            expected.extend_from_slice(&(value.len() as u16).to_be_bytes());
            expected.extend_from_slice(value.as_bytes());
            assert!(
                body.windows(expected.len())
                    .any(|window| window == expected),
                "command session did not report picker type {device_type:?}",
            );
        }
    }

    #[test]
    fn control_cipher_uses_independent_chained_state() {
        let key = *b"b0175093fe7e51f8";
        let mut sender = ControlCipher::new(key);
        let mut receiver = ControlCipher::new(key);
        for value in [b"first".as_slice(), b"a longer second value".as_slice()] {
            let encrypted = sender.encrypt(value).unwrap();
            assert_eq!(receiver.decrypt(&encrypted).unwrap(), value);
        }
    }

    #[test]
    fn control_header_supports_full_value_type_and_u32_length() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let mut client = TcpStream::connect(address).unwrap();
        let (mut server, _) = listener.accept().unwrap();
        let body = vec![0x5a; 70_000];
        let expected = body.clone();
        let writer = thread::spawn(move || {
            write_frame(&mut server, 0x00, super::SET_POSITION, 0x0100, &body).unwrap();
        });

        let mut cipher = ControlCipher::new(*b"0123456789abcdef");
        let frame = read_frame(&mut client, &mut cipher).unwrap();
        writer.join().unwrap();

        assert_eq!(frame.outer_type, 0x00);
        assert_eq!(frame.command, super::SET_POSITION);
        assert_eq!(frame.sequence, 0x0100);
        assert_eq!(frame.body, expected);
    }

    #[test]
    fn encrypted_auth_frames_match_captured_mipcaudio_bytes() {
        let key = *b"b0175093fe7e51f8";
        let mut cipher = ControlCipher::new(key);
        let auth = b"{\n\t\"authMsg\": \"a36d6fd57705e13323c23db0e8a5347c\" \n} \n";
        let encrypted_auth = cipher.encrypt(&wrap_payload("cmd", auth).unwrap()).unwrap();
        assert_eq!(&encrypted_auth[..5], &[0x00, 0x07, 0x01, 0xe0, 0x02]);
        assert_eq!(&encrypted_auth[5..9], &[0x98, 0xa7, 0xb4, 0xd3]);
        assert_eq!(
            &encrypted_auth[9..],
            hex::decode(concat!(
                "35105d15b265cb733b043fca060ebd32bc490d86f63d3f00",
                "0e225b893c09e9c12af0f54fb686032a931ea9a2c8d09420",
                "b3a2a88a2e767964fef89395ca9b65c7"
            ))
            .unwrap()
        );

        let ack = b"{\n\t\"authMsgAck\": \"a8b39976c4609052116bcda6ace3211beb0cf14f2b19065cac9397d8d9073934\",\n\t\"result\": \"0\" \n} \n";
        let encrypted_ack = cipher.encrypt(&wrap_payload("ack", ack).unwrap()).unwrap();
        assert_eq!(&encrypted_ack[..5], &[0x00, 0x07, 0x01, 0xe0, 0x0f]);
        assert_eq!(&encrypted_ack[5..9], &[0xd8, 0x22, 0x1c, 0x81]);
        assert_eq!(
            &encrypted_ack[9..],
            hex::decode(concat!(
                "9d8ff72441d16e76e8dbde0169ce9f8bd9dcdff2d2ab69",
                "b3a6e78171efbe463aec933bc3ec5334df87c6f634171618",
                "b5947c071ed477350e8779d595db54d845cf141050cfaacd",
                "99c2bf5b8bd220c7cbcb29cf877ef1a49beb89478fd7d2f",
                "d367f038d8cf86228b03b9cd396ca29f0024741916693f89",
                "b176314f89aedb6690a"
            ))
            .unwrap()
        );
    }

    #[test]
    fn mutual_authentication_uses_captured_mipcaudio_order() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let mut client = TcpStream::connect(address).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let (server, _) = listener.accept().unwrap();
        let server_local = server.local_addr().unwrap();
        let client_local = client.local_addr().unwrap();
        let auth_key = generate_auth_key(server_local, client_local);
        let mut key = [0_u8; 16];
        key.copy_from_slice(&auth_key.as_bytes()[..16]);

        let recorded_events = Arc::new(Mutex::new(Vec::<Value>::new()));
        let event_sink = Arc::clone(&recorded_events);
        let events: EventEmitter = Arc::new(move |event| {
            event_sink.lock().unwrap().push(event);
        });
        let hub = ControlHub::new(Arc::new(AtomicU32::new(100)));
        let server_hub = hub.clone();
        let server_events = Arc::clone(&events);
        let server_thread = thread::spawn(move || {
            run_session(
                77,
                server,
                DeviceIdentity {
                    device_id: "A0-36-BC-25-05-43".to_owned(),
                    device_name: "FusionPlay".to_owned(),
                    model: "Windows".to_owned(),
                    platform: "Windows".to_owned(),
                    device_type: MiPlayDeviceType::Television,
                },
                None,
                server_hub,
                server_events,
            )
        });

        let mut server_to_client = ControlCipher::new(key);
        let mut client_to_server = ControlCipher::new(key);

        // The receiver first publishes its plain numeric device id.
        let device_id = read_frame(&mut client, &mut server_to_client).unwrap();
        assert_eq!(device_id.command, super::DEVICE_ID);

        let safety_info = concat!(
            "{\n\t\"aesIvTypes\": \"3\",\n\t\"aesKeyTypes\": \"3\",\n",
            "\t\"authAlgorithmTypes\": \"7\",\n\t\"authKeyTypes\": \"1\",\n",
            "\t\"integrityTypes\": \"1\" \n} \n"
        );
        let safety_info = wrap_payload("cmd", safety_info.as_bytes()).unwrap();
        write_frame(&mut client, 0x14, SAFETY_INFO, 1, &safety_info).unwrap();

        // MiPCAudio sends SafetyInfoAck followed immediately by its challenge.
        let safety_ack = read_frame(&mut client, &mut server_to_client).unwrap();
        assert_eq!(safety_ack.command, SAFETY_INFO_ACK);
        let server_challenge = read_frame(&mut client, &mut server_to_client).unwrap();
        assert_eq!(server_challenge.command, SAFETY_AUTH);
        let server_auth_message = parse_json_payload(&server_challenge.body)
            .unwrap()
            .get("authMsg")
            .and_then(Value::as_str)
            .unwrap()
            .to_owned();

        let client_auth_message = "0123456789abcdeffedcba9876543210";
        let client_challenge = format!("{{\n\t\"authMsg\": \"{client_auth_message}\" \n}} \n");
        let client_challenge = client_to_server
            .encrypt(&wrap_payload("cmd", client_challenge.as_bytes()).unwrap())
            .unwrap();
        write_frame(&mut client, 0x14, SAFETY_AUTH, 2, &client_challenge).unwrap();

        let server_auth_ack = hmac_sha256_hex(auth_key.as_bytes(), server_auth_message.as_bytes());
        let client_ack =
            format!("{{\n\t\"authMsgAck\": \"{server_auth_ack}\",\n\t\"result\": \"0\" \n}} \n");
        let client_ack = client_to_server
            .encrypt(&wrap_payload("ack", client_ack.as_bytes()).unwrap())
            .unwrap();
        write_frame(&mut client, 0x14, SAFETY_AUTH_ACK, 0, &client_ack).unwrap();

        // Only after verifying the client's ack may the receiver acknowledge
        // the client's challenge.
        let final_ack = read_frame(&mut client, &mut server_to_client).unwrap();
        assert_eq!(final_ack.command, SAFETY_AUTH_ACK);
        assert_eq!(final_ack.sequence, 2);
        let received_ack = parse_json_payload(&final_ack.body)
            .unwrap()
            .get("authMsgAck")
            .and_then(Value::as_str)
            .unwrap()
            .to_owned();
        assert_eq!(
            received_ack,
            hmac_sha256_hex(auth_key.as_bytes(), client_auth_message.as_bytes())
        );

        // The authenticated identity directly preserves the selected picker
        // type; no temporary computer identity or follow-up rewrite is used.
        let get_device_info = client_to_server.encrypt(&[]).unwrap();
        write_frame(
            &mut client,
            0x00,
            super::GET_DEVICE_INFO,
            3,
            &get_device_info,
        )
        .unwrap();
        let device_info = read_frame(&mut client, &mut server_to_client).unwrap();
        assert_eq!(device_info.command, super::GET_DEVICE_INFO_ACK);
        assert!(
            device_info
                .body
                .windows(b"deviceType\x0c\x00\x012".len())
                .any(|window| window == b"deviceType\x0c\x00\x012")
        );

        let get_mirror_mode = client_to_server.encrypt(&[]).unwrap();
        write_frame(
            &mut client,
            0x00,
            super::GET_MIRROR_MODE,
            4,
            &get_mirror_mode,
        )
        .unwrap();
        let mirror_mode = read_frame(&mut client, &mut server_to_client).unwrap();
        assert_eq!(mirror_mode.command, super::GET_MIRROR_MODE_ACK);
        // HyperOS probes the receiver state before asking for media metadata.
        // MiPCAudio reports success plus the idle state while no stream has
        // been opened yet.
        let get_state = client_to_server.encrypt(&[]).unwrap();
        write_frame(&mut client, 0x00, super::GET_STATE, 9, &get_state).unwrap();
        let state_ack = read_frame(&mut client, &mut server_to_client).unwrap();
        assert_eq!(state_ack.command, super::GET_STATE_ACK);
        assert_eq!(state_ack.sequence, 9);
        assert_eq!(state_ack.body, vec![0, 0, 0, 0, 0]);

        // The source keeps this same reverse-control route alive with 0x1a.
        // MiPCAudio replies immediately using 0x1b and the same sequence.
        let heartbeat = client_to_server.encrypt(&[]).unwrap();
        write_frame(&mut client, 0x00, super::HEART_BEAT, 10, &heartbeat).unwrap();
        let heartbeat_ack = read_frame(&mut client, &mut server_to_client).unwrap();
        assert_eq!(heartbeat_ack.command, super::HEART_BEAT_ACK);
        assert_eq!(heartbeat_ack.sequence, 10);
        assert!(heartbeat_ack.body.is_empty());

        // HyperOS also probes the TV standalone-player namespace on this
        // companion route. The response must preserve the 0x04 high byte;
        // replying as ordinary command 0x0017 leaves reverse controls stuck.
        let alone_get_state = client_to_server.encrypt(br#"{"getState":"1"}"#).unwrap();
        write_frame(
            &mut client,
            super::ALONE_MEDIA_PLAYER_NAMESPACE,
            super::ALONE_MEDIA_PLAYER_GET_STATE,
            11,
            &alone_get_state,
        )
        .unwrap();
        let alone_state_ack = read_frame(&mut client, &mut server_to_client).unwrap();
        assert_eq!(
            alone_state_ack.outer_type,
            super::ALONE_MEDIA_PLAYER_NAMESPACE
        );
        assert_eq!(
            alone_state_ack.command,
            super::ALONE_MEDIA_PLAYER_GET_STATE_ACK
        );
        assert_eq!(alone_state_ack.sequence, 11);
        assert_eq!(alone_state_ack.body, vec![0, 0, 0, 0, 0]);

        // Control Center registers its actual source before accepting
        // receiver-originated key commands.
        let play_source = client_to_server
            .encrypt(
                br#"{"ref_channel":"controlcenter","ref_function":"single_room","ref_content":"music_qq"}"#,
            )
            .unwrap();
        write_frame(&mut client, 0x00, super::SET_PLAY_SOURCE, 12, &play_source).unwrap();
        let play_source_ack = read_frame(&mut client, &mut server_to_client).unwrap();
        assert_eq!(play_source_ack.outer_type, 0x00);
        assert_eq!(play_source_ack.command, super::SET_PLAY_SOURCE_ACK);
        assert_eq!(play_source_ack.sequence, 12);
        assert!(play_source_ack.body.is_empty());

        // Current HyperOS requests media info before OPEN. MiPCAudio answers
        // with the first encrypted NOTIFY (value type 9), not a 0x15 ACK.
        // This exchange installs the reverse-control callback on the phone.
        let get_media_info = client_to_server.encrypt(&[]).unwrap();
        write_frame(&mut client, 0x00, GET_MEDIA_INFO, 13, &get_media_info).unwrap();
        let media_info_notification = read_frame(&mut client, &mut server_to_client).unwrap();
        assert_eq!(media_info_notification.command, NOTIFY);
        assert_eq!(media_info_notification.sequence, 8);
        assert_eq!(
            media_info_notification.body,
            empty_media_info_notification(),
        );

        // SET_VOLUME is acknowledged as a status-only command. The applied
        // value is then published through NOTIFY so HyperOS updates the route
        // cache that backs its volume slider instead of restoring a stale value.
        let set_volume = client_to_server.encrypt(&42_i32.to_be_bytes()).unwrap();
        write_frame(&mut client, 0x00, super::SET_VOLUME, 14, &set_volume).unwrap();
        let set_volume_ack = read_frame(&mut client, &mut server_to_client).unwrap();
        assert_eq!(set_volume_ack.command, super::SET_VOLUME_ACK);
        assert_eq!(set_volume_ack.sequence, 14);
        assert!(set_volume_ack.body.is_empty());
        let volume_notify = read_frame(&mut client, &mut server_to_client).unwrap();
        assert_eq!(volume_notify.command, NOTIFY);
        assert_eq!(volume_notify.sequence, 9);
        assert_eq!(volume_notify.body, volume_notification(42));

        // The committed value must also be returned by every later query.
        let get_volume = client_to_server.encrypt(&[]).unwrap();
        write_frame(&mut client, 0x00, super::GET_VOLUME, 15, &get_volume).unwrap();
        let get_volume_ack = read_frame(&mut client, &mut server_to_client).unwrap();
        assert_eq!(get_volume_ack.command, super::GET_VOLUME_ACK);
        assert_eq!(get_volume_ack.sequence, 15);
        assert_eq!(get_volume_ack.body, encode_get_volume_ack(42));

        thread::sleep(Duration::from_millis(25));
        assert!(recorded_events.lock().unwrap().iter().any(|event| {
            event.get("stage").and_then(Value::as_str) == Some("secure_channel_established")
        }));

        // A compatibility probe is not a playable route. Controls become
        // available only after the source sends an encrypted OPEN command.
        assert!(hub.send(super::MediaAction::Pause).is_err());

        drop(client);
        hub.deactivate(77);
        assert!(server_thread.join().unwrap().is_err());
    }

    #[test]
    fn parses_wfd_url() {
        assert_eq!(
            parse_wfd_url("wfd://192.168.31.207:39119?mirrorMode=1").unwrap(),
            ("192.168.31.207".parse().unwrap(), 39119),
        );
    }

    #[test]
    fn media_info_has_stable_track_identity_and_cover_url_fallback() {
        let recorded = Arc::new(Mutex::new(Vec::<Value>::new()));
        let sink = Arc::clone(&recorded);
        let events: EventEmitter = Arc::new(move |event| {
            sink.lock().unwrap().push(event);
        });
        let body_without_duration = br#"{
            "mTitle":"Track B",
            "mArtist":"Artist",
            "mAlbum":"Album",
            "id":"",
            "mArt":"",
            "mCoverUrl":"https://example.invalid/cover.jpg"
        }"#;
        let body_with_duration = br#"{
            "mTitle":"Track B",
            "mArtist":"Artist",
            "mAlbum":"Album",
            "mDuration":180000,
            "id":"",
            "mArt":"",
            "mCoverUrl":"https://example.invalid/cover.jpg"
        }"#;

        emit_media_info(body_without_duration, &events);
        emit_media_info(body_with_duration, &events);

        let events = recorded.lock().unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["event"], "media_info");
        assert_eq!(events[0]["artwork"], "https://example.invalid/cover.jpg");
        assert!(
            events[0]["track_id"]
                .as_str()
                .unwrap()
                .starts_with("metadata:")
        );
        assert_eq!(events[0]["track_id"], events[1]["track_id"]);
        assert_eq!(events[1]["duration_ms"], 180_000);
    }

    #[test]
    fn media_lyrics_decodes_bounded_utf8_and_keeps_text_aliases_literal() {
        use base64::{
            Engine as _,
            engine::general_purpose::{STANDARD, STANDARD_NO_PAD},
        };
        let lyrics = "[00:01.25]Example line\n[00:03.00]第二句";
        for encoded in [STANDARD.encode(lyrics), STANDARD_NO_PAD.encode(lyrics)] {
            assert_eq!(
                media_lyrics(&serde_json::json!({"mLrc": encoded})).as_deref(),
                Some(lyrics)
            );
        }
        assert_eq!(
            media_lyrics(&serde_json::json!({"lrc": lyrics})).as_deref(),
            Some(lyrics)
        );
        assert_eq!(
            media_lyrics(&serde_json::json!({"lyrics": "Tune"})).as_deref(),
            Some("Tune")
        );
        assert_eq!(
            media_lyrics(&serde_json::json!({"mLrc": "", "lrc": lyrics})).as_deref(),
            Some(lyrics)
        );
        for value in [
            serde_json::json!({}),
            serde_json::json!({"mLrc": ""}),
            serde_json::json!({"mLrc": "%%%"}),
            serde_json::json!({"mLrc": "https://example.invalid/lyrics"}),
            serde_json::json!({"mLrc": ["unsupported"]}),
            serde_json::json!({"mLrc": {"text": "unsupported"}}),
            serde_json::json!({"mLrc": STANDARD.encode([0xff, 0xfe])}),
            serde_json::json!({"mLrc": STANDARD.encode(" \r\n")}),
        ] {
            assert!(media_lyrics(&value).is_none());
        }
        let limit = "a".repeat(MAX_LYRICS_BYTES);
        assert_eq!(
            media_lyrics(&serde_json::json!({"mLrc": STANDARD.encode(&limit)}))
                .unwrap()
                .len(),
            MAX_LYRICS_BYTES
        );
        let oversized = "a".repeat(MAX_LYRICS_BYTES + 1);
        assert!(media_lyrics(&serde_json::json!({"mLrc": STANDARD.encode(&oversized)})).is_none());
        assert!(media_lyrics(&serde_json::json!({"lyrics": oversized})).is_none());
    }

    #[test]
    fn media_info_forwards_decoded_lyrics_in_nested_and_partial_updates() {
        let recorded = Arc::new(Mutex::new(Vec::<Value>::new()));
        let sink = Arc::clone(&recorded);
        let events: EventEmitter = Arc::new(move |event| {
            sink.lock().unwrap().push(event);
        });
        emit_media_info(
            br#"{"mediaInfoEx":{"mAudioId":"lyrics-track","mLrc":"WzAwOjAxLjAwXUV4YW1wbGU="}}"#,
            &events,
        );
        emit_media_info(br#"{"mLrc":"","mPosition":2000}"#, &events);
        let recorded = recorded.lock().unwrap();
        assert_eq!(recorded[0]["track_id"], "lyrics-track");
        assert_eq!(recorded[0]["lyrics_text"], "[00:01.00]Example");
        assert!(recorded[1]["lyrics_text"].is_null());
        assert!(recorded[1]["track_id"].is_null());
    }

    #[test]
    fn lyric_captions_keep_explicit_ids_and_restore_canonical_metadata() {
        let lyrics = "[ti:Synthetic Song]\n[ar:Synthetic Artist]\n[al:Synthetic Album]\n[00:01.00]First caption\n[00:03.00]Second caption";
        assert!(super::is_lyric_caption("First caption", lyrics));
        assert!(!super::is_lyric_caption("First", lyrics));
        assert!(!super::is_lyric_caption("Synthetic Song", lyrics));
        let recorded = Arc::new(Mutex::new(Vec::<Value>::new()));
        let sink = Arc::clone(&recorded);
        let events: EventEmitter = Arc::new(move |event| {
            sink.lock().unwrap().push(event);
        });
        for caption in ["First caption", "Second caption"] {
            let value = serde_json::json!({"mAudioId":"stable-song", "mTitle":caption,
                "mArtist":"Rendered description", "lyrics":lyrics});
            let body = serde_json::to_vec(&value).unwrap();
            emit_media_info(&body, &events);
            assert_eq!(super::media_identity(&body).as_deref(), Some("stable-song"));
        }
        let recorded = recorded.lock().unwrap();
        for event in recorded.iter() {
            assert_eq!(event["track_id"], "stable-song");
            assert_eq!(event["title"], "Synthetic Song");
            assert_eq!(event["artist"], "Synthetic Artist");
            assert_eq!(event["album"], "Synthetic Album");
            assert_eq!(event["title_is_lyric"], true);
        }
        assert_eq!(
            super::media_identity(br#"{"mAudioId":"stable-song","mTitle":"Another caption"}"#)
                .as_deref(),
            Some("stable-song")
        );
        assert_ne!(
            super::media_identity(br#"{"mAudioId":"next-song","mTitle":"Another caption"}"#)
                .as_deref(),
            Some("stable-song")
        );
    }

    #[test]
    fn missing_id_uses_lyrics_identity_and_changes_for_a_real_new_song() {
        for prefix in ["[ti:Synthetic Song]\n[ar:Artist]\n", ""] {
            let lyrics = format!("{prefix}[00:01]First caption\n[00:03]Second caption");
            let first =
                serde_json::to_vec(&serde_json::json!({"mTitle":"First caption", "lyrics":lyrics}))
                    .unwrap();
            let second = serde_json::to_vec(
                &serde_json::json!({"mTitle":"Second caption", "lyrics":lyrics}),
            )
            .unwrap();
            assert_eq!(
                super::media_identity(&first),
                super::media_identity(&second)
            );
            let next = serde_json::to_vec(&serde_json::json!({"mTitle":"A new caption", "lyrics":"[ti:Next Song]\n[00:01]A new caption"})).unwrap();
            assert_ne!(super::media_identity(&first), super::media_identity(&next));
        }
    }

    #[test]
    fn lyric_caption_refreshes_do_not_confirm_next_or_invalidate_seek_track() {
        let (hub, _) = seek_confirmation_fixture();
        let before = hub.remote_effects.lock().unwrap().track_revision;
        hub.project_media_info(
            17,
            Ipv4Addr::LOCALHOST.into(),
            br#"{"mAudioId":"track-a","mTitle":"A changing caption"}"#,
        );
        assert_eq!(hub.remote_effects.lock().unwrap().track_revision, before);
        assert_eq!(
            hub.remote_effects.lock().unwrap().last_position,
            Some((17, 1_000))
        );

        hub.project_media_info(17, Ipv4Addr::LOCALHOST.into(), br#"{"mTitle":"First caption","lyrics":"[ti:Synthetic]\n[00:01]First caption\n[00:03]Second caption"}"#);
        let before = hub.remote_effects.lock().unwrap().track_revision;
        let identity = hub.remote_effects.lock().unwrap().track_identity.clone();
        let event = hub
            .project_media_info(
                17,
                Ipv4Addr::LOCALHOST.into(),
                br#"{"mTitle":"Second caption","mLrc":""}"#,
            )
            .unwrap();
        assert_eq!(event["track_id"].as_str(), identity.as_deref());
        assert_eq!(hub.remote_effects.lock().unwrap().track_revision, before);
        assert_eq!(hub.remote_effects.lock().unwrap().track_identity, identity);
        hub.project_media_info(
            17,
            Ipv4Addr::LOCALHOST.into(),
            br#"{"mTitle":"Next caption","lyrics":"[ti:Next Synthetic]\n[00:01]Next caption"}"#,
        );
        assert_eq!(
            hub.remote_effects.lock().unwrap().track_revision,
            before + 1
        );
    }

    #[test]
    fn confirmed_navigation_rejects_the_previous_compound_artist() {
        let hub = ControlHub::new(Arc::new(AtomicU32::new(100)));
        let source = Ipv4Addr::LOCALHOST.into();
        let (outgoing, incoming) = mpsc::channel();
        hub.activate(41, source, outgoing, control_notification_sequence());
        let first = hub.project_media_info(41, source,
            br#"{"mTitle":"First Song","mArtist":"Artist","mAlbum":"Record","mDuration":167000}"#).unwrap();
        hub.observe_position(41, 42_000);
        let dispatch = hub.clone();
        let worker = thread::spawn(move || dispatch.send_confirmed(MediaAction::Next, Duration::from_secs(2)).unwrap());
        incoming.recv_timeout(Duration::from_secs(1)).unwrap();

        // A placeholder in metadata, including after a pending Next, is weak.
        let late = hub.project_media_info(41, source,
            br#"{"mTitle":"Old caption","mArtist":"First Song - Artist","mAlbum":"Record","mDuration":167000,"mPosition":0}"#).unwrap();
        assert_eq!(late["track_id"], first["track_id"]);
        assert_eq!(late["track_transition"], "same");
        assert!(late["position_ms"].is_null());

        // Independent progress can establish the restart before metadata,
        // even when the subsequent metadata packet carries no position.
        hub.observe_position(41, 300);
        let stale = br#"{"mTitle":"Second Song","mArtist":"First Song - Artist","mAlbum":"Record","mDuration":167000}"#;
        let next = hub.project_media_info(41, source, stale).unwrap();
        assert_eq!(next["track_transition"], "new");
        assert_ne!(next["track_id"], first["track_id"]);
        assert_eq!(next["display_title"], "Second Song");
        assert!(next["artist"].is_null());
        assert_eq!(next["raw_artist"], "First Song - Artist");
        assert_eq!(next["artist_is_stale"], true);
        assert_eq!(next["position_ms"], 300);
        assert!(worker.join().unwrap().confirmed);

        let echo = hub.project_media_info(41, source, stale).unwrap();
        assert_eq!(echo["track_transition"], "same");
        assert!(echo["artist"].is_null());
        let fresh = hub.project_media_info(41, source,
            br#"{"mTitle":"Second Song","mArtist":"Artist","mAlbum":"Record","mDuration":167000}"#).unwrap();
        assert_eq!(fresh["track_id"], next["track_id"]);
        assert_eq!(fresh["track_transition"], "same");
        assert_eq!(fresh["artist"], "Artist");
    }

    #[test]
    fn seek_to_zero_does_not_confirm_pending_navigation_or_replace_track() {
        let hub = ControlHub::new(Arc::new(AtomicU32::new(100)));
        let source = Ipv4Addr::LOCALHOST.into();
        let (outgoing, incoming) = mpsc::channel();
        hub.activate(41, source, outgoing, control_notification_sequence());
        let first = hub.project_media_info(41, source,
            br#"{"mTitle":"First Song","mArtist":"Artist","mAlbum":"Record","mDuration":167000}"#).unwrap();
        hub.observe_position(41, 42_000);
        let dispatch = hub.clone();
        let navigate = thread::spawn(move || dispatch.send_confirmed(MediaAction::Next, Duration::from_secs(2)).unwrap());
        incoming.recv_timeout(Duration::from_secs(1)).unwrap();
        hub.send_confirmed(MediaAction::Seek(0), Duration::ZERO).unwrap();
        incoming.recv_timeout(Duration::from_secs(1)).unwrap();
        hub.observe_position(41, 0);
        let caption = hub.project_media_info(41, source,
            br#"{"mTitle":"Another caption","mArtist":"First Song - Artist","mAlbum":"Record","mDuration":167000}"#).unwrap();
        assert_eq!(caption["track_id"], first["track_id"]);
        assert_eq!(caption["track_transition"], "same");

        // Strong new metadata still completes the outstanding command.
        let fresh = hub.project_media_info(41, source,
            br#"{"mTitle":"Second Song","mArtist":"Artist","mAlbum":"Record","mDuration":167000}"#).unwrap();
        assert_eq!(fresh["track_transition"], "new");
        assert!(navigate.join().unwrap().confirmed);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn mac_desktop_song_title_can_also_be_a_timed_line() {
        use sha2::{Digest, Sha256};
        let hub = ControlHub::new(Arc::new(AtomicU32::new(100)));
        let source = Ipv4Addr::LOCALHOST.into();
        let (outgoing, _incoming) = mpsc::channel();
        hub.activate(41, source, outgoing, control_notification_sequence());
        let project = |value: Value| hub.project_media_info(41, source,
            &serde_json::to_vec(&value).unwrap()).unwrap();
        let desktop = |title: &str, lyrics: &str| {
            let id = hex::encode_upper(Sha256::digest(["Player", title, "Artist", "Record"].join("\u{1f}")));
            serde_json::json!({"id":id, "mSourceName":"Player","mTitle":title,
                "mArtist":"Artist","mAlbum":"Record","mPosition":300,"lyrics":lyrics})
        };
        let body = desktop("Night Walk", "[00:00]Intro\n[00:20]Night Walk");
        let first = project(body.clone());
        assert_eq!(first["raw_title"], "Night Walk");
        assert_eq!(first["track_id"], body["id"]);
        assert_eq!(first["display_title"], "Night Walk");
        let update = project(serde_json::json!({"id":body["id"],"mPosition":20100}));
        assert_eq!(update["display_title"], "Night Walk");
        let before = project(desktop("Moving City", ""));
        assert_eq!(before["display_title"], "Moving City");
        let later = project(desktop("Moving City", "[ti:First][ti:Second]\n[00:00]Moving City"));
        assert_eq!(later["display_title"], "Moving City");
        assert_eq!(later["track_transition"], "same");
        let corrected = project(desktop("Another caption", "[ti:Real song]\n[00:00]Another caption"));
        assert_eq!(corrected["display_title"], "Real song");
        let untitled = project(desktop("", ""));
        assert!(untitled["display_title"].as_str().unwrap_or("").is_empty());
        assert_eq!(untitled["track_transition"], "new");

        // A similar-looking ID does not make a phone's scrolling lyric a title.
        let mut phone = body;
        phone["id"] = "A".repeat(64).into();
        assert_eq!(project(phone)["display_title"], "");
    }

    #[test]
    fn lyric_captions_without_a_document_preserve_track_and_seek_identity() {
        let hub = ControlHub::new(Arc::new(AtomicU32::new(100)));
        let source = Ipv4Addr::LOCALHOST.into();
        let (outgoing, _incoming) = mpsc::channel();
        hub.activate(41, source, outgoing, control_notification_sequence());
        let first = hub.project_media_info(41, source,
            br#"{"mTitle":"Synthetic Song","mArtist":"Example Artist","mAlbum":"Example Album","mDuration":167000,"mArt":"https://example.invalid/cover.jpg","mLrc":""}"#).unwrap();
        let revision = hub.remote_effects.lock().unwrap().track_revision;
        for (index, title) in ["A changing caption", "Another caption", "home"].iter().enumerate() {
            let body = serde_json::to_vec(&serde_json::json!({
                "mTitle": title,
                "mArtist": "Synthetic Song - Example Artist",
                "mAlbum": "Example Album", "mDuration": 167000,
                "mPosition": (index + 1) * 1000, "mLrc": "",
                "mArt": "https://example.invalid/cover.jpg",
            })).unwrap();
            let caption = hub.project_media_info(41, source, &body).unwrap();
            assert_eq!(caption["track_id"], first["track_id"]);
            assert_eq!(caption["track_transition"], "same");
            assert_eq!(caption["display_title"], "Synthetic Song");
            assert_eq!(caption["display_artist"], "Example Artist");
            assert_eq!(caption["raw_title"], *title);
            assert_eq!(caption["raw_artist"], "Synthetic Song - Example Artist");
            assert_eq!(caption["artwork"], first["artwork"]);
            assert_eq!(caption["duration_ms"], 167000);
            assert_eq!(caption["position_ms"], (index + 1) * 1000);
            assert!(caption["lyrics_text"].is_null());
            assert_eq!(hub.remote_effects.lock().unwrap().track_revision, revision);
        }
        // Equal artist, album and duration alone are not song identity.
        let next = hub.project_media_info(41, source,
            br#"{"mTitle":"Next Synthetic Song","mArtist":"Example Artist","mAlbum":"Example Album","mDuration":167000,"mPosition":0,"mLrc":""}"#).unwrap();
        assert_eq!(next["track_transition"], "new");
        assert_ne!(next["track_id"], first["track_id"]);
        assert_eq!(hub.remote_effects.lock().unwrap().track_revision, revision + 1);
    }

    #[test]
    fn projected_metadata_wire_pipeline_fixture() {
        let hub = ControlHub::new(Arc::new(AtomicU32::new(100)));
        let source = Ipv4Addr::LOCALHOST.into();
        let first = hub.project_media_info(41, source, br#"{"mAudioId":"wire-one","mTitle":"we are going home","mArtist":"Raw Artist","mAlbum":"Raw Album","mDuration":120000,"mPosition":10000,"lyrics":"[ti:Night Walk]\n[ar:Header Artist]\n[al:Header Album]\n[00:10]we are going home\n[00:11]home"}"#).unwrap();
        let (outgoing, _incoming) = mpsc::channel();
        hub.activate(42, source, outgoing, control_notification_sequence());
        let caption = hub.project_media_info(41, source,
            br#"{"mTitle":"home","mPosition":11000,"lyrics":"[ti:Night Walk]\n[ar:Header Artist]\n[al:Header Album]\n[00:10]we are going home\n[00:11]home"}"#).unwrap();
        let next = hub.project_media_info(41, source,
            br#"{"mAudioId":"wire-two","mTitle":"Home","mArtist":"Next Artist","mAlbum":"Next Album","mDuration":240000,"mPosition":0}"#).unwrap();
        // Legacy reducers still see the same canonical labels across these
        // caption updates; only the additive raw fields retain phone text.
        assert_eq!(first["title"], "Night Walk");
        assert_eq!(first["artist"], "Header Artist");
        assert_eq!(first["album"], "Header Album");
        assert_eq!(first["raw_title"], "we are going home");
        assert_eq!(first["raw_artist"], "Raw Artist");
        assert_eq!(first["raw_album"], "Raw Album");
        assert_eq!(first["display_title"], "Night Walk");
        assert_eq!(first["display_artist"], "Header Artist");
        assert_eq!(first["display_album"], "Raw Album");
        assert_eq!(caption["title"], first["title"]);
        assert_eq!(caption["artist"], first["artist"]);
        assert_eq!(caption["album"], first["album"]);
        assert_eq!(caption["raw_title"], "home");
        assert_eq!(caption["track_id"], "wire-one");
        assert_eq!(caption["track_transition"], "same");
        assert_eq!(next["title"], "Home");
        assert_eq!(next["track_transition"], "new");
        assert_eq!(next["display_album"], "Next Album");
        let rich_first = hub.project_media_info(41, source,
            br#"{"mAudioId":"wire-rich","mTitle":"Night Walk (Live)","mArtist":"Alpha/Beta","mAlbum":"Sender Album","mDuration":120000,"mPosition":0,"lyrics":"[ti:Night Walk]\n[ar:Alpha]\n[al:Header Album]\n[00:10]we are heading home"}"#).unwrap();
        let rich_caption = hub.project_media_info(41, source,
            br#"{"mAudioId":"wire-rich","mTitle":"we are heading home","mArtist":"Alpha","mAlbum":"","mDuration":120000,"mPosition":10000,"lyrics":"[ti:Night Walk]\n[ar:Alpha]\n[al:Header Album]\n[00:10]we are heading home"}"#).unwrap();
        assert_eq!(rich_caption["track_id"], rich_first["track_id"]);
        assert_eq!(rich_caption["track_transition"], "same");
        assert_eq!(rich_caption["display_title"], "Night Walk (Live)");
        assert_eq!(rich_caption["display_artist"], "Alpha/Beta");
        assert_eq!(rich_caption["display_album"], "Sender Album");
        assert_eq!(rich_caption["raw_title"], "we are heading home");
        assert_eq!(rich_caption["raw_artist"], "Alpha");
        assert_eq!(rich_caption["title"], "Night Walk");
        assert_eq!(rich_caption["artist"], "Alpha");
        assert_eq!(rich_caption["album"], "Header Album");
        // The integration script passes these actual production-pipeline
        // events to the Host reducer test without adding a product test API.
        if let Ok(path) = std::env::var("FUSIONPLAY_PROJECTED_METADATA_FIXTURE") {
            std::fs::write(path, serde_json::to_vec(&[first, caption, next, rich_first, rich_caption]).unwrap()).unwrap();
        }
    }

    #[test]
    fn pre_open_metadata_follows_its_source_across_companion_and_media_routes() {
        let hub = ControlHub::new(Arc::new(AtomicU32::new(100)));
        let source = Ipv4Addr::LOCALHOST.into();
        let other = Ipv4Addr::new(127, 0, 0, 2).into();
        let initial = hub
            .project_media_info(
                41,
                source,
                br#"{"mAudioId":"song-a","mTitle":"First caption","mArtist":"Raw Artist","mAlbum":"Raw Album","lyrics":"[ti:Known title]\n[00:01]First caption\n[00:03]Second caption"}"#,
            )
            .unwrap();
        assert_eq!(initial["raw_title"], "First caption");
        assert_eq!(initial["raw_artist"], "Raw Artist");
        assert_eq!(initial["raw_album"], "Raw Album");
        assert_eq!(initial["track_id"], "song-a");

        let (outgoing, _) = mpsc::channel();
        hub.activate(42, source, outgoing, control_notification_sequence());
        let revision = hub.remote_effects.lock().unwrap().track_revision;
        let caption = br#"{"mTitle":"Second caption"}"#;
        let companion = hub.project_media_info(41, source, caption).unwrap();
        assert_eq!(companion["track_id"], "song-a");
        assert_eq!(companion["display_title"], "Known title");

        let foreign = hub.project_media_info(43, other, caption).unwrap();
        assert_ne!(foreign["track_id"], "song-a");
        assert_ne!(foreign["display_title"], "Known title");
        assert_eq!(hub.remote_effects.lock().unwrap().track_revision, revision);

        let (outgoing, _) = mpsc::channel();
        hub.activate(44, source, outgoing, control_notification_sequence());
        assert_eq!(
            hub.project_media_info(41, source, caption).unwrap()["track_id"],
            "song-a"
        );
        hub.deactivate(44);
        let disconnected = hub.project_media_info(41, source, caption).unwrap();
        assert_ne!(disconnected["track_id"], "song-a");
        assert_ne!(disconnected["display_title"], "Known title");
    }

    #[test]
    fn media_info_accepts_xiaomi_metadata_model_fields() {
        let recorded = Arc::new(Mutex::new(Vec::<Value>::new()));
        let sink = Arc::clone(&recorded);
        let events: EventEmitter = Arc::new(move |event| {
            sink.lock().unwrap().push(event);
        });
        emit_media_info(
            br#"{
                "mTitle":"Track E",
                "mArtist":"Artist E",
                "mDuration":240000,
                "mPosition":42000,
                "mAudioId":"audio-e",
                "mMetaChangeType":2
            }"#,
            &events,
        );

        let events = recorded.lock().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["track_id"], "audio-e");
        assert_eq!(events[0]["title"], "Track E");
        assert_eq!(events[0]["artist"], "Artist E");
        assert_eq!(events[0]["duration_ms"], 240_000);
        assert_eq!(events[0]["position_ms"], 42_000);
        assert_eq!(events[0]["metadata_change_type"], 2);
    }

    #[test]
    fn volume_payload_is_big_endian_and_clamped() {
        assert_eq!(decode_volume_percent(&27_i32.to_be_bytes()), 27);
        assert_eq!(decode_volume_percent(&150_i32.to_be_bytes()), 100);
        assert_eq!(decode_volume_percent(&(-1_i32).to_be_bytes()), 0);
        assert_eq!(decode_volume_percent(&[0, 1]), 100);
    }

    #[test]
    fn get_volume_ack_has_status_byte_and_clamped_big_endian_value() {
        assert_eq!(encode_get_volume_ack(0), [0, 0, 0, 0, 0]);
        assert_eq!(encode_get_volume_ack(54), [0, 0, 0, 0, 54]);
        assert_eq!(encode_get_volume_ack(150), [0, 0, 0, 0, 100]);
    }

    #[test]
    fn set_volume_ack_is_status_only_and_has_no_body() {
        assert!(encode_set_volume_ack().is_empty());
    }

    #[test]
    fn volume_notification_matches_reference_receiver_wire_format() {
        assert_eq!(
            volume_notification(55),
            hex::decode("06766f6c756d650700000037").unwrap(),
        );
        assert_eq!(
            volume_notification(150),
            hex::decode("06766f6c756d650700000064").unwrap(),
        );
    }

    #[test]
    fn playback_state_accepts_standard_and_standalone_payloads() {
        assert_eq!(decode_playback_state(&2_u32.to_be_bytes()), Some(true));
        assert_eq!(decode_playback_state(&3_u32.to_be_bytes()), Some(false));
        assert_eq!(decode_playback_state(br#"{"setState":"2"}"#), Some(true));
        assert_eq!(decode_playback_state(br#"{"state":3}"#), Some(false));
        assert_eq!(decode_playback_state(br#"{"state":0}"#), None);
    }

    #[test]
    fn media_info_volume_placeholder_is_ignored() {
        let recorded = Arc::new(Mutex::new(Vec::<Value>::new()));
        let sink = Arc::clone(&recorded);
        let events: EventEmitter = Arc::new(move |event| {
            sink.lock().unwrap().push(event);
        });
        emit_media_info(br#"{"mTitle":"Track","volume":0}"#, &events);

        assert!(
            recorded
                .lock()
                .unwrap()
                .iter()
                .all(|event| event["event"] != "volume")
        );
    }

    #[test]
    fn media_info_accepts_sdk_aliases_for_track_changes() {
        let recorded = Arc::new(Mutex::new(Vec::<Value>::new()));
        let sink = Arc::clone(&recorded);
        let events: EventEmitter = Arc::new(move |event| {
            sink.lock().unwrap().push(event);
        });
        emit_media_info(
            br#"{
                "title":"Track C",
                "artist":"Artist C",
                "album":"Album C",
                "durationMs":"240000",
                "mediaId":"track-c",
                "artworkUrl":"https://example.invalid/c.jpg"
            }"#,
            &events,
        );

        let events = recorded.lock().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["track_id"], "track-c");
        assert_eq!(events[0]["title"], "Track C");
        assert_eq!(events[0]["artist"], "Artist C");
        assert_eq!(events[0]["album"], "Album C");
        assert_eq!(events[0]["duration_ms"], 240_000);
        assert_eq!(events[0]["artwork"], "https://example.invalid/c.jpg");
    }

    #[test]
    fn media_info_accepts_standalone_nested_json() {
        let recorded = Arc::new(Mutex::new(Vec::<Value>::new()));
        let sink = Arc::clone(&recorded);
        let events: EventEmitter = Arc::new(move |event| {
            sink.lock().unwrap().push(event);
        });
        emit_media_info(
            br#"{"mediaInfo":{"mTitle":"Track D","mArtist":"Artist D","id":"track-d","mArt":"https://example.invalid/d.jpg"}}"#,
            &events,
        );

        let events = recorded.lock().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["track_id"], "track-d");
        assert_eq!(events[0]["title"], "Track D");
        assert_eq!(events[0]["artist"], "Artist D");
        assert_eq!(events[0]["artwork"], "https://example.invalid/d.jpg");
    }
}
