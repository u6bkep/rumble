//! Backend handle for UI integration.
//!
//! The `BackendHandle` provides a clean state-driven interface for UI code
//! to interact with the backend. It manages the async runtime, client connection,
//! audio subsystem, and provides:
//!
//! - A shared `State` object the UI reads for rendering
//! - A `send()` method for commands
//! - A repaint callback for state change notifications
//!
//! # Architecture
//!
//! The backend spawns two independent background tasks:
//!
//! 1. **Connection Task** (tokio thread):
//!    - Manages QUIC connection lifecycle (reliable streams only)
//!    - Sends/receives protocol messages
//!    - Updates connection and room state
//!    - Passes Connection handle to Audio Task on connect
//!
//! 2. **Audio Task** (separate thread):
//!    - Owns QUIC datagram send/receive
//!    - Manages cpal audio streams
//!    - Runs Opus encoder (capture) and per-user decoders (playback)
//!    - Manages per-user jitter buffers
//!    - Updates `talking_users` in shared state
//!
//! # Usage
//!
//! ```ignore
//! // Create with repaint callback
//! let handle = BackendHandle::new(|| ctx.request_repaint());
//!
//! // Send commands
//! handle.send(Command::Connect { ... });
//!
//! // Read state for rendering
//! let state = handle.state();
//! ```

use crate::{
    ConnectConfig,
    audio_dump::AudioDumper,
    audio_task::{AudioCommand, AudioTaskConfig, AudioTaskHandle, spawn_audio_task},
    events::{AudioState, Command, ConnectionState, PendingCertificate, State, VoiceMode},
};
use ed25519_dalek::SigningKey;
use prost::Message;
use rumble_client_traits::{
    AudioBackend, FileTransferPlugin, KeySigning, Platform, StreamHeader,
    auth::{send_envelope, wait_for_auth_result, wait_for_server_hello},
    cert::{CapturedCert, is_cert_error_message, new_captured_cert, take_captured_cert},
    file_transfer::{TransferId, TransferStatus},
    transport::{BiStreamHandle, TlsConfig, Transport, TransportRecvStream},
};
use rumble_protocol::{
    ROOT_ROOM_UUID, build_auth_payload, build_session_cert_payload, compute_cert_hash, compute_session_id,
    proto::{self, envelope::Payload},
    room_id_from_uuid,
};
use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, RwLock, RwLockReadGuard, RwLockWriteGuard,
        atomic::{AtomicBool, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::sync::mpsc;
use tracing::{debug, error, info, warn};
use uuid::Uuid;

/// Severity level for a [`BackendEvent::Toast`] notification.
///
/// Neutral type defined here so `rumble-client` doesn't depend on the
/// damascene UI library. Callers (damascene, tests) map this to their own
/// `ToastLevel` / colour token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationLevel {
    Info,
    Warn,
    Error,
}

/// One-way events that background tasks push to the UI.
///
/// Produced by internal client code via [`BackendHandle::push_event`];
/// consumed by the UI layer (damascene) by draining
/// [`BackendHandle::take_event_receiver`] once at startup and polling
/// it each frame.
#[derive(Debug, Clone)]
pub enum BackendEvent {
    /// User-visible notification — wrap in a toast.
    Toast { level: NotificationLevel, text: String },
    /// A file transfer just changed lifecycle stage. Forwarded from
    /// the file-transfer plugin's [`PluginEvent::TransferStageChanged`]
    /// so the UI's media cache reacts on transition rather than
    /// polling `plugin.transfers()` every frame. Only emitted on
    /// stage *transitions* — intra-`Active` progress updates do not
    /// fire events (progress bars keep reading the snapshot).
    TransferStageChanged {
        id: rumble_client_traits::TransferId,
        direction: rumble_client_traits::TransferDirection,
        name: String,
        stage: rumble_client_traits::TransferStage,
    },
}

/// A handle to the backend that can be used from UI code.
///
/// This type manages the tokio runtime, async connection, audio subsystem,
/// and provides a state-driven interface for the UI. The UI reads state
/// via `state()` and sends commands via `send()`.
pub struct BackendHandle<P: Platform> {
    /// Shared state that the UI reads.
    ///
    /// The [`projection`][crate::projection] task is the sole
    /// writer of this `RwLock` in the active code path. The connection
    /// and audio tasks emit typed events on the `bus` instead of
    /// touching `state` directly; the projection folds those events
    /// into the snapshot. `state_mut()` exists as an escape hatch for
    /// the deprecated egui clients to clear one-shot fields.
    state: Arc<RwLock<State>>,
    /// Channel to send commands to the connection task.
    command_tx: mpsc::UnboundedSender<Command>,
    /// Handle to send commands to the audio task.
    audio_task: AudioTaskHandle,
    /// Active file transfer plugin, when connected. The connection
    /// task installs this when the QUIC handshake completes and
    /// clears it on disconnect / connection loss. Read by the UI
    /// to enumerate / cancel / locate transfers without going
    /// through the command channel.
    file_transfer: Arc<RwLock<Option<Arc<dyn FileTransferPlugin>>>>,
    /// Typed per-domain event channels. The connection and audio
    /// tasks emit into the senders held here; subscribers (the
    /// projection task plus any UI consumer via
    /// `subscribe_*`) hold receivers. See [`crate::domain_events`].
    bus: crate::projection::EventBus,
    /// Background thread running the tokio runtime for connection task.
    /// Held in an `Option` so `Drop` can `take()` and `join()` it after
    /// signalling the connection task to send a graceful disconnect.
    runtime_thread: Option<std::thread::JoinHandle<()>>,
    /// Handle to the connection-task runtime, captured from the runtime
    /// thread at construction. Lets methods invoked on the UI thread
    /// (outside any reactor) — notably [`Self::start_rpc_server`] — enter
    /// this runtime's context to bind sockets and spawn tasks.
    runtime_handle: tokio::runtime::Handle,
    /// Connection configuration (certificates, etc.). stored incase we want to inspect it later.
    _connect_config: ConnectConfig,
    /// Pre-generated sound effects library.
    sfx_library: std::sync::Arc<crate::sfx::SfxLibrary>,
    /// Mute/deafen interlock state machine. Shared with the RPC command
    /// sink so every command path applies the same semantics. See
    /// [`SelfStatusInterlock`].
    self_status: std::sync::Arc<std::sync::Mutex<SelfStatusInterlock>>,
    /// Reader for the live metering snapshot. The audio task publishes a
    /// fresh value per capture frame; the UI samples it each repaint.
    /// Decoupled from the projection path so 50 Hz updates don't ride
    /// the broadcast channel.
    meter: crate::snapshot::Snapshot<crate::meter::MeterSnapshot>,
    /// Reader for the periodic stats roll-up. Same transport as the
    /// meter; written ~2×/s by the audio task's stats loop.
    stats: crate::snapshot::Snapshot<crate::events::AudioStats>,
    /// Reader for live per-stage pipeline outputs (VAD probability, gate
    /// state). Same sampled-snapshot transport as the meter; published per
    /// capture frame. The UI maps slots to stages via
    /// `rumble_audio::OutputLayout::derive`.
    outputs: crate::snapshot::Snapshot<rumble_audio::OutputFrame>,
    /// Sender half of the backend-event channel. Internal client code
    /// calls `push_event` to enqueue a [`BackendEvent`]; the UI drains
    /// the receiver each frame.
    event_tx: mpsc::UnboundedSender<BackendEvent>,
    /// Receiver half, wrapped in an `Option` so `take_event_receiver`
    /// can hand ownership to the UI on first call.
    event_rx: std::sync::Mutex<Option<mpsc::UnboundedReceiver<BackendEvent>>>,
    /// The repaint callback, also retained here so [`Self::push_event`]
    /// can poke it. The UI drains `BackendEvent`s only while building a
    /// frame, so under push-driven (0fps-idle) redraw a toast or
    /// transfer-stage event that rides this channel — rather than a
    /// `State` change — must itself schedule a frame, or it would not
    /// surface until the next unrelated repaint.
    repaint: Arc<dyn Fn() + Send + Sync>,
    /// Marker for the platform type parameter.
    _phantom: std::marker::PhantomData<P>,
}

impl<P: Platform> BackendHandle<P> {
    /// Create a new backend handle with the given repaint callback and key
    /// signer. The signer is invoked during the QUIC handshake to produce
    /// auth signatures; see [`KeySigning`].
    pub fn new<F>(repaint_callback: F, key_signer: Arc<dyn KeySigning>) -> Self
    where
        F: Fn() + Send + Sync + 'static,
    {
        Self::with_config_and_dumper(
            repaint_callback,
            ConnectConfig::new(),
            key_signer,
            None,
            P::AudioBackend::default(),
        )
    }

    /// Create a new backend handle with a repaint callback, connect config,
    /// and key signer.
    pub fn with_config<F>(repaint_callback: F, connect_config: ConnectConfig, key_signer: Arc<dyn KeySigning>) -> Self
    where
        F: Fn() + Send + Sync + 'static,
    {
        Self::with_config_and_dumper(
            repaint_callback,
            connect_config,
            key_signer,
            None,
            P::AudioBackend::default(),
        )
    }

    /// Create a new backend handle with audio dumping enabled.
    ///
    /// Audio dumping writes raw audio data to files for debugging:
    /// - `mic_raw.pcm` - Raw microphone input (f32 samples)
    /// - `tx_opus.bin` - Encoded opus packets being sent
    /// - `rx_opus.bin` - Received opus packets
    /// - `rx_decoded.pcm` - Decoded audio before mixing (f32 samples)
    pub fn with_audio_dumper<F>(
        repaint_callback: F,
        connect_config: ConnectConfig,
        key_signer: Arc<dyn KeySigning>,
        audio_dumper: AudioDumper,
    ) -> Self
    where
        F: Fn() + Send + Sync + 'static,
    {
        Self::with_config_and_dumper(
            repaint_callback,
            connect_config,
            key_signer,
            Some(audio_dumper),
            P::AudioBackend::default(),
        )
    }

    /// Create a new backend handle with a caller-supplied audio backend.
    ///
    /// Tests use this to inject a `MockAudioBackend` so the engine runs
    /// against fake capture/playback instead of opening a real device.
    pub fn with_audio_backend<F>(
        repaint_callback: F,
        connect_config: ConnectConfig,
        key_signer: Arc<dyn KeySigning>,
        audio_backend: P::AudioBackend,
    ) -> Self
    where
        F: Fn() + Send + Sync + 'static,
    {
        Self::with_config_and_dumper(repaint_callback, connect_config, key_signer, None, audio_backend)
    }

    /// Internal constructor with optional audio dumper.
    fn with_config_and_dumper<F>(
        repaint_callback: F,
        connect_config: ConnectConfig,
        key_signer: Arc<dyn KeySigning>,
        audio_dumper: Option<AudioDumper>,
        audio_backend: P::AudioBackend,
    ) -> Self
    where
        F: Fn() + Send + Sync + 'static,
    {
        // Check for audio dump env var if no explicit dumper provided
        let audio_dumper =
            audio_dumper.or_else(|| crate::audio_dump::AudioDumpConfig::from_env().map(AudioDumper::new));

        let repaint_callback = Arc::new(repaint_callback);
        let (command_tx, command_rx) = mpsc::unbounded_channel();
        let (event_tx, event_rx) = mpsc::unbounded_channel::<BackendEvent>();

        // Snapshot device lists from the supplied backend before handing it
        // to the audio task.
        let input_devices = audio_backend.list_input_devices();
        let output_devices = audio_backend.list_output_devices();

        // Initialize state with audio info
        let state = State {
            connection: ConnectionState::Disconnected,
            rooms: Vec::new(),
            users: Vec::new(),
            my_user_id: None,
            my_room_id: None,
            my_session_public_key: None,
            my_session_id: None,
            audio: AudioState {
                input_devices,
                output_devices,
                selected_input: None,
                selected_output: None,
                voice_mode: VoiceMode::PushToTalk,
                self_muted: false,
                self_deafened: false,
                muted_users: HashSet::new(),
                is_transmitting: false,
                talking_users: HashSet::new(),
                settings: Default::default(),
                tx_pipeline: Default::default(),
                rx_pipeline_defaults: Default::default(),
                per_user_rx: Default::default(),
                input_fault: None,
                output_fault: None,
            },
            chat_messages: std::sync::Arc::new(Vec::new()),
            chat_epoch: 0,
            room_tree: Default::default(),
            effective_permissions: 0,
            per_room_permissions: HashMap::new(),
            kicked: None,
            command_results: vec![],
            command_result_seq: 0,
            group_definitions: vec![],
            slash_commands: vec![],
            registered_users: vec![],
        };

        let state = Arc::new(RwLock::new(state));
        let file_transfer: Arc<RwLock<Option<Arc<dyn FileTransferPlugin>>>> = Arc::new(RwLock::new(None));

        // Typed per-domain event channels. The connection and audio
        // tasks emit into the senders held here; the projection task
        // (spawned below) subscribes to all of them and is the sole
        // writer of `State`. External subscribers attach via the
        // `subscribe_*` methods on `BackendHandle`.
        let bus = crate::projection::EventBus::new();
        // Subscribe the projection's receivers *now*, before the audio or
        // connection tasks are spawned, so no event emitted during startup is
        // dropped for want of a live receiver. (A `broadcast` send with zero
        // receivers is silently discarded; the projection task itself runs on
        // a runtime thread that may not be scheduled until after the emitters
        // have begun — e.g. an early `SetInputDevice` on a not-yet-connected
        // handle, which has no resync path to recover a lost event.)
        let projection_receivers = bus.subscribe_all();
        // Sampled-signal channels: writers go to the audio task, readers
        // stay on the handle for the UI. See `crate::snapshot`.
        let (meter_writer, meter) = crate::snapshot::Snapshot::new(crate::meter::MeterSnapshot::default());
        let (stats_writer, stats) = crate::snapshot::Snapshot::new(crate::events::AudioStats::default());
        let (output_writer, outputs) = crate::snapshot::Snapshot::new(rumble_audio::OutputFrame::default());

        // Spawn the audio task (runs on its own thread)
        let audio_task = spawn_audio_task::<P>(AudioTaskConfig {
            state: state.clone(),
            repaint: repaint_callback.clone(),
            bus: bus.clone(),
            audio_dumper,
            audio_backend,
            meter_writer,
            stats_writer,
            output_writer,
        });

        // Clone handles for the connection task
        let self_status = std::sync::Arc::new(std::sync::Mutex::new(SelfStatusInterlock::default()));
        let self_status_for_task = self_status.clone();
        let state_for_task = state.clone();
        let config_for_task = connect_config.clone();
        let audio_task_for_connection = audio_task.clone();
        let command_tx_for_task = command_tx.clone();
        let file_transfer_for_task = file_transfer.clone();
        let event_sink_for_task = EventSink {
            tx: event_tx.clone(),
            repaint: repaint_callback.clone(),
        };
        let bus_for_task = bus.clone();
        let state_for_projection = state.clone();
        let repaint_for_projection = repaint_callback.clone();
        let audio_task_for_projection = audio_task.clone();
        let file_transfer_for_projection = file_transfer.clone();
        // The projection sends Command::RequestStateSync back through the
        // connection task when it detects a hash mismatch or a lag.
        let command_tx_for_projection = command_tx.clone();

        // Spawn background thread with tokio runtime for connection task.
        // The projection task is spawned on this same runtime so it
        // can subscribe to the broadcast channels in scope.
        let key_signer_for_task = key_signer.clone();
        // The runtime is built and owned inside the thread (it must, so
        // `block_on` drives it). Ferry a clone of its `Handle` back out so
        // the constructor can store it — UI-thread methods need it to enter
        // the reactor context. Bounded so the send never blocks the thread.
        let (rt_handle_tx, rt_handle_rx) = std::sync::mpsc::sync_channel::<tokio::runtime::Handle>(1);
        let runtime_thread = std::thread::spawn(move || {
            // This runtime carries only I/O-bound work: the projection task,
            // the connection select-loop, the per-connection receiver/dispatch
            // tasks, and upload watchers. The CPU-heavy path (Opus codec, audio
            // pipeline) lives on the audio task's own `current_thread` runtime,
            // and a single QUIC connection doesn't parallelize across workers.
            // The default `Runtime::new()` sizes the pool to one worker per core
            // — 34 OS threads for one idle, disconnected client on a 32-core box
            // — which is pure overhead. Two workers is ample (and matches the
            // damascene GUI's own runtime, `rumble-damascene/src/main.rs`).
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("create tokio runtime");
            // Hand the handle to the constructor before parking on
            // `block_on` for the lifetime of the connection task.
            let _ = rt_handle_tx.send(rt.handle().clone());
            rt.block_on(async move {
                // Projection task: drains every domain channel (via the
                // receivers subscribed up front) and maintains `State`. Sole
                // writer of the snapshot the UI reads each frame.
                let _projection_handle = crate::projection::spawn_projection_task(
                    state_for_projection,
                    repaint_for_projection,
                    projection_receivers,
                    audio_task_for_projection,
                    file_transfer_for_projection,
                    command_tx_for_projection,
                );
                run_connection_task::<P>(
                    command_rx,
                    command_tx_for_task,
                    state_for_task,
                    config_for_task,
                    key_signer_for_task,
                    audio_task_for_connection,
                    file_transfer_for_task,
                    event_sink_for_task,
                    bus_for_task,
                    self_status_for_task,
                )
                .await;
            });
        });

        // Block until the runtime thread has built its runtime and sent
        // the handle. This is the thread's first action, so the wait is
        // momentary; a disconnected channel would mean the thread panicked
        // before sending, which is unrecoverable.
        let runtime_handle = rt_handle_rx
            .recv()
            .expect("runtime thread sends its handle before block_on");

        Self {
            state,
            command_tx,
            audio_task,
            file_transfer,
            bus,
            runtime_thread: Some(runtime_thread),
            runtime_handle,
            _connect_config: connect_config,
            sfx_library: std::sync::Arc::new(crate::sfx::SfxLibrary::new()),
            self_status,
            meter,
            stats,
            outputs,
            event_tx,
            event_rx: std::sync::Mutex::new(Some(event_rx)),
            repaint: repaint_callback.clone(),
            _phantom: std::marker::PhantomData,
        }
    }

    /// Load the current live meter snapshot. Cheap (bumps an `Arc`);
    /// safe to call from the UI thread per repaint.
    pub fn meter(&self) -> crate::meter::MeterSnapshot {
        self.meter.load()
    }

    /// Load the current audio stats roll-up. Same sampled-snapshot
    /// transport as [`Self::meter`]; updated ~2×/s by the audio task.
    pub fn stats(&self) -> crate::events::AudioStats {
        self.stats.load()
    }

    /// Load the latest live per-stage pipeline outputs (VAD probability,
    /// gate state). Map slots to stages with
    /// `rumble_audio::OutputLayout::derive(config, registry)` against the
    /// running TX pipeline config. Same cheap sampled transport as
    /// [`Self::meter`].
    pub fn outputs(&self) -> rumble_audio::OutputFrame {
        self.outputs.load()
    }

    // -------------------------------------------------------------
    // Typed event subscriptions
    // -------------------------------------------------------------
    //
    // Each `subscribe_*` returns a fresh `broadcast::Receiver` that
    // starts seeing events emitted *after* the call (broadcast
    // channels don't replay history to late subscribers). For
    // initial state, read [`Self::state`] once; for incremental
    // updates, subscribe and consume the receiver.
    //
    // Per-domain channels mean a consumer that cares only about
    // chat (or only about voice transitions, etc.) doesn't get
    // woken up for unrelated events.

    /// Subscribe to chat events ([`ChatEvent`][crate::ChatEvent]).
    ///
    /// Consumers: chat renderer's "what's new since last frame" diff,
    /// auto-download evaluator, DM notification toasts.
    pub fn subscribe_chat(&self) -> tokio::sync::broadcast::Receiver<crate::ChatEvent> {
        self.bus.chat.subscribe()
    }

    /// Subscribe to voice events ([`VoiceEvent`][crate::VoiceEvent]).
    ///
    /// Consumers: SFX pump (mute/unmute/talking transitions), VU meter
    /// (input level), stats display.
    pub fn subscribe_voice(&self) -> tokio::sync::broadcast::Receiver<crate::VoiceEvent> {
        self.bus.voice.subscribe()
    }

    /// Subscribe to connection lifecycle events
    /// ([`ConnectionEvent`][crate::ConnectionEvent]).
    ///
    /// Consumers: connect/disconnect SFX, reconnect-backoff logic,
    /// permission-denied toast, kick dialog.
    pub fn subscribe_connection(&self) -> tokio::sync::broadcast::Receiver<crate::ConnectionEvent> {
        self.bus.connection.subscribe()
    }

    /// Subscribe to room/server-state events
    /// ([`RoomEvent`][crate::RoomEvent]).
    ///
    /// Consumers: user-joined-your-room SFX cue, room-list refresh
    /// triggers, ACL-changed permission recompute.
    pub fn subscribe_room(&self) -> tokio::sync::broadcast::Receiver<crate::RoomEvent> {
        self.bus.room.subscribe()
    }

    /// Subscribe to file-transfer lifecycle events
    /// ([`TransferEvent`][crate::TransferEvent]).
    ///
    /// Consumers: media cache (decode-on-completion), chat card
    /// re-render trigger, auto-download accept.
    pub fn subscribe_transfer(&self) -> tokio::sync::broadcast::Receiver<crate::TransferEvent> {
        self.bus.transfer.subscribe()
    }

    /// Get the current state for rendering.
    ///
    /// This returns a clone of the state. The UI should call this
    /// in its render loop to get the latest state.
    pub fn state(&self) -> State {
        read_state(&self.state).clone()
    }

    /// Get a mutable write guard to the state for clearing one-shot fields.
    pub fn state_mut(&self) -> RwLockWriteGuard<'_, State> {
        write_state(&self.state)
    }

    /// Get a reference to the shared state Arc (for RPC server).
    pub fn state_arc(&self) -> &Arc<RwLock<State>> {
        &self.state
    }

    /// Get a reference to the command sender (for RPC server).
    pub fn command_sender(&self) -> &mpsc::UnboundedSender<Command> {
        &self.command_tx
    }

    /// Start the RPC server on the given Unix socket path.
    ///
    /// [`crate::rpc::RpcServer::start`] binds a tokio `UnixListener` and
    /// spawns the accept loop, both of which require a runtime context.
    /// This method is typically called on the UI thread (outside any
    /// reactor), so we enter the backend's connection-task runtime for the
    /// duration of the call. The spawned accept loop then lives on that
    /// runtime independently of this guard.
    #[cfg(unix)]
    pub fn start_rpc_server(&self, socket_path: std::path::PathBuf) -> anyhow::Result<crate::rpc::RpcServer> {
        let _guard = self.runtime_handle.enter();
        crate::rpc::RpcServer::start(socket_path, self.state.clone(), self.command_sink())
    }

    /// Send a command to the backend.
    ///
    /// Commands are fire-and-forget. The backend will update state
    /// asynchronously and call the repaint callback.
    pub fn send(&self, command: Command) {
        route_command(
            &self.audio_task,
            &self.sfx_library,
            &self.self_status,
            &self.command_tx,
            command,
        );
    }

    /// Build a fire-and-forget command sink that routes through
    /// [`route_command`] — the same path [`Self::send`] uses. Handed to the
    /// RPC server so external callers reach the audio task exactly as the
    /// UI does, rather than dumping raw `Command`s into the connection-task
    /// channel (which silently drops audio-domain commands).
    #[cfg(unix)]
    fn command_sink(&self) -> crate::rpc::CommandSink {
        let audio_task = self.audio_task.clone();
        let sfx_library = self.sfx_library.clone();
        let self_status = self.self_status.clone();
        let command_tx = self.command_tx.clone();
        std::sync::Arc::new(move |command| route_command(&audio_task, &sfx_library, &self_status, &command_tx, command))
    }
}

/// Shadow state machine for the Mumble-style mute/deafen interlock.
///
/// The invariants live here — in the single command router every entry point
/// (UI, hotkeys, RPC socket) funnels through — rather than being scattered
/// across the audio task and connection task:
///
/// - **Deafen implies mute.** Deafening while unmuted mutes you and
///   remembers that the mute was deafen-induced.
/// - **Undeafen restores the pre-deafen mute state.** If you were unmuted
///   before deafening, undeafening unmutes you again; an explicit mute
///   (before or during the deafen) sticks.
/// - **Unmuting while deafened also undeafens.** You can never end up
///   transmitting while unable to hear.
///
/// The router translates `SetMuted`/`SetDeafened` into primitive audio-task
/// commands for each flag plus a single [`Command::SyncSelfStatus`] carrying
/// the authoritative post-interlock pair for the server, so the wire update
/// never races the projection. This shadow is the interlock's source of
/// truth for "current" mute/deafen — reading the shared `State` here would
/// race the async projection.
#[derive(Debug, Default)]
struct SelfStatusInterlock {
    muted: bool,
    deafened: bool,
    /// Mute state to restore when undeafening. Only meaningful while
    /// `deafened`; captured at the deafen edge and updated by an explicit
    /// mute while deafened (which should stick past the undeafen).
    pre_deafen_muted: bool,
}

impl SelfStatusInterlock {
    /// Apply a user mute/unmute request; returns the resulting
    /// `(muted, deafened)` pair.
    fn apply_mute(&mut self, muted: bool) -> (bool, bool) {
        self.muted = muted;
        if self.deafened {
            if muted {
                // Explicit mute while deafened sticks past the undeafen.
                self.pre_deafen_muted = true;
            } else {
                // Unmuting while deafened undeafens too.
                self.deafened = false;
            }
        }
        (self.muted, self.deafened)
    }

    /// Apply a user deafen/undeafen request; returns the resulting
    /// `(muted, deafened)` pair.
    fn apply_deafen(&mut self, deafened: bool) -> (bool, bool) {
        if deafened && !self.deafened {
            self.pre_deafen_muted = self.muted;
            self.deafened = true;
            self.muted = true;
        } else if !deafened && self.deafened {
            self.deafened = false;
            self.muted = self.pre_deafen_muted;
        }
        (self.muted, self.deafened)
    }
}

/// Route a fire-and-forget [`Command`] to the right subsystem: audio-domain
/// commands go straight to the audio task (SFX via the library), everything
/// else falls through to the connection task. Single source of truth shared
/// by [`BackendHandle::send`] and the RPC server's command sink — any caller
/// that bypasses this (e.g. sending raw into `command_tx`) will have audio
/// commands like mute/deafen/transmit silently never reach the audio task.
fn route_command(
    audio_task: &AudioTaskHandle,
    sfx_library: &crate::sfx::SfxLibrary,
    self_status: &std::sync::Mutex<SelfStatusInterlock>,
    command_tx: &mpsc::UnboundedSender<Command>,
    command: Command,
) {
    {
        // Route audio-related commands to the audio task
        match &command {
            Command::RefreshAudioDevices => {
                audio_task.send(AudioCommand::RefreshDevices);
                return;
            }
            Command::SetInputDevice { device_id } => {
                audio_task.send(AudioCommand::SetInputDevice {
                    device_id: device_id.clone(),
                });
                return;
            }
            Command::SetOutputDevice { device_id } => {
                audio_task.send(AudioCommand::SetOutputDevice {
                    device_id: device_id.clone(),
                });
                return;
            }
            Command::SetVoiceMode { mode } => {
                audio_task.send(AudioCommand::SetVoiceMode { mode: *mode });
                return;
            }
            // Mute/deafen run through the interlock (see
            // `SelfStatusInterlock`): the router derives the full
            // post-interlock flag pair, drives the audio task with primitive
            // per-flag commands (which no-op + skip events when unchanged),
            // and hands the connection task the authoritative pair via
            // `SyncSelfStatus` so the server update can't race the
            // projection.
            Command::SetMuted { muted } => {
                let (m, d) = match self_status.lock() {
                    Ok(mut st) => st.apply_mute(*muted),
                    Err(p) => p.into_inner().apply_mute(*muted),
                };
                // Undeafen (if implied) first so playback is already coming
                // back up when the unmute lands.
                audio_task.send(AudioCommand::SetDeafened { deafened: d });
                audio_task.send(AudioCommand::SetMuted { muted: m });
                let _ = command_tx.send(Command::SyncSelfStatus { muted: m, deafened: d });
                return;
            }
            Command::SetDeafened { deafened } => {
                let (m, d) = match self_status.lock() {
                    Ok(mut st) => st.apply_deafen(*deafened),
                    Err(p) => p.into_inner().apply_deafen(*deafened),
                };
                audio_task.send(AudioCommand::SetDeafened { deafened: d });
                audio_task.send(AudioCommand::SetMuted { muted: m });
                let _ = command_tx.send(Command::SyncSelfStatus { muted: m, deafened: d });
                return;
            }
            Command::MuteUser { user_id } => {
                audio_task.send(AudioCommand::MuteUser { user_id: *user_id });
                return;
            }
            Command::UnmuteUser { user_id } => {
                audio_task.send(AudioCommand::UnmuteUser { user_id: *user_id });
                return;
            }
            Command::StartTransmit => {
                audio_task.send(AudioCommand::StartTransmit);
                return;
            }
            Command::StopTransmit => {
                audio_task.send(AudioCommand::StopTransmit);
                return;
            }
            Command::UpdateAudioSettings { settings } => {
                audio_task.send(AudioCommand::UpdateSettings {
                    settings: settings.clone(),
                });
                return;
            }
            Command::ResetAudioStats => {
                audio_task.send(AudioCommand::ResetStats);
                return;
            }
            Command::UpdateTxPipeline { config } => {
                audio_task.send(AudioCommand::UpdateTxPipeline { config: config.clone() });
                return;
            }
            Command::UpdateRxPipelineDefaults { config } => {
                audio_task.send(AudioCommand::UpdateRxPipelineDefaults { config: config.clone() });
                return;
            }
            Command::UpdateUserRxConfig { user_id, config } => {
                audio_task.send(AudioCommand::UpdateUserRxConfig {
                    user_id: *user_id,
                    config: config.clone(),
                });
                return;
            }
            Command::ClearUserRxOverride { user_id } => {
                audio_task.send(AudioCommand::ClearUserRxOverride { user_id: *user_id });
                return;
            }
            Command::SetUserVolume { user_id, volume_db } => {
                audio_task.send(AudioCommand::SetUserVolume {
                    user_id: *user_id,
                    volume_db: *volume_db,
                });
                return;
            }
            Command::PlaySfx { kind, volume } => {
                if let Some(samples) = sfx_library.get(*kind) {
                    let scaled: Vec<f32> = samples.iter().map(|s| s * volume).collect();
                    audio_task.send(AudioCommand::PlaySfx { samples: scaled });
                }
                return;
            }
            Command::StartMicPreview { device_id } => {
                audio_task.send(AudioCommand::StartMicPreview {
                    device_id: device_id.clone(),
                });
                return;
            }
            Command::StopMicPreview => {
                audio_task.send(AudioCommand::StopMicPreview);
                return;
            }
            Command::PlayOutputTestSound { device_id } => {
                audio_task.send(AudioCommand::PlayOutputTest {
                    device_id: device_id.clone(),
                    samples: crate::sfx::output_test_chime(),
                });
                return;
            }
            Command::RetryAudioDevice { kind } => {
                audio_task.send(AudioCommand::RetryDevice { kind: *kind });
                return;
            }
            _ => {}
        }
    }

    // Forward non-audio commands to connection task
    let _ = command_tx.send(command);
}

impl<P: Platform> BackendHandle<P> {
    /// Check if we are currently connected.
    pub fn is_connected(&self) -> bool {
        read_state(&self.state).connection.is_connected()
    }

    /// Get our user ID if connected.
    pub fn my_user_id(&self) -> Option<u64> {
        read_state(&self.state).my_user_id
    }

    /// Get our current room ID if in a room.
    pub fn my_room_id(&self) -> Option<Uuid> {
        read_state(&self.state).my_room_id
    }

    /// Snapshot the current set of file transfers (uploads + downloads).
    /// Returns an empty vec when no plugin is installed (i.e. while
    /// disconnected). The plugin's own internal lock is held briefly.
    pub fn transfers(&self) -> Vec<TransferStatus> {
        let guard = match self.file_transfer.read() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        guard.as_ref().map(|ft| ft.transfers()).unwrap_or_default()
    }

    /// Cancel an in-flight transfer. `delete_files=true` also removes
    /// any partially-downloaded data from disk.
    pub fn cancel_transfer(&self, id: &TransferId, delete_files: bool) -> anyhow::Result<()> {
        let guard = match self.file_transfer.read() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        match guard.as_ref() {
            Some(ft) => ft.cancel(id, delete_files),
            None => anyhow::bail!("file transfer plugin not available (not connected)"),
        }
    }

    /// Local file path for a completed transfer, if known. Used by the
    /// UI's "show in folder" / "open" affordances on the transfers
    /// panel and the chat-card download button.
    pub fn transfer_file_path(&self, id: &TransferId) -> Option<std::path::PathBuf> {
        let guard = match self.file_transfer.read() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        guard.as_ref().and_then(|ft| ft.get_file_path(id).ok())
    }

    /// Push a [`BackendEvent`] onto the UI-facing event channel.
    ///
    /// Background tasks call this to surface errors, progress notices,
    /// or other non-blocking notifications to the UI. The UI drains the
    /// channel each frame via the receiver obtained from
    /// [`Self::take_event_receiver`].
    pub fn push_event(&self, event: BackendEvent) {
        let _ = self.event_tx.send(event);
        // Schedule a frame so the UI drains and shows this event promptly
        // even when otherwise idle (no accompanying `State` change).
        (self.repaint)();
    }

    /// Hand ownership of the event receiver to the caller.
    ///
    /// Should be called once at UI startup. Subsequent calls return
    /// `None` (the receiver has already been moved out).
    pub fn take_event_receiver(&self) -> Option<mpsc::UnboundedReceiver<BackendEvent>> {
        match self.event_rx.lock() {
            Ok(mut g) => g.take(),
            Err(p) => p.into_inner().take(),
        }
    }
}

impl<P: Platform> Drop for BackendHandle<P> {
    fn drop(&mut self) {
        // Tell the connection task to flush a graceful Disconnect and exit,
        // then wait for its thread before we let the process tear down the
        // tokio runtime. Without this the runtime is dropped mid-shutdown
        // and the server only notices us missing after its idle timeout.
        let _ = self.command_tx.send(Command::Shutdown);
        if let Some(thread) = self.runtime_thread.take() {
            let _ = thread.join();
        }
    }
}

/// Acquire a read lock on the state, recovering from lock poisoning.
pub(crate) fn read_state(state: &Arc<RwLock<State>>) -> RwLockReadGuard<'_, State> {
    match state.read() {
        Ok(guard) => guard,
        Err(poisoned) => {
            warn!("State RwLock was poisoned (read), recovering");
            poisoned.into_inner()
        }
    }
}

/// Acquire a write lock on the state, recovering from lock poisoning.
pub(crate) fn write_state(state: &Arc<RwLock<State>>) -> RwLockWriteGuard<'_, State> {
    match state.write() {
        Ok(guard) => guard,
        Err(poisoned) => {
            warn!("State RwLock was poisoned (write), recovering");
            poisoned.into_inner()
        }
    }
}

/// Best-effort send of a `proto::Disconnect` envelope. Used during shutdown
/// so the server can evict us immediately instead of waiting on the QUIC
/// idle timeout. A failure here is non-fatal: the subsequent `transport.close()`
/// still trips the server's connection-loss path, just without the named reason.
async fn send_disconnect_envelope<T: rumble_client_traits::transport::Transport>(transport: &mut T, reason: &str) {
    let env = proto::Envelope {
        state_hash: Vec::new(),
        payload: Some(Payload::Disconnect(proto::Disconnect {
            reason: reason.to_string(),
        })),
    };
    if let Err(e) = send_envelope(transport, &env).await {
        debug!("Failed to send Disconnect envelope during shutdown: {}", e);
    }
}

/// Most-recent-messages window for a peer-to-peer chat-history share.
/// The session log itself is unbounded; the share is capped because it
/// serializes into a single chat-message envelope subject to the
/// 16 MiB protocol frame limit. 500 comfortably exceeds the old
/// 100-message log cap while staying far below the frame ceiling.
const SHARE_HISTORY_MAX_MESSAGES: usize = 500;

/// How long to wait for the connect/auth handshake before giving up.
/// A hung handshake (TCP/QUIC connect that never completes, or a server
/// that accepts the connection but never answers ServerHello/auth) would
/// otherwise leave the UI stuck on "Connecting…" until the QUIC idle
/// timeout. On timeout we fall back to Disconnected so the user can retry.
const HANDSHAKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// How long the receiver task waits on a single reliable-stream `recv`
/// before actively probing connection liveness.
///
/// A healthy connection can be legitimately quiet: the server only pushes
/// reliable-stream frames on state changes (there is no periodic
/// app-level keepalive *to* the client), and QUIC's own keepalive lives
/// at the transport layer and never surfaces as a `recv()` frame. So a
/// silent `recv` does **not** by itself mean the peer is gone — declaring
/// loss on bare silence would falsely disconnect an idle-but-healthy
/// client. On elapse we instead send a liveness probe and only treat a
/// *probe send failure* as connection loss (see the receiver loop). This
/// mirrors the server, which sends us an empty frame on its own 30s read
/// silence; kept below that so our probe also refreshes the server timer.
const RECV_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// Send an envelope over the (possibly-absent) transport, treating any
/// failure — or an already-gone transport — as connection loss.
///
/// This is the single chokepoint that makes degraded-connection send
/// errors *visible* (Blocker 1): previously each call site logged the
/// error and continued while the UI still showed "Connected." On failure
/// we tear down the transport, notify the audio task, and emit
/// `ConnectionLost` + a state wipe through the projection — the same
/// shape the receiver task uses when the read side drops — so the UI
/// transitions to ConnectionLost and the user can reconnect.
///
/// Returns `true` if the send succeeded, `false` if the connection was
/// lost (transport now `None`). Most callers ignore the bool: the next
/// command they handle will see `transport` is `None` and no-op.
async fn send_tracked<T: rumble_client_traits::transport::Transport>(
    transport: &mut Option<T>,
    local_close: &Option<Arc<AtomicBool>>,
    env: &proto::Envelope,
    bus: &crate::projection::EventBus,
    audio_task: &AudioTaskHandle,
) -> bool {
    let Some(t) = transport.as_mut() else {
        // No live connection — nothing to send. Not itself a new loss
        // event (we already transitioned when the transport went away).
        return false;
    };
    match send_envelope(t, env).await {
        Ok(()) => true,
        Err(e) => {
            warn!("send failed, treating connection as lost: {}", e);
            // Set the local-close flag *before* closing: the receiver
            // task wakes on the dying connection and would otherwise
            // emit a generic "Connection closed" ConnectionLost over
            // the informative send error emitted below.
            if let Some(flag) = local_close {
                flag.store(true, Ordering::SeqCst);
            }
            // Take and close the dead transport: subsequent commands
            // no-op instead of repeatedly hitting the broken stream,
            // and the close tears the QUIC connection down server-side
            // (a failed stream write does not imply the connection
            // itself is gone). The remaining task-local cleanup (the
            // file-transfer plugin) follows via the teardown request
            // the receiver task sends once it observes this close.
            if let Some(t) = transport.take() {
                t.close().await;
            }
            audio_task.send(AudioCommand::ConnectionClosed);
            let _ = bus.connection.send(crate::ConnectionEvent::ConnectionLost {
                error: format!("Send failed: {e}"),
            });
            // Wipe room/user state via the projection so the UI clears
            // rooms/users/membership atomically (mirrors run_receiver_task).
            let _ = bus.room.send(crate::RoomEvent::FullStateReplaced {
                rooms: Vec::new(),
                users: Vec::new(),
                groups: Vec::new(),
                slash_commands: Vec::new(),
                per_room_permissions: HashMap::new(),
            });
            false
        }
    }
}

/// The main connection task that handles QUIC communication (reliable streams only).
///
/// This task manages:
/// - QUIC connection lifecycle
/// - Reliable protocol messages (via streams)
/// - State synchronization
///
/// Internal feedback channel from upload-watcher tasks back into the
/// connection task. The watcher polls `ft.transfers()` and, once an
/// upload finishes successfully, asks the connection task to broadcast
/// the corresponding chat message. Failure does not flow through this
/// channel: the sender's SenderDraft card reads the error directly from
/// the plugin's TransferStatus. Lives entirely inside
/// [`run_connection_task`].
#[derive(Debug)]
enum DeferredAction {
    /// Upload finished successfully — broadcast the chat envelope and
    /// insert a SenderMirror of the message in local state so
    /// late-joining peers can fetch it via history sync.
    FinalizeShareUpload {
        message_id: [u8; 16],
        attachment: rumble_protocol::ChatAttachment,
        sender: String,
        timestamp: std::time::SystemTime,
    },
}

/// Internal notification from a receiver task back into the connection
/// task: the connection it was reading from is gone (stream EOF, read
/// error, or a close triggered elsewhere), so the connection task must
/// release its task-local resources — close the transport, drop the
/// file-transfer plugin, retire the close flag. The receiver task has no
/// other channel to those locals; without this, a receiver-detected loss
/// leaves a zombie session: `transport.is_some()` keeps passing (chat
/// appends locally while the write blackholes) and, after a bare stream
/// FIN, the QUIC keep-alive holds the connection open as a ghost presence
/// on the server.
///
/// Not part of the public [`Command`] API. Tagged with the connection
/// generation so a notification that races a reconnect is recognized as
/// stale: a teardown for connection N must never release connection N+1.
#[derive(Debug)]
struct TeardownRequest {
    generation: u64,
}

/// Parameters of the most recent user-initiated connect (or certificate
/// acceptance). Kept by the connection task so the automatic reconnect
/// loop can retry the same server/identity after an unexpected loss.
#[derive(Clone)]
struct ConnectParams {
    addr: String,
    name: String,
    public_key: [u8; 32],
    password: Option<String>,
}

/// Why a connect attempt was started. Decides how its failure surfaces:
/// manual attempts report `ConnectionLost` and stop; reconnect attempts
/// reschedule themselves with exponential backoff.
#[derive(Clone, Copy, Debug)]
enum AttemptKind {
    /// Explicit user action — `Command::Connect` or `AcceptCertificate`.
    Manual,
    /// Automatic retry after an unexpected connection loss; carries the
    /// 1-based attempt number.
    Reconnect { attempt: u32 },
}

/// What [`connect_to_server`] hands back on success.
type ConnectSuccess<T> = (
    T,   // connected transport
    u64, // user_id
    Vec<rumble_protocol::Room>,
    Vec<rumble_protocol::User>,
    Vec<rumble_protocol::Group>,
    Vec<rumble_protocol::SlashCommand>,
    SessionIdentity,
);

/// A completed connect attempt, delivered from its spawned task back into
/// the connection task's select loop. Attempts run off-task so the command
/// loop stays responsive (cancel, disconnect, a superseding connect) while
/// a handshake is in flight. Tagged with the attempt generation so a
/// result that raced a newer connect/cancel is recognized as stale — its
/// transport is closed instead of installed.
struct ConnectAttempt<T> {
    generation: u64,
    kind: AttemptKind,
    params: ConnectParams,
    /// Holder the TLS verifier fills in when the server presented an
    /// unknown self-signed certificate (drives the accept-cert prompt).
    captured_cert: CapturedCert,
    result: anyhow::Result<ConnectSuccess<T>>,
}

/// A scheduled auto-reconnect: attempt number and when to fire.
struct PendingReconnect {
    attempt: u32,
    deadline: tokio::time::Instant,
}

/// Ceiling for the reconnect backoff schedule.
const RECONNECT_MAX_BACKOFF: std::time::Duration = std::time::Duration::from_secs(30);

/// Delay before reconnect attempt `n` (1-based): 1s, 2s, 4s, … capped at
/// [`RECONNECT_MAX_BACKOFF`].
fn reconnect_backoff(attempt: u32) -> std::time::Duration {
    let exp = attempt.saturating_sub(1).min(5); // 2^5 = 32s, above the cap
    std::time::Duration::from_secs(1u64 << exp).min(RECONNECT_MAX_BACKOFF)
}

/// Spawn a connect attempt as its own task, bounded by
/// [`HANDSHAKE_TIMEOUT`]. The outcome (success, failure, or timeout — a
/// timeout is reported as a plain failure so every connect error takes
/// the same visible path) is delivered through `result_tx`; the caller
/// decides what to do with it based on the tagged generation and kind.
fn spawn_connect_attempt<T: Transport>(
    generation: u64,
    kind: AttemptKind,
    params: ConnectParams,
    config: ConnectConfig,
    key_signer: Arc<dyn KeySigning>,
    result_tx: mpsc::UnboundedSender<ConnectAttempt<T>>,
) {
    let captured_cert = new_captured_cert();
    let captured_for_task = captured_cert.clone();
    tokio::spawn(async move {
        let result = match tokio::time::timeout(
            HANDSHAKE_TIMEOUT,
            connect_to_server::<T>(
                &params.addr,
                &params.name,
                &params.public_key,
                key_signer.as_ref(),
                params.password.as_deref(),
                &config,
                captured_for_task,
            ),
        )
        .await
        {
            Ok(r) => r,
            Err(_elapsed) => Err(anyhow::anyhow!(
                "Connection to {} timed out after {}s",
                params.addr,
                HANDSHAKE_TIMEOUT.as_secs()
            )),
        };
        let _ = result_tx.send(ConnectAttempt {
            generation,
            kind,
            params,
            captured_cert,
            result,
        });
    });
}

/// Install a freshly-authenticated session into the connection task:
/// emit the `Connected` + `FullStateReplaced` transitions on the bus,
/// notify the audio task, create the file-transfer plugin, and spawn the
/// receiver and stream-dispatch tasks. Returns
/// `(transport, close_flag, file_transfer_plugin)` for the caller to
/// store in its task locals (the caller also publishes the plugin to the
/// shared slot). Shared by every path that lands a session: manual
/// connect, certificate-acceptance retry, and automatic reconnect.
#[allow(clippy::too_many_arguments)] // private helper; bundling its args would just push churn
fn install_session<P: Platform>(
    mut new_transport: P::Transport,
    user_id: u64,
    rooms: Vec<rumble_protocol::Room>,
    users: Vec<rumble_protocol::User>,
    groups: Vec<rumble_protocol::Group>,
    slash_commands: Vec<rumble_protocol::SlashCommand>,
    session_public_key: [u8; 32],
    session_id: [u8; 32],
    config: &ConnectConfig,
    audio_task: &AudioTaskHandle,
    state: &Arc<RwLock<State>>,
    command_tx: &mpsc::UnboundedSender<Command>,
    file_transfer_slot: &Arc<RwLock<Option<Arc<dyn FileTransferPlugin>>>>,
    events: &EventSink,
    bus: &crate::projection::EventBus,
    teardown_tx: &mpsc::UnboundedSender<TeardownRequest>,
    ft_speed_limits: &rumble_client_traits::TransferSpeedLimits,
    conn_gen: &mut u64,
) -> (P::Transport, Arc<AtomicBool>, Option<Arc<dyn FileTransferPlugin>>) {
    // Connection-identity transition via the projection.
    let _ = bus.connection.send(crate::ConnectionEvent::Connected {
        server_name: "Rumble Server".to_string(),
        user_id,
        session_public_key,
        session_id,
    });
    // Pre-compute our room from the connect-time user list (falling back
    // to root if missing).
    let my_room_uuid = users
        .iter()
        .find(|u| u.user_id == user_id)
        .map(|u| u.current_room)
        .unwrap_or(ROOT_ROOM_UUID);

    // Per-room effective permissions for the FullStateReplaced payload
    // (server-computed).
    let mut per_room_permissions: HashMap<Uuid, u32> = HashMap::new();
    for room in &rooms {
        per_room_permissions.insert(room.id, room.effective_permissions);
    }

    let _ = bus.room.send(crate::RoomEvent::FullStateReplaced {
        rooms,
        users,
        groups,
        slash_commands,
        per_room_permissions,
    });
    let _ = bus
        .room
        .send(crate::RoomEvent::SelfMovedToRoom { room_id: my_room_uuid });

    // Notify audio task of new connection
    audio_task.send(AudioCommand::ConnectionEstablished {
        datagram: Arc::new(new_transport.datagram_handle()),
        my_user_id: user_id,
    });

    // Split off the receive stream for the receiver task
    let recv_stream = new_transport.take_recv();

    // Get bi-stream handles: one for dispatch, one for the relay plugin
    let bi_handle = new_transport.bi_stream_handle();
    let opener_handle = new_transport.bi_stream_handle();

    // Create the file transfer relay plugin (if platform supports it)
    let downloads_dir = config
        .download_dir
        .clone()
        .unwrap_or_else(|| std::env::temp_dir().join("rumble_downloads"));
    let opener: Arc<dyn rumble_client_traits::StreamOpener> =
        Arc::new(rumble_client_traits::BiStreamOpener::new(opener_handle));
    let event_sink = plugin_event_sink(events.clone(), bus.clone());
    let ft_arc: Option<Arc<dyn FileTransferPlugin>> =
        P::create_file_transfer_plugin(opener, downloads_dir, Some(event_sink), ft_speed_limits.clone());

    // Seed the plugin's room id from the connect-time computation above,
    // NOT from `state.my_room_id`: the projection applies `SelfMovedToRoom`
    // asynchronously, so a state read here can race it and miss — leaving
    // the plugin without a room id until the next room change. Later moves
    // arrive via the receiver task (spawned below), so the projection
    // always finds the slot populated for them.
    if let Some(ft) = &ft_arc {
        ft.set_room_id(my_room_uuid.to_string());
    }

    let ft_for_dispatch: Option<Arc<dyn FileTransferPlugin>> = ft_arc.clone();

    // Spawn receiver task for reliable messages
    let close_flag = Arc::new(AtomicBool::new(false));
    *conn_gen += 1;
    let teardown_tx_clone = teardown_tx.clone();
    let generation = *conn_gen;
    let state_clone = state.clone();
    let audio_task_clone = audio_task.clone();
    let command_tx_clone = command_tx.clone();
    let ft_slot_for_recv = file_transfer_slot.clone();
    let bus_for_recv = bus.clone();
    let close_flag_for_recv = close_flag.clone();
    tokio::spawn(async move {
        run_receiver_task(
            recv_stream,
            state_clone,
            audio_task_clone,
            command_tx_clone,
            ft_slot_for_recv,
            bus_for_recv,
            close_flag_for_recv,
            teardown_tx_clone,
            generation,
        )
        .await;
    });

    // Spawn stream dispatch task for server-initiated bi-directional streams
    tokio::spawn(async move {
        run_stream_dispatch(bi_handle, ft_for_dispatch).await;
    });

    (new_transport, close_flag, ft_arc)
}

/// A [`BackendEvent`] sender that also schedules a UI frame.
///
/// The UI drains the `BackendEvent` channel only while building a frame,
/// so under push-driven (0fps-idle) redraw every send must itself poke the
/// repaint callback or the event (a toast, a transfer-stage change) would
/// not surface until some unrelated repaint. Bundling the poke into one
/// `send` keeps that invariant in a single place rather than at every call
/// site. Mirrors what [`BackendHandle::push_event`] does for the
/// handle-owned sender.
#[derive(Clone)]
struct EventSink {
    tx: mpsc::UnboundedSender<BackendEvent>,
    repaint: Arc<dyn Fn() + Send + Sync>,
}

impl EventSink {
    fn send(&self, event: BackendEvent) {
        let _ = self.tx.send(event);
        (self.repaint)();
    }
}

/// It notifies the audio task when a connection is established or closed.
#[allow(clippy::too_many_arguments)] // private helper; bundling its args would just push churn
async fn run_connection_task<P: Platform>(
    mut command_rx: mpsc::UnboundedReceiver<Command>,
    command_tx: mpsc::UnboundedSender<Command>,
    state: Arc<RwLock<State>>,
    mut config: ConnectConfig,
    key_signer: Arc<dyn KeySigning>,
    audio_task: AudioTaskHandle,
    file_transfer_slot: Arc<RwLock<Option<Arc<dyn FileTransferPlugin>>>>,
    events: EventSink,
    bus: crate::projection::EventBus,
    // Shared mute/deafen interlock (see [`SelfStatusInterlock`]). Read at
    // session install to re-assert the pair on the fresh session — the
    // server initializes every session unmuted/undeafened, while the
    // interlock and audio task preserve the user's state across reconnects.
    self_status: std::sync::Arc<std::sync::Mutex<SelfStatusInterlock>>,
) {
    // Connection state
    let mut transport: Option<P::Transport> = None;
    // Set to `true` by a *local* teardown (Disconnect/Shutdown) before the
    // transport is closed, so the receiver task can tell an intentional
    // close (→ `Disconnected`) apart from an unexpected drop
    // (→ `ConnectionLost`). A fresh flag is minted per connection; the
    // receiver task holds a clone. Reading `State.connection` for this is
    // racy — the projection applies the connection bus asynchronously, so
    // the receiver routinely observes stale "Connected" state and clobbers
    // a clean `Disconnected` with a spurious `ConnectionLost`.
    let mut local_close: Option<Arc<AtomicBool>> = None;
    let mut client_name = String::new();
    let mut _session_identity: Option<SessionIdentity> = None;
    let mut file_transfer: Option<Arc<dyn FileTransferPlugin>> = None;
    // Live-updatable file-transfer bandwidth caps. One handle for the
    // task's whole lifetime: every plugin we create gets a clone, so a
    // `SetFileTransferSpeedLimits` command applies to in-flight transfers
    // on the current connection *and* to future connections.
    let ft_speed_limits =
        rumble_client_traits::TransferSpeedLimits::new(config.download_speed_limit, config.upload_speed_limit);
    // Write the active plugin into the shared slot so the UI thread
    // can call `transfers()` / `cancel()` / `get_file_path()` directly
    // without going through the command channel.
    let publish_ft = |ft: &Option<Arc<dyn FileTransferPlugin>>| {
        let mut slot = match file_transfer_slot.write() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        *slot = ft.clone();
    };

    // Channel for upload-watcher tasks to feed back results that have to
    // be handled inside the connection task (e.g. broadcasting the
    // FileOffer envelope, which requires `transport`).
    let (deferred_tx, mut deferred_rx) = mpsc::unbounded_channel::<DeferredAction>();

    // Channel for receiver tasks to request teardown of the connection
    // they were reading from (see [`TeardownRequest`]). `conn_gen`
    // identifies the connection currently owned by this task; it is
    // bumped on every successful connect so a request tagged with an
    // older generation is provably about an already-replaced connection.
    let (teardown_tx, mut teardown_rx) = mpsc::unbounded_channel::<TeardownRequest>();
    let mut conn_gen: u64 = 0;

    // Channel for spawned connect attempts to deliver their outcome (see
    // [`ConnectAttempt`]). `attempt_gen` identifies the newest attempt;
    // bumping it (new connect, cancel, disconnect) orphans anything still
    // in flight.
    let (connect_result_tx, mut connect_result_rx) = mpsc::unbounded_channel::<ConnectAttempt<P::Transport>>();
    let mut attempt_gen: u64 = 0;

    // Auto-reconnect bookkeeping. `last_connect` remembers the params of
    // the most recent user-initiated connect; `reconnect` is the pending
    // backoff timer; `intentional_close` marks that the next teardown
    // request for the current connection is the result of a local,
    // deliberate close (Disconnect / a superseding Connect) and must not
    // engage the reconnect loop. Reset on every installed session.
    let mut last_connect: Option<ConnectParams> = None;
    let mut reconnect: Option<PendingReconnect> = None;
    let mut intentional_close = false;

    loop {
        tokio::select! {
            Some(td) = teardown_rx.recv() => {
                // Requests for anything but the current connection are
                // stale — the resources they refer to are already gone
                // (Disconnect ran, or a new connection replaced them).
                if td.generation == conn_gen {
                    // The receiver task has already emitted ConnectionLost
                    // + the state wipe and notified the audio task; what
                    // remains is releasing the connection-task locals.
                    // Closing the transport matters even though the read
                    // side is gone: after a server-side stream FIN the
                    // QUIC connection itself is still alive (kept up by
                    // the keep-alive), so without an explicit close the
                    // server would hold a ghost presence indefinitely.
                    if let Some(flag) = local_close.take() {
                        flag.store(true, Ordering::SeqCst);
                    }
                    if let Some(t) = transport.take() {
                        t.close().await;
                    }
                    file_transfer = None;
                    publish_ft(&file_transfer);

                    // Unexpected end of an established session → engage
                    // auto-reconnect, unless this task initiated the close
                    // or the server threw us out on purpose (kick/ban —
                    // `state.kicked` is set by the projection from the
                    // UserKicked message that precedes the server's close;
                    // re-checked at fire time to close the tiny window
                    // where the projection hasn't applied it yet).
                    if !intentional_close && reconnect.is_none() {
                        if read_state(&state).kicked.is_some() {
                            info!("Not auto-reconnecting: kicked by server");
                        } else if let Some(params) = last_connect.as_ref() {
                            let delay = reconnect_backoff(1);
                            info!(addr = %params.addr, delay_s = delay.as_secs(), "Connection lost; scheduling auto-reconnect");
                            let _ = bus.connection.send(crate::ConnectionEvent::ReconnectPending {
                                server_addr: params.addr.clone(),
                                attempt: 1,
                                error: None,
                            });
                            reconnect = Some(PendingReconnect {
                                attempt: 1,
                                deadline: tokio::time::Instant::now() + delay,
                            });
                        }
                    }
                }
            }
            // Pending auto-reconnect timer. Idles forever when no
            // reconnect is scheduled.
            _ = async {
                match reconnect.as_ref() {
                    Some(p) => tokio::time::sleep_until(p.deadline).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                let Some(pending) = reconnect.take() else { continue };
                // A manual connect may have raced the timer and already
                // installed a session — nothing to do.
                if transport.is_some() {
                    continue;
                }
                // Kick/ban suppression (see the teardown branch): by the
                // time the first backoff elapses the projection has long
                // since applied any Kicked event that raced scheduling.
                if read_state(&state).kicked.is_some() {
                    info!("Abandoning auto-reconnect: kicked by server");
                    let _ = bus.connection.send(crate::ConnectionEvent::ConnectionLost {
                        error: "Disconnected by server".to_string(),
                    });
                    continue;
                }
                let Some(params) = last_connect.clone() else { continue };
                info!(attempt = pending.attempt, addr = %params.addr, "Attempting automatic reconnect");
                attempt_gen += 1;
                spawn_connect_attempt::<P::Transport>(
                    attempt_gen,
                    AttemptKind::Reconnect { attempt: pending.attempt },
                    params,
                    config.clone(),
                    key_signer.clone(),
                    connect_result_tx.clone(),
                );
            }
            Some(attempt) = connect_result_rx.recv() => {
                if attempt.generation != attempt_gen {
                    // Superseded while in flight (newer connect, cancel,
                    // or disconnect). If it succeeded anyway, close the
                    // orphaned transport so the server doesn't keep a
                    // ghost presence.
                    if let Ok((t, ..)) = attempt.result {
                        debug!("Discarding stale connect attempt result");
                        tokio::spawn(async move { t.close().await; });
                    }
                    continue;
                }
                match attempt.result {
                    Ok((new_transport, user_id, rooms, users, groups, slash_commands, session_info)) => {
                        let (t, close_flag, ft) = install_session::<P>(
                            new_transport,
                            user_id,
                            rooms,
                            users,
                            groups,
                            slash_commands,
                            session_info.session_public_key,
                            session_info.session_id,
                            &config,
                            &audio_task,
                            &state,
                            &command_tx,
                            &file_transfer_slot,
                            &events,
                            &bus,
                            &teardown_tx,
                            &ft_speed_limits,
                            &mut conn_gen,
                        );
                        transport = Some(t);
                        local_close = Some(close_flag);
                        file_transfer = ft;
                        publish_ft(&file_transfer);
                        client_name = attempt.params.name.clone();
                        _session_identity = Some(session_info);
                        intentional_close = false;
                        reconnect = None;
                        // Re-assert the interlock's mute/deafen pair on the
                        // fresh session (the server starts every session
                        // unmuted; local state survives reconnects). Routed
                        // through SyncSelfStatus so it can't race a user
                        // toggle already queued behind this arm.
                        {
                            let (m, d) = match self_status.lock() {
                                Ok(g) => (g.muted, g.deafened),
                                Err(p) => {
                                    let g = p.into_inner();
                                    (g.muted, g.deafened)
                                }
                            };
                            if m || d {
                                let _ = command_tx.send(Command::SyncSelfStatus { muted: m, deafened: d });
                            }
                        }
                        if matches!(attempt.kind, AttemptKind::Reconnect { .. }) {
                            info!(addr = %attempt.params.addr, "Automatic reconnect succeeded");
                            let _ = bus.chat.send(crate::ChatEvent::SystemNotice {
                                text: format!("Reconnected to {}", attempt.params.addr),
                            });
                        }
                    }
                    Err(e) => {
                        // An unknown self-signed certificate needs the user
                        // regardless of what kind of attempt hit it — for a
                        // reconnect it means the server's cert changed while
                        // we were away, so the automatic loop must stop and
                        // hand over to the accept-cert prompt.
                        if let Some(cert_info) = take_captured_cert(&attempt.captured_cert) {
                            info!("Self-signed certificate detected, prompting user for acceptance");
                            let pending = PendingCertificate {
                                certificate_der: cert_info.certificate_der,
                                fingerprint: cert_info.fingerprint,
                                server_name: cert_info.server_name,
                                server_addr: attempt.params.addr.clone(),
                                username: attempt.params.name.clone(),
                                password: attempt.params.password.clone(),
                                public_key: attempt.params.public_key,
                            };
                            let _ = bus.connection.send(crate::ConnectionEvent::CertificatePending {
                                cert_info: pending,
                            });
                            continue;
                        }
                        match attempt.kind {
                            AttemptKind::Manual => {
                                // Full error chain (`{:#}`) so the real cause
                                // — DNS, TLS, refused, timeout — survives
                                // into the UI instead of just the outermost
                                // context line.
                                if is_cert_error_message(&e) {
                                    // Cert verification error but we didn't
                                    // capture the cert — shouldn't happen,
                                    // but log and treat as connection failure.
                                    error!("Certificate verification error but no cert captured: {:#}", e);
                                    let _ = bus.connection.send(crate::ConnectionEvent::ConnectionLost {
                                        error: format!("Certificate error: {e:#}"),
                                    });
                                } else {
                                    error!("Connection failed: {:#}", e);
                                    let _ = bus.connection.send(crate::ConnectionEvent::ConnectionLost {
                                        error: format!("{e:#}"),
                                    });
                                    let _ = bus.chat.send(crate::ChatEvent::SystemNotice {
                                        text: format!("Failed to connect to {}: {e:#}", attempt.params.addr),
                                    });
                                }
                            }
                            AttemptKind::Reconnect { attempt: n } => {
                                // A definitive auth rejection (banned key,
                                // changed server password, deregistered
                                // identity) cannot succeed on retry — stop
                                // the loop and land in ConnectionLost like a
                                // manual failure, instead of hammering the
                                // server every 30s forever.
                                if e.downcast_ref::<rumble_client_traits::auth::AuthRejected>().is_some() {
                                    warn!("Abandoning auto-reconnect, server rejected auth: {:#}", e);
                                    let _ = bus.connection.send(crate::ConnectionEvent::ConnectionLost {
                                        error: format!("{e:#}"),
                                    });
                                    continue;
                                }
                                let next = n + 1;
                                let delay = reconnect_backoff(next);
                                warn!(attempt = n, next_delay_s = delay.as_secs(), "Reconnect attempt failed: {:#}", e);
                                let _ = bus.connection.send(crate::ConnectionEvent::ReconnectPending {
                                    server_addr: attempt.params.addr.clone(),
                                    attempt: next,
                                    error: Some(format!("{e:#}")),
                                });
                                reconnect = Some(PendingReconnect {
                                    attempt: next,
                                    deadline: tokio::time::Instant::now() + delay,
                                });
                            }
                        }
                    }
                }
            }
            Some(action) = deferred_rx.recv() => {
                match action {
                    DeferredAction::FinalizeShareUpload { message_id, attachment, sender, timestamp } => {
                        let Some(t) = &mut transport else {
                            // Disconnected between upload start and completion.
                            // The file is in the server cache but nobody knows
                            // about it; the sender's SenderDraft card still
                            // shows complete from plugin state. Drop the
                            // broadcast — no peers to deliver to anyway.
                            warn!("FinalizeShareUpload: transport gone, dropping broadcast");
                            continue;
                        };
                        let timestamp_ms = timestamp
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_millis() as i64;
                        let env = proto::Envelope {
                            state_hash: Vec::new(),
                            payload: Some(Payload::ChatMessage(proto::ChatMessage {
                                id: message_id.to_vec(),
                                sender: sender.clone(),
                                text: attachment.fallback_text.clone(),
                                timestamp_ms,
                                tree: None,
                                attachment: Some(rumble_protocol::chat_attachment_to_proto(&attachment)),
                            })),
                        };
                        if let Err(e) = send_envelope(t, &env).await {
                            error!("Failed to broadcast file share message: {}", e);
                            // Per design: don't try to surface this on the
                            // chat card — the user's SenderDraft card reads
                            // upload state from the plugin (which shows
                            // complete). A toast keeps them informed that
                            // nobody else got it.
                            events.send(BackendEvent::Toast {
                                level: NotificationLevel::Error,
                                text: format!("Failed to broadcast share: {e}"),
                            });
                            continue;
                        }
                        // Mirror the broadcast into local chat_messages as a
                        // SenderMirror entry so history-sync requests from
                        // late peers receive it. The SenderDraft twin (same
                        // id) keeps showing the live transfer state on the
                        // sender's screen.
                        let _ = bus.chat.send(crate::ChatEvent::SenderMirrorInserted {
                            msg: crate::events::ChatMessage {
                                id: message_id,
                                sender,
                                sender_id: None,
                                text: attachment.fallback_text.clone(),
                                timestamp,
                                kind: Default::default(),
                                attachment: Some(attachment),
                                visibility: crate::events::ChatMessageVisibility::SenderMirror,
                            delivery_failed: false,
                            },
                        });
                    }
                }
            }
            cmd = command_rx.recv() => {
                let Some(cmd) = cmd else {
                    // Channel closed, handle is dropped, exit task. Normal
                    // shutdown should reach this via Command::Shutdown
                    // first; this branch is the belt-and-suspenders path
                    // for the case where every sender clone went away
                    // without one being sent.
                    debug!("Command channel closed, shutting down connection task");
                    if let Some(mut t) = transport.take() {
                        send_disconnect_envelope(&mut t, "client shutdown").await;
                        t.close().await;
                    }
                    return;
                };
                match cmd {
                    Command::Connect { addr, name, public_key, password } => {
                        // A new connect supersedes any existing session:
                        // silence its receiver (so the wake on the close
                        // below can't emit a stale ConnectionLost over the
                        // new session) and close it so the server doesn't
                        // keep a ghost presence until its idle timeout.
                        // The matching teardown request the old receiver
                        // sends must not engage auto-reconnect (this close
                        // is intentional), and any pending reconnect loop
                        // is superseded by the explicit user action.
                        intentional_close = true;
                        reconnect = None;
                        if let Some(flag) = local_close.take() {
                            flag.store(true, Ordering::SeqCst);
                        }
                        if let Some(mut t) = transport.take() {
                            send_disconnect_envelope(&mut t, "client reconnecting").await;
                            t.close().await;
                            audio_task.send(AudioCommand::ConnectionClosed);
                            file_transfer = None;
                            publish_ft(&file_transfer);
                        }

                        // Update state to Connecting via projection.
                        let _ = bus.connection.send(crate::ConnectionEvent::ConnectStarted {
                            server_addr: addr.clone(),
                        });

                        // Run the connect attempt off-task (bounded by the
                        // handshake timeout) so the command loop stays
                        // responsive — CancelConnect / Disconnect / another
                        // Connect can supersede it via the generation bump.
                        let params = ConnectParams {
                            addr,
                            name,
                            public_key,
                            password,
                        };
                        last_connect = Some(params.clone());
                        attempt_gen += 1;
                        spawn_connect_attempt::<P::Transport>(
                            attempt_gen,
                            AttemptKind::Manual,
                            params,
                            config.clone(),
                            key_signer.clone(),
                            connect_result_tx.clone(),
                        );
                    }

                    Command::AcceptCertificate => {
                        // Get the pending certificate info from state
                        let pending_info = {
                            let s = read_state(&state);
                            if let ConnectionState::CertificatePending { cert_info } = &s.connection {
                                Some(cert_info.clone())
                            } else {
                                None
                            }
                        };

                        if let Some(pending) = pending_info {
                            info!("User accepted certificate for {}", pending.server_name);

                            // Update state to Connecting
                            {
                                let _ = bus.connection.send(crate::ConnectionEvent::ConnectStarted {
                                    server_addr: pending.server_addr.clone(),
                                });
                            }

                            // Merge the accepted certificate into the task's
                            // persistent config: trust is session-scoped, so
                            // every later Connect in this run (manual
                            // reconnect, server switch and back) must honor
                            // it without re-prompting. Cross-run persistence
                            // is the shell's job — it stores accepted certs
                            // in settings and seeds `accepted_certs` at
                            // handle construction.
                            config.accepted_certs.push(pending.certificate_der.clone());

                            // Retry the connection with the certificate
                            // trusted — same off-task attempt path as a
                            // manual Connect (shouldn't capture a cert again
                            // since this one is now trusted).
                            let params = ConnectParams {
                                addr: pending.server_addr,
                                name: pending.username,
                                public_key: pending.public_key,
                                password: pending.password,
                            };
                            last_connect = Some(params.clone());
                            reconnect = None;
                            attempt_gen += 1;
                            spawn_connect_attempt::<P::Transport>(
                                attempt_gen,
                                AttemptKind::Manual,
                                params,
                                config.clone(),
                                key_signer.clone(),
                                connect_result_tx.clone(),
                            );
                        } else {
                            warn!("AcceptCertificate received but no certificate pending");
                        }
                    }

                    Command::RejectCertificate => {
                        // Simply go back to disconnected state
                        if let ConnectionState::CertificatePending { cert_info } = &read_state(&state).connection {
                            info!("User rejected certificate for {}", cert_info.server_name);
                        }
                        let _ = bus.connection.send(crate::ConnectionEvent::Disconnected);
                    }

                    Command::CancelConnect => {
                        // Cancel an in-flight connect attempt and/or a
                        // pending auto-reconnect loop. While connected this
                        // is a no-op (the attempt already landed; use
                        // Disconnect to leave the session).
                        if transport.is_some() {
                            debug!("CancelConnect ignored: already connected");
                            continue;
                        }
                        info!("Connect cancelled by user");
                        reconnect = None;
                        // Orphan any in-flight attempt — when its result
                        // arrives with a stale generation it is dropped and
                        // its transport (if any) closed.
                        attempt_gen += 1;
                        // Same symmetry as Disconnect: a teardown request
                        // still in flight for the just-lost session (e.g. a
                        // send_tracked failure whose receiver hasn't been
                        // reaped yet) must not re-engage the reconnect loop
                        // the user just cancelled.
                        intentional_close = true;
                        let _ = bus.connection.send(crate::ConnectionEvent::Disconnected);
                    }

                    Command::Disconnect => {
                        // User-initiated: cancel any pending auto-reconnect,
                        // orphan any in-flight connect attempt, and make sure
                        // the teardown request the receiver sends doesn't
                        // re-engage the reconnect loop.
                        reconnect = None;
                        attempt_gen += 1;
                        intentional_close = true;
                        // Mark this as a local teardown *before* closing the
                        // transport, so the receiver task — which wakes on the
                        // close — reports `Disconnected`, not `ConnectionLost`.
                        if let Some(flag) = local_close.take() {
                            flag.store(true, Ordering::SeqCst);
                        }
                        // Notify audio task before closing
                        audio_task.send(AudioCommand::ConnectionClosed);

                        if let Some(mut t) = transport.take() {
                            send_disconnect_envelope(&mut t, "client disconnected").await;
                            t.close().await;
                        }
                        file_transfer = None;
                        publish_ft(&file_transfer);
                        // Wipe room/user state via the projection: emit a
                        // FullStateReplaced with empty payloads alongside
                        // the connection-identity Disconnected event.
                        let _ = bus.room.send(crate::RoomEvent::FullStateReplaced {
                            rooms: Vec::new(),
                            users: Vec::new(),
                            groups: Vec::new(),
                            slash_commands: Vec::new(),
                            per_room_permissions: HashMap::new(),
                        });
                        let _ = bus.connection.send(crate::ConnectionEvent::Disconnected);
                    }

                    Command::Shutdown => {
                        // Process shutdown — flush a graceful Disconnect to
                        // the server and exit the connection task so the
                        // BackendHandle's Drop can join this thread before
                        // the process exits. Without this the server only
                        // notices we're gone after its QUIC idle timeout.
                        if let Some(flag) = local_close.take() {
                            flag.store(true, Ordering::SeqCst);
                        }
                        audio_task.send(AudioCommand::ConnectionClosed);
                        if let Some(mut t) = transport.take() {
                            send_disconnect_envelope(&mut t, "client shutdown").await;
                            t.close().await;
                        }
                        return;
                    }

                    Command::JoinRoom { room_id } => {
                        if transport.is_some() {
                            let env = proto::Envelope {
                                state_hash: Vec::new(),
                                payload: Some(Payload::JoinRoom(proto::JoinRoom {
                                    room_id: Some(room_id_from_uuid(room_id)),
                                })),
                            };
                            send_tracked(&mut transport, &local_close, &env, &bus, &audio_task).await;
                        }
                    }

                    Command::CreateRoom { name, parent_id } => {
                        if transport.is_some() {
                            let env = proto::Envelope {
                                state_hash: Vec::new(),
                                payload: Some(Payload::CreateRoom(proto::CreateRoom {
                                    name,
                                    // Canonical encoding: a Root parent (top-level) is
                                    // sent as an absent parent_id, matching Room::to_proto.
                                    parent_id: (parent_id != ROOT_ROOM_UUID).then(|| room_id_from_uuid(parent_id)),
                                    description: None,
                                })),
                            };
                            send_tracked(&mut transport, &local_close, &env, &bus, &audio_task).await;
                        }
                    }

                    Command::DeleteRoom { room_id } => {
                        if transport.is_some() {
                            let env = proto::Envelope {
                                state_hash: Vec::new(),
                                payload: Some(Payload::DeleteRoom(proto::DeleteRoom {
                                    room_id: Some(room_id_from_uuid(room_id)),
                                })),
                            };
                            send_tracked(&mut transport, &local_close, &env, &bus, &audio_task).await;
                        }
                    }

                    Command::RenameRoom { room_id, new_name } => {
                        if transport.is_some() {
                            let env = proto::Envelope {
                                state_hash: Vec::new(),
                                payload: Some(Payload::RenameRoom(proto::RenameRoom {
                                    room_id: Some(room_id_from_uuid(room_id)),
                                    new_name,
                                })),
                            };
                            send_tracked(&mut transport, &local_close, &env, &bus, &audio_task).await;
                        }
                    }

                    Command::MoveRoom { room_id, new_parent_id } => {
                        if transport.is_some() {
                            let env = proto::Envelope {
                                state_hash: Vec::new(),
                                payload: Some(Payload::MoveRoom(proto::MoveRoom {
                                    room_id: Some(room_id_from_uuid(room_id)),
                                    new_parent_id: Some(room_id_from_uuid(new_parent_id)),
                                })),
                            };
                            send_tracked(&mut transport, &local_close, &env, &bus, &audio_task).await;
                        }
                    }

                    Command::MoveUser { target_user_id, room_id } => {
                        if transport.is_some() {
                            let env = proto::Envelope {
                                state_hash: Vec::new(),
                                payload: Some(Payload::MoveUser(proto::MoveUser {
                                    target_user_id,
                                    room_id: Some(room_id_from_uuid(room_id)),
                                })),
                            };
                            send_tracked(&mut transport, &local_close, &env, &bus, &audio_task).await;
                        }
                    }

                    Command::SetRoomDescription { room_id, description } => {
                        if transport.is_some() {
                            let env = proto::Envelope {
                                state_hash: Vec::new(),
                                payload: Some(Payload::SetRoomDescription(proto::SetRoomDescription {
                                    room_id: Some(room_id_from_uuid(room_id)),
                                    description,
                                })),
                            };
                            send_tracked(&mut transport, &local_close, &env, &bus, &audio_task).await;
                        }
                    }

                    Command::SendChat { text } => {
                        let message_id = uuid::Uuid::new_v4().into_bytes();
                        let timestamp = std::time::SystemTime::now();
                        let timestamp_ms = timestamp
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_millis() as i64;
                        let env = proto::Envelope {
                            state_hash: Vec::new(),
                            payload: Some(Payload::ChatMessage(proto::ChatMessage {
                                id: message_id.to_vec(),
                                timestamp_ms,
                                sender: client_name.clone(),
                                text: text.clone(),
                                tree: None,
                                attachment: None,
                            })),
                        };
                        // The echo must not lie: track the send outcome and
                        // mark the local copy "Not delivered" when the write
                        // failed (dead transport included), so the sender can
                        // see it never went out and click to retry.
                        let delivered = send_tracked(&mut transport, &local_close, &env, &bus, &audio_task).await;
                        // Insert locally — server no longer echoes chat
                        // back to the sender. Projection applies the push.
                        let my_uid = read_state(&state).my_user_id;
                        let _ = bus.chat.send(crate::ChatEvent::MessageAdded {
                            msg: crate::events::ChatMessage {
                                id: message_id,
                                sender: client_name.clone(),
                                sender_id: my_uid,
                                text,
                                timestamp,
                                kind: crate::events::ChatMessageKind::Room,
                                attachment: None,
                                visibility: crate::events::ChatMessageVisibility::Normal,
                                delivery_failed: !delivered,
                            },
                        });
                    }

                    Command::SendTreeChat { text } => {
                        let message_id = uuid::Uuid::new_v4().into_bytes();
                        let timestamp = std::time::SystemTime::now();
                        let timestamp_ms = timestamp
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_millis() as i64;
                        let env = proto::Envelope {
                            state_hash: Vec::new(),
                            payload: Some(Payload::ChatMessage(proto::ChatMessage {
                                id: message_id.to_vec(),
                                timestamp_ms,
                                sender: client_name.clone(),
                                text: text.clone(),
                                tree: Some(true),
                                attachment: None,
                            })),
                        };
                        let delivered = send_tracked(&mut transport, &local_close, &env, &bus, &audio_task).await;
                        let my_uid = read_state(&state).my_user_id;
                        let _ = bus.chat.send(crate::ChatEvent::MessageAdded {
                            msg: crate::events::ChatMessage {
                                id: message_id,
                                sender: client_name.clone(),
                                sender_id: my_uid,
                                text,
                                timestamp,
                                kind: crate::events::ChatMessageKind::Tree,
                                attachment: None,
                                visibility: crate::events::ChatMessageVisibility::Normal,
                                delivery_failed: !delivered,
                            },
                        });
                    }

                    Command::SendDirectMessage { target_user_id, target_username, text } => {
                        let message_id = uuid::Uuid::new_v4().into_bytes();
                        let timestamp = std::time::SystemTime::now();
                        let timestamp_ms = timestamp
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_millis() as i64;
                        let env = proto::Envelope {
                            state_hash: Vec::new(),
                            payload: Some(Payload::DirectMessage(proto::DirectMessage {
                                target_user_id,
                                text: text.clone(),
                                id: message_id.to_vec(),
                                timestamp_ms,
                            })),
                        };
                        let delivered = send_tracked(&mut transport, &local_close, &env, &bus, &audio_task).await;
                        let my_uid = read_state(&state).my_user_id;
                        let _ = bus.chat.send(crate::ChatEvent::MessageAdded {
                            msg: crate::events::ChatMessage {
                                id: message_id,
                                sender: client_name.clone(),
                                sender_id: my_uid,
                                text,
                                timestamp,
                                kind: crate::events::ChatMessageKind::DirectMessage {
                                    other_user_id: target_user_id,
                                    other_username: target_username,
                                },
                                attachment: None,
                                visibility: crate::events::ChatMessageVisibility::Normal,
                                delivery_failed: !delivered,
                            },
                        });
                    }

                    Command::RetryMessage { message_id } => {
                        // Re-send a previously failed echo with its original
                        // id/timestamp (receivers dedup by id if the first
                        // attempt half-arrived). Only wire-roundtrip kinds
                        // are retryable; attachment shares have their own
                        // transfer-driven retry surface.
                        let msg = read_state(&state)
                            .chat_messages
                            .iter()
                            .find(|m| m.id == message_id && m.delivery_failed && m.attachment.is_none())
                            .cloned();
                        if let Some(msg) = msg {
                            let timestamp_ms = msg
                                .timestamp
                                .duration_since(std::time::UNIX_EPOCH)
                                .unwrap_or_default()
                                .as_millis() as i64;
                            let payload = match &msg.kind {
                                crate::events::ChatMessageKind::Room | crate::events::ChatMessageKind::Tree => {
                                    Payload::ChatMessage(proto::ChatMessage {
                                        id: message_id.to_vec(),
                                        timestamp_ms,
                                        sender: client_name.clone(),
                                        text: msg.text.clone(),
                                        tree: matches!(msg.kind, crate::events::ChatMessageKind::Tree).then_some(true),
                                        attachment: None,
                                    })
                                }
                                crate::events::ChatMessageKind::DirectMessage { other_user_id, .. } => {
                                    Payload::DirectMessage(proto::DirectMessage {
                                        target_user_id: *other_user_id,
                                        text: msg.text.clone(),
                                        id: message_id.to_vec(),
                                        timestamp_ms,
                                    })
                                }
                            };
                            let env = proto::Envelope {
                                state_hash: Vec::new(),
                                payload: Some(payload),
                            };
                            let delivered = send_tracked(&mut transport, &local_close, &env, &bus, &audio_task).await;
                            let _ = bus.chat.send(crate::ChatEvent::DeliveryChanged {
                                id: message_id,
                                failed: !delivered,
                            });
                        }
                    }

                    Command::LocalMessage { text } => {
                        let _ = bus.chat.send(crate::ChatEvent::SystemNotice { text });
                    }

                    // Post-interlock self-status pair from the command router
                    // (see `SelfStatusInterlock`). Carries the authoritative
                    // values, so no racy `State` read is needed here.
                    Command::SyncSelfStatus { muted, deafened } => {
                        if transport.is_some() {
                            let env = proto::Envelope {
                                state_hash: Vec::new(),
                                payload: Some(Payload::SetUserStatus(proto::SetUserStatus {
                                    is_muted: muted,
                                    is_deafened: deafened,
                                })),
                            };
                            send_tracked(&mut transport, &local_close, &env, &bus, &audio_task).await;
                        }
                    }

                    // Audio commands are routed to audio task in BackendHandle::send()
                    Command::StartTransmit
                    | Command::StopTransmit
                    | Command::SetMuted { .. }
                    | Command::SetDeafened { .. }
                    | Command::SetInputDevice { .. }
                    | Command::SetOutputDevice { .. }
                    | Command::SetVoiceMode { .. }
                    | Command::MuteUser { .. }
                    | Command::UnmuteUser { .. }
                    | Command::RefreshAudioDevices
                    | Command::StartMicPreview { .. }
                    | Command::StopMicPreview
                    | Command::PlayOutputTestSound { .. }
                    | Command::RetryAudioDevice { .. }
                    | Command::UpdateAudioSettings { .. }
                    | Command::ResetAudioStats
                    | Command::UpdateTxPipeline { .. }
                    | Command::UpdateRxPipelineDefaults { .. }
                    | Command::UpdateUserRxConfig { .. }
                    | Command::ClearUserRxOverride { .. }
                    | Command::SetUserVolume { .. } => {
                        debug!("Audio command received in connection task - should be routed to audio task");
                    }

                    Command::RegisterUser { user_id } => {
                        if transport.is_some() {
                            let env = proto::Envelope {
                                state_hash: Vec::new(),
                                payload: Some(Payload::RegisterUser(proto::RegisterUser {
                                    user_id: Some(proto::UserId { value: user_id }),
                                })),
                            };
                            send_tracked(&mut transport, &local_close, &env, &bus, &audio_task).await;
                        }
                    }

                    Command::UnregisterUser { user_id } => {
                        if transport.is_some() {
                            let env = proto::Envelope {
                                state_hash: Vec::new(),
                                payload: Some(Payload::UnregisterUser(proto::UnregisterUser {
                                    user_id: Some(proto::UserId { value: user_id }),
                                })),
                            };
                            send_tracked(&mut transport, &local_close, &env, &bus, &audio_task).await;
                        }
                    }

                    Command::ShareFile { path } => {
                        let Some(ft) = file_transfer.as_ref() else {
                            warn!("ShareFile: no file transfer plugin available");
                            events.send(BackendEvent::Toast {
                                level: NotificationLevel::Error,
                                text: "File sharing is not currently available".to_string(),
                            });
                            continue;
                        };
                        match ft.share(path) {
                            Ok(offer) => {
                                info!("File share started: {} ({})", offer.name, offer.id.0);
                                let message_id = uuid::Uuid::new_v4().into_bytes();
                                let timestamp = std::time::SystemTime::now();
                                // The plugin owns its on-wire payload encoding;
                                // rumble-client just routes the attachment.
                                let attachment = ft.encode_attachment(&offer);
                                let summary = attachment.fallback_text.clone();
                                // Sender's SenderDraft card. Renders in-flight
                                // / failed / complete state by reading the
                                // plugin's TransferStatus by transfer_id.
                                // Excluded from history sync — the matching
                                // `SenderMirror` entry (inserted by
                                // FinalizeShareUpload once the broadcast goes
                                // out) carries that responsibility.
                                let my_uid = read_state(&state).my_user_id;
                                let _ = bus.chat.send(crate::ChatEvent::SenderDraftInserted {
                                    msg: crate::events::ChatMessage {
                                        id: message_id,
                                        sender: client_name.clone(),
                                        sender_id: my_uid,
                                        text: summary,
                                        timestamp,
                                        kind: Default::default(),
                                        attachment: Some(attachment.clone()),
                                        visibility: crate::events::ChatMessageVisibility::SenderDraft,
                                    delivery_failed: false,
                                    },
                                });
                                // Watcher broadcasts once the upload succeeds.
                                // On failure it just returns — the card reads
                                // TransferStatus.error directly from the plugin.
                                let ft_for_watch = ft.clone();
                                let deferred_tx_for_watch = deferred_tx.clone();
                                let sender = client_name.clone();
                                tokio::spawn(watch_share_upload(
                                    ft_for_watch,
                                    offer.id.0.clone(),
                                    message_id,
                                    attachment,
                                    sender,
                                    timestamp,
                                    deferred_tx_for_watch,
                                ));
                            }
                            Err(e) => {
                                // Plugin couldn't even form a transfer entry
                                // (e.g. file unreadable). Surface as a system
                                // chat line — no card to attach to.
                                warn!("File share failed: {}", e);
                                events.send(BackendEvent::Toast {
                                    level: NotificationLevel::Error,
                                    text: format!("File share failed: {e}"),
                                });
                            }
                        }
                    }

                    Command::DownloadFile { share_data } => {
                        if let Some(ref ft) = file_transfer {
                            match ft.download(&share_data) {
                                Ok(id) => info!("Download started: {}", id.0),
                                Err(e) => {
                                    warn!("Download failed: {}", e);
                                    events.send(BackendEvent::Toast {
                                        level: NotificationLevel::Error,
                                        text: format!("Download failed: {e}"),
                                    });
                                }
                            }
                        } else {
                            warn!("DownloadFile: no file transfer plugin available");
                            events.send(BackendEvent::Toast {
                                level: NotificationLevel::Error,
                                text: "File downloads are not currently available".to_string(),
                            });
                        }
                    }

                    Command::CancelTransfer { transfer_id } => {
                        if let Some(ref ft) = file_transfer {
                            let name = ft
                                .transfers()
                                .into_iter()
                                .find(|s| s.id.0 == transfer_id)
                                .map(|s| s.name)
                                .unwrap_or_else(|| transfer_id.clone());
                            let id = rumble_client_traits::file_transfer::TransferId(transfer_id);
                            if let Err(e) = ft.cancel(&id, false) {
                                warn!("Cancel failed for {}: {}", id.0, e);
                            } else {
                                events.send(BackendEvent::Toast {
                                    level: NotificationLevel::Info,
                                    text: format!("Transfer cancelled: {name}"),
                                });
                            }
                        }
                    }

                    Command::SetFileTransferSpeedLimits {
                        download_bps,
                        upload_bps,
                    } => {
                        // Shared handle: in-flight transfers re-read the
                        // values on every chunk, and plugins created by
                        // future connections get a clone of the same
                        // handle, so this single store covers both.
                        ft_speed_limits.set(download_bps, upload_bps);
                    }

                    Command::RequestChatHistory => {
                        // Send a chat history request to the room
                        if transport.is_some() {
                            let request = crate::events::ChatHistoryRequestMessage::new();
                            let message_id = uuid::Uuid::new_v4().into_bytes().to_vec();
                            let timestamp_ms = SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .unwrap_or_default()
                                .as_millis() as i64;

                            let env = proto::Envelope {
                                state_hash: Vec::new(),
                                payload: Some(Payload::ChatMessage(proto::ChatMessage {
                                    id: message_id,
                                    timestamp_ms,
                                    sender: client_name.clone(),
                                    text: request.to_json(),
                                    tree: None,
                                    attachment: None,
                                })),
                            };
                            if send_tracked(&mut transport, &local_close, &env, &bus, &audio_task).await {
                                info!("Sent chat history request to room");
                                let _ = bus.chat.send(crate::ChatEvent::SystemNotice {
                                    text: "Requesting chat history from peers...".to_string(),
                                });
                            }
                        }
                    }

                    Command::ShareChatHistory => {
                        if transport.is_some() {
                            let messages = {
                                let s = read_state(&state);
                                s.chat_messages.clone()
                            };
                            // The session log is unbounded (issue #16 phase 2),
                            // but a history share travels as ONE chat-message
                            // envelope and must stay well under the 16 MiB
                            // frame cap — share only the most recent window.
                            // Receivers dedup by id, so a smaller share is
                            // always safe.
                            let recent = &messages[messages.len().saturating_sub(SHARE_HISTORY_MAX_MESSAGES)..];
                            let content = crate::events::ChatHistoryContent::from_messages(recent);
                            if content.messages.is_empty() {
                                debug!("ShareChatHistory: nothing to share");
                            } else {
                                let share = crate::events::ChatHistoryShareMessage::new(content);
                                let message_id = uuid::Uuid::new_v4().into_bytes().to_vec();
                                let timestamp_ms = SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .unwrap_or_default()
                                    .as_millis() as i64;
                                let env = proto::Envelope {
                                    state_hash: Vec::new(),
                                    payload: Some(Payload::ChatMessage(proto::ChatMessage {
                                        id: message_id,
                                        timestamp_ms,
                                        sender: client_name.clone(),
                                        text: share.to_json(),
                                        tree: None,
                                        attachment: None,
                                    })),
                                };
                                if send_tracked(&mut transport, &local_close, &env, &bus, &audio_task).await {
                                    debug!("Shared {} chat messages", share.content.messages.len());
                                }
                            }
                        }
                    }

                    Command::PingServer => {
                        // Liveness probe from the receiver task after a
                        // recv-silence window. An empty-payload envelope is
                        // a no-op for the server (mirrors the empty frame
                        // the server sends us on *its* read timeout) but
                        // exercises the send path: send_tracked surfaces
                        // ConnectionLost if the link is actually dead.
                        if transport.is_some() {
                            let env = proto::Envelope {
                                state_hash: Vec::new(),
                                payload: None,
                            };
                            send_tracked(&mut transport, &local_close, &env, &bus, &audio_task).await;
                        }
                    }

                    Command::RequestStateSync { expected_hash, actual_hash } => {
                        // Projection detected a hash mismatch or a
                        // broadcast lag. Ask the server for a full
                        // ServerState push (it replies on the recv
                        // stream → FullStateReplaced rebuilds cleanly).
                        let env = proto::Envelope {
                            state_hash: Vec::new(),
                            payload: Some(Payload::RequestStateSync(proto::RequestStateSync {
                                expected_hash,
                                actual_hash,
                            })),
                        };
                        send_tracked(&mut transport, &local_close, &env, &bus, &audio_task).await;
                    }

                    // ACL Commands
                    Command::KickUser { target_user_id, reason } => {
                        if transport.is_some() {
                            let env = proto::Envelope {
                                state_hash: vec![],
                                payload: Some(Payload::KickUser(proto::KickUser {
                                    target_user_id,
                                    reason,
                                })),
                            };
                            send_tracked(&mut transport, &local_close, &env, &bus, &audio_task).await;
                        }
                    }
                    Command::BanUser {
                        target_user_id,
                        reason,
                        duration_seconds,
                    } => {
                        if transport.is_some() {
                            let env = proto::Envelope {
                                state_hash: vec![],
                                payload: Some(Payload::BanUser(proto::BanUser {
                                    target_user_id,
                                    reason,
                                    duration_seconds: duration_seconds.unwrap_or(0),
                                })),
                            };
                            send_tracked(&mut transport, &local_close, &env, &bus, &audio_task).await;
                        }
                    }
                    Command::SetServerMute { target_user_id, muted } => {
                        if transport.is_some() {
                            let env = proto::Envelope {
                                state_hash: vec![],
                                payload: Some(Payload::SetServerMute(proto::SetServerMute {
                                    target_user_id,
                                    muted,
                                })),
                            };
                            send_tracked(&mut transport, &local_close, &env, &bus, &audio_task).await;
                        }
                    }
                    Command::Elevate { password } => {
                        if transport.is_some() {
                            let env = proto::Envelope {
                                state_hash: vec![],
                                payload: Some(Payload::Elevate(proto::Elevate { password })),
                            };
                            send_tracked(&mut transport, &local_close, &env, &bus, &audio_task).await;
                        }
                    }
                    Command::CreateGroup { name, permissions } => {
                        if transport.is_some() {
                            let env = proto::Envelope {
                                state_hash: vec![],
                                payload: Some(Payload::CreateGroup(proto::CreateGroup {
                                    name,
                                    permissions,
                                })),
                            };
                            send_tracked(&mut transport, &local_close, &env, &bus, &audio_task).await;
                        }
                    }
                    Command::DeleteGroup { name } => {
                        if transport.is_some() {
                            let env = proto::Envelope {
                                state_hash: vec![],
                                payload: Some(Payload::DeleteGroup(proto::DeleteGroup { name })),
                            };
                            send_tracked(&mut transport, &local_close, &env, &bus, &audio_task).await;
                        }
                    }
                    Command::ModifyGroup { name, permissions } => {
                        if transport.is_some() {
                            let env = proto::Envelope {
                                state_hash: vec![],
                                payload: Some(Payload::ModifyGroup(proto::ModifyGroup {
                                    name,
                                    permissions,
                                })),
                            };
                            send_tracked(&mut transport, &local_close, &env, &bus, &audio_task).await;
                        }
                    }
                    Command::ToggleGroupPermission { name, bits, enable } => {
                        if transport.is_some() {
                            let env = proto::Envelope {
                                state_hash: vec![],
                                payload: Some(Payload::ToggleGroupPermission(proto::ToggleGroupPermission {
                                    name,
                                    bits,
                                    enable,
                                })),
                            };
                            send_tracked(&mut transport, &local_close, &env, &bus, &audio_task).await;
                        }
                    }
                    Command::SetUserGroup {
                        target_user_id,
                        group,
                        add,
                        expires_at,
                    } => {
                        if transport.is_some() {
                            let env = proto::Envelope {
                                state_hash: vec![],
                                payload: Some(Payload::SetUserGroup(proto::SetUserGroup {
                                    target_user_id,
                                    group,
                                    add,
                                    expires_at,
                                })),
                            };
                            send_tracked(&mut transport, &local_close, &env, &bus, &audio_task).await;
                        }
                    }
                    Command::SetRoomAcl {
                        room_id,
                        inherit_acl,
                        entries,
                        base_version,
                    } => {
                        if transport.is_some() {
                            let env = proto::Envelope {
                                state_hash: vec![],
                                payload: Some(Payload::SetRoomAcl(proto::SetRoomAcl {
                                    room_id: room_id.as_bytes().to_vec(),
                                    inherit_acl,
                                    entries: entries.iter().map(rumble_protocol::RoomAclEntry::to_proto).collect(),
                                    base_version,
                                })),
                            };
                            send_tracked(&mut transport, &local_close, &env, &bus, &audio_task).await;
                        }
                    }
                    Command::RequestRegisteredUsers => {
                        if transport.is_some() {
                            let env = proto::Envelope {
                                state_hash: vec![],
                                payload: Some(Payload::RequestRegisteredUsers(proto::RequestRegisteredUsers {})),
                            };
                            send_tracked(&mut transport, &local_close, &env, &bus, &audio_task).await;
                        }
                    }
                    Command::SetRegisteredUserGroup {
                        public_key,
                        group,
                        add,
                        expires_at,
                    } => {
                        if transport.is_some() {
                            let env = proto::Envelope {
                                state_hash: vec![],
                                payload: Some(Payload::SetRegisteredUserGroup(proto::SetRegisteredUserGroup {
                                    public_key: public_key.to_vec(),
                                    group,
                                    add,
                                    expires_at,
                                })),
                            };
                            send_tracked(&mut transport, &local_close, &env, &bus, &audio_task).await;
                        }
                    }
                    // PlaySfx is intercepted in BackendHandle::send() and never reaches here
                    Command::PlaySfx { .. } => {}
                }
            }
        }
    }
}

/// Ephemeral session identity for this connection.
struct SessionIdentity {
    #[allow(dead_code)]
    signing_key: SigningKey,
    session_public_key: [u8; 32],
    session_id: [u8; 32],
    _issued_ms: i64,
    _expires_ms: i64,
}

/// Connect to a server and perform handshake with Ed25519 authentication.
///
/// Uses the Transport trait for QUIC connection and protocol framing.
/// Returns the connected transport plus handshake results.
async fn connect_to_server<T: Transport>(
    addr: &str,
    client_name: &str,
    public_key: &[u8; 32],
    key_signer: &dyn KeySigning,
    password: Option<&str>,
    config: &ConnectConfig,
    captured_cert: CapturedCert,
) -> anyhow::Result<ConnectSuccess<T>> {
    info!(server_addr = %addr, client_name, "Connecting to server");

    // Build TlsConfig from ConnectConfig. We pass raw file bytes through —
    // the Transport impl handles PEM/DER detection (see TlsConfig docs).
    let mut additional_ca_certs = Vec::new();

    for cert_path in &config.additional_certs {
        match std::fs::read(cert_path) {
            Ok(cert_bytes) => {
                info!("Loaded certificate file {:?}", cert_path);
                additional_ca_certs.push(cert_bytes);
            }
            Err(e) => {
                error!("Failed to load cert from {:?}: {}", cert_path, e);
            }
        }
    }

    // User-accepted certificates (from interactive prompts) are pinned by
    // SHA-256 fingerprint rather than added as CA roots. Pinning is
    // hostname-independent, so a self-signed cert the user approved is trusted
    // on reconnect even when its SAN doesn't match the dialed host (e.g. an IP
    // literal, or the dev default SAN "localhost").
    let accepted_fingerprints = config
        .accepted_certs
        .iter()
        .map(|der| rumble_client_traits::cert::compute_sha256_fingerprint(der))
        .collect();

    let tls_config = TlsConfig {
        accept_invalid_certs: false,
        additional_ca_certs,
        accepted_fingerprints,
        captured_cert: Some(captured_cert),
    };

    // Connect via Transport trait (handles QUIC handshake + bi-stream setup)
    let mut transport = T::connect(addr, tls_config).await?;
    info!("Connected to server via Transport");

    // Step 1: Send ClientHello with public key
    let hello = proto::Envelope {
        state_hash: Vec::new(),
        payload: Some(Payload::ClientHello(proto::ClientHello {
            username: client_name.to_string(),
            public_key: public_key.to_vec(),
            password: password.map(|s| s.to_string()),
        })),
    };
    send_envelope(&mut transport, &hello).await?;
    debug!("Sent ClientHello");

    // Step 2: Wait for ServerHello with nonce
    let (nonce, user_id) = wait_for_server_hello(&mut transport).await?;
    info!(user_id, "Received ServerHello with nonce");

    // Step 3: Compute server certificate hash from transport
    let server_cert_hash = if let Some(cert_der) = transport.peer_certificate_der() {
        compute_cert_hash(&cert_der)
    } else {
        warn!("Could not get server certificate for hash computation");
        [0u8; 32]
    };

    // Step 4: Generate session keypair and certificate signed by long-term key
    let session_secret: [u8; 32] = rand::random();
    let session_signing = ed25519_dalek::SigningKey::from_bytes(&session_secret);
    let session_public_bytes: [u8; 32] = session_signing.verifying_key().to_bytes();

    let timestamp_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64;
    let expires_ms = timestamp_ms + 24 * 60 * 60 * 1000; // 24h validity for session cert

    let cert_payload = build_session_cert_payload(&session_public_bytes, timestamp_ms, expires_ms, Some(client_name));
    let session_signature = key_signer
        .sign(public_key, &cert_payload)
        .await
        .map_err(|e| anyhow::anyhow!("Signing session cert failed: {}", e))?;

    // Step 5: Compute signature payload for handshake
    let payload = build_auth_payload(&nonce, timestamp_ms, public_key, user_id, &server_cert_hash);

    // Step 6: Sign the handshake payload
    let signature = key_signer
        .sign(public_key, &payload)
        .await
        .map_err(|e| anyhow::anyhow!("Signing handshake payload failed: {}", e))?;

    // Step 7: Send Authenticate (includes session certificate)
    let auth = proto::Envelope {
        state_hash: Vec::new(),
        payload: Some(Payload::Authenticate(proto::Authenticate {
            signature: signature.to_vec(),
            timestamp_ms,
            session_cert: Some(proto::SessionCertificate {
                session_public_key: session_public_bytes.to_vec(),
                issued_ms: timestamp_ms,
                expires_ms,
                device: Some(client_name.to_string()),
                user_signature: session_signature.to_vec(),
            }),
        })),
    };
    send_envelope(&mut transport, &auth).await?;
    debug!("Sent Authenticate");

    // Step 8: Wait for ServerState or AuthFailed. Convert the wire records
    // into domain types at this ingress boundary: rooms/users with a
    // missing or malformed id are dropped (never defaulted — a nil default
    // would alias Root), matching the old and_then(uuid_from_room_id)
    // filtering. Everything downstream — and the whole client `State` —
    // then speaks domain types.
    let (rooms, users, groups, slash_commands) = wait_for_auth_result(&mut transport).await?;
    let rooms: Vec<rumble_protocol::Room> = rooms
        .into_iter()
        .filter_map(rumble_protocol::Room::from_proto)
        .collect();
    let users: Vec<rumble_protocol::User> = users
        .into_iter()
        .filter_map(rumble_protocol::User::from_proto)
        .collect();
    let groups: Vec<rumble_protocol::Group> = groups.into_iter().map(rumble_protocol::Group::from).collect();
    let slash_commands: Vec<rumble_protocol::SlashCommand> = slash_commands
        .into_iter()
        .map(rumble_protocol::SlashCommand::from)
        .collect();

    let session_identity = SessionIdentity {
        signing_key: session_signing,
        session_public_key: session_public_bytes,
        session_id: compute_session_id(&session_public_bytes),
        _issued_ms: timestamp_ms,
        _expires_ms: expires_ms,
    };

    Ok((
        transport,
        user_id,
        rooms,
        users,
        groups,
        slash_commands,
        session_identity,
    ))
}

/// Background task that receives reliable messages from the server.
///
/// Uses `TransportRecvStream` for framed message reception. Connection loss
/// is detected when `recv()` returns `None` or an error.
#[allow(clippy::too_many_arguments)] // private helper; bundling its args would just push churn
async fn run_receiver_task(
    mut recv: impl TransportRecvStream,
    state: Arc<RwLock<State>>,
    audio_task: AudioTaskHandle,
    command_tx: mpsc::UnboundedSender<Command>,
    file_transfer_slot: Arc<RwLock<Option<Arc<dyn FileTransferPlugin>>>>,
    bus: crate::projection::EventBus,
    // Set by the connection task when *it* tears the transport down
    // (Disconnect/Shutdown). When set, the close we observe below is
    // intentional, so we must not emit `ConnectionLost`.
    local_close: Arc<AtomicBool>,
    // Route back into the connection task to release its locals for this
    // connection; `generation` identifies which connection we belong to.
    teardown_tx: mpsc::UnboundedSender<TeardownRequest>,
    generation: u64,
) {
    loop {
        // Bound the wait so a wedged server (alive QUIC connection, but
        // no frames and no stream EOF/RST) is detected as connection loss
        // instead of leaving us "Connected" until QUIC's own idle timeout.
        match tokio::time::timeout(RECV_TIMEOUT, recv.recv()).await {
            Ok(Ok(Some(frame))) => {
                if let Ok(env) = proto::Envelope::decode(&*frame) {
                    handle_server_message(env, &state, &command_tx, &bus);
                }
            }
            Ok(Ok(None)) => {
                info!("Server closed the receive stream");
                break;
            }
            Ok(Err(e)) => {
                warn!("Read error on receive stream: {}", e);
                break;
            }
            Err(_elapsed) => {
                // Reliable stream has been silent past the window. This is
                // not itself proof of loss (a healthy server is quiet when
                // nothing changes), so probe rather than disconnect: ask
                // the connection task to send a liveness frame. Its tracked
                // send will surface ConnectionLost if the link is dead; if
                // it's just idle, the probe keeps us (and the server's read
                // timer) warm and we loop to wait again.
                debug!(
                    timeout_s = RECV_TIMEOUT.as_secs(),
                    "recv stream idle; sending liveness probe"
                );
                if command_tx.send(Command::PingServer).is_err() {
                    // Connection task is gone — nothing left to probe with.
                    debug!("recv idle probe: command channel closed, ending receiver");
                    break;
                }
            }
        }
    }

    // Notify audio task
    audio_task.send(AudioCommand::ConnectionClosed);

    // Clear the shared file-transfer slot so UI accessors stop returning
    // statuses for a connection that no longer exists.
    {
        let mut slot = match file_transfer_slot.write() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        *slot = None;
    }

    // Only report loss for an *unexpected* drop. A local teardown sets
    // `local_close` before closing the transport (the close is what woke us
    // here), so observing it means the connection task already owns the
    // `Disconnected` transition — emitting `ConnectionLost` would race it and
    // clobber the clean state. The `already_disconnected` read is a
    // best-effort secondary guard for any other path that has already landed
    // `Disconnected`; `local_close` is the authoritative, race-free signal.
    let local = local_close.load(Ordering::SeqCst);
    let already_disconnected = matches!(read_state(&state).connection, ConnectionState::Disconnected);
    if !local && !already_disconnected {
        let _ = bus.connection.send(crate::ConnectionEvent::ConnectionLost {
            error: "Connection closed".to_string(),
        });
        // Wipe room/user state via the projection so my_room_id / rooms /
        // users / room_tree all get cleared atomically.
        let _ = bus.room.send(crate::RoomEvent::FullStateReplaced {
            rooms: Vec::new(),
            users: Vec::new(),
            groups: Vec::new(),
            slash_commands: Vec::new(),
            per_room_permissions: HashMap::new(),
        });
    }

    // Hand the connection-task locals back for release: the connection
    // task still holds the transport and file-transfer plugin for this
    // connection and has no other way to learn the read side is gone.
    // Harmless when the close was local (the request is idempotent /
    // dropped as stale); essential on a server-side drop, where the
    // surviving transport would otherwise blackhole sends and keep the
    // QUIC connection alive as a ghost presence. Sent strictly AFTER the
    // loss events above: the teardown handler may schedule an
    // auto-reconnect and emit `ReconnectPending` on the same connection
    // bus, which must apply after `ConnectionLost`, not be clobbered by
    // it.
    let _ = teardown_tx.send(TeardownRequest { generation });
}

/// Background task that accepts server-initiated bi-directional streams
/// and dispatches them to the appropriate plugin based on `StreamHeader`.
async fn run_stream_dispatch<H: BiStreamHandle>(bi_handle: H, file_transfer: Option<Arc<dyn FileTransferPlugin>>) {
    loop {
        match bi_handle.accept_bi().await {
            Ok(Some((send, mut recv))) => {
                // Read the StreamHeader to determine which plugin should handle this stream.
                let header = match StreamHeader::read_from(&mut recv).await {
                    Ok(h) => h,
                    Err(e) => {
                        warn!("failed to read stream header: {e}");
                        continue;
                    }
                };

                debug!(plugin = %header.plugin, "dispatching incoming stream");

                match header.plugin.as_str() {
                    "file-relay" => {
                        if let Some(ref ft) = file_transfer {
                            let ft = ft.clone();
                            tokio::spawn(async move {
                                ft.on_incoming_stream(Box::new(send), Box::new(recv)).await;
                            });
                        } else {
                            warn!("received file-relay stream but no file transfer plugin configured");
                        }
                    }
                    other => {
                        warn!(plugin = other, "no handler for incoming stream plugin");
                    }
                }
            }
            Ok(None) => {
                // Connection closed.
                debug!("stream dispatch: connection closed");
                break;
            }
            Err(e) => {
                warn!("stream dispatch accept error: {e}");
                break;
            }
        }
    }
}

/// Poll the file-transfer plugin until the named upload finishes
/// successfully and ask the connection task to broadcast its chat
/// message. Failure paths (plugin error, plugin dropped entry, cancel)
/// just terminate the watcher — the sender's SenderDraft card reads
/// state directly from the plugin's TransferStatus.
async fn watch_share_upload(
    ft: Arc<dyn FileTransferPlugin>,
    transfer_id: String,
    message_id: [u8; 16],
    attachment: rumble_protocol::ChatAttachment,
    sender: String,
    timestamp: std::time::SystemTime,
    deferred_tx: mpsc::UnboundedSender<DeferredAction>,
) {
    loop {
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        let transfers = ft.transfers();
        let Some(status) = transfers.into_iter().find(|s| s.id.0 == transfer_id) else {
            return;
        };
        use rumble_client_traits::file_transfer::TransferStage;
        match status.stage {
            TransferStage::Done { .. } => {
                let _ = deferred_tx.send(DeferredAction::FinalizeShareUpload {
                    message_id,
                    attachment,
                    sender,
                    timestamp,
                });
                return;
            }
            TransferStage::Failed { .. } => return,
            TransferStage::Active { .. } | TransferStage::Paused { .. } => {}
        }
    }
}

/// Build a [`PluginEventSink`] that translates plugin events onto the
/// [`BackendEvent`] channel. Defined here so the connection task can
/// build it inline without `rumble-client-traits` taking a dependency
/// on `BackendEvent`.
fn plugin_event_sink(events: EventSink, bus: crate::projection::EventBus) -> rumble_client_traits::PluginEventSink {
    use rumble_client_traits::PluginEvent;
    Arc::new(move |event| {
        match event {
            PluginEvent::Notification { level, text } => {
                let level = match level {
                    rumble_client_traits::PluginNotificationLevel::Info => NotificationLevel::Info,
                    rumble_client_traits::PluginNotificationLevel::Warn => NotificationLevel::Warn,
                    rumble_client_traits::PluginNotificationLevel::Error => NotificationLevel::Error,
                };
                events.send(BackendEvent::Toast { level, text });
            }
            PluginEvent::TransferStageChanged {
                id,
                direction,
                name,
                stage,
            } => {
                // mpsc UX-notification path (legacy): the UI's media
                // cache drains this each frame.
                events.send(BackendEvent::TransferStageChanged {
                    id: id.clone(),
                    direction,
                    name: name.clone(),
                    stage: stage.clone(),
                });
                // Broadcast TransferEvent — same payload, but on the
                // domain bus so post-cutover subscribers can react
                // alongside the mpsc consumer.
                let _ = bus.transfer.send(crate::domain_events::TransferEvent::StageChanged {
                    id,
                    direction,
                    name,
                    stage,
                });
            }
        }
    })
}

/// Emit a system notice to the chat log. The projection task does the
/// actual `chat_messages.push` + repaint.
fn add_local_message(bus: &crate::projection::EventBus, text: String) {
    let _ = bus.chat.send(crate::ChatEvent::SystemNotice { text });
}

/// Handle an incoming server message and translate it into the matching
/// domain-event emissions on the bus.
fn handle_server_message(
    env: proto::Envelope,
    state: &Arc<RwLock<State>>,
    command_tx: &mpsc::UnboundedSender<Command>,
    bus: &crate::projection::EventBus,
) {
    match env.payload {
        Some(Payload::CommandResult(cr)) => {
            // Fold the outcome into `State::command_results` (via the
            // projection) so a modal with this command in flight resolves
            // it — inline error on failure, close on success. Errors are
            // deliberately NOT toasted: toasts disappear, leave no
            // record, and can't be copied.
            let _ = bus.connection.send(crate::ConnectionEvent::CommandFinished {
                command: cr.command.clone(),
                success: cr.success,
                message: cr.message.clone(),
            });
            // Every result also lands in the chat log as a persistent
            // record: successes as a system notice, failures as an
            // error row (the surface for commands fired outside a
            // modal — join denials, composer-driven DMs, …).
            if cr.success {
                add_local_message(bus, format!("✔ {}", cr.message));
            } else {
                let _ = bus.chat.send(crate::ChatEvent::ErrorNotice { text: cr.message });
            }
        }
        Some(Payload::ServerEvent(se)) => {
            if let Some(kind) = se.kind {
                match kind {
                    proto::server_event::Kind::ServerState(ss) => {
                        // Convert wire records to domain types at this ingress
                        // boundary (rooms/users with a missing/malformed id are
                        // dropped, never defaulted). Build the per-room
                        // permissions map from the server-computed values, then
                        // emit a single FullStateReplaced event. The projection
                        // handles state mutation, audio task notifications
                        // (RoomChanged + SetServerMuted), and permission recalc.
                        let rooms: Vec<rumble_protocol::Room> = ss
                            .rooms
                            .into_iter()
                            .filter_map(rumble_protocol::Room::from_proto)
                            .collect();
                        let users: Vec<rumble_protocol::User> = ss
                            .users
                            .into_iter()
                            .filter_map(rumble_protocol::User::from_proto)
                            .collect();
                        let groups: Vec<rumble_protocol::Group> =
                            ss.groups.into_iter().map(rumble_protocol::Group::from).collect();
                        let slash_commands: Vec<rumble_protocol::SlashCommand> = ss
                            .slash_commands
                            .into_iter()
                            .map(rumble_protocol::SlashCommand::from)
                            .collect();
                        let mut per_room_permissions: HashMap<Uuid, u32> = HashMap::new();
                        for room in &rooms {
                            per_room_permissions.insert(room.id, room.effective_permissions);
                        }
                        let _ = bus.room.send(crate::RoomEvent::FullStateReplaced {
                            rooms,
                            users,
                            groups,
                            slash_commands,
                            per_room_permissions,
                        });
                    }
                    proto::server_event::Kind::StateUpdate(su) => {
                        apply_state_update(su, bus);
                    }
                    proto::server_event::Kind::ChatBroadcast(cb) => {
                        // Extract message ID or generate a fallback
                        let id: [u8; 16] = cb.id.try_into().unwrap_or_else(|_| uuid::Uuid::new_v4().into_bytes());

                        // Convert timestamp_ms to SystemTime, fall back to now
                        let timestamp = if cb.timestamp_ms > 0 {
                            std::time::UNIX_EPOCH + std::time::Duration::from_millis(cb.timestamp_ms as u64)
                        } else {
                            std::time::SystemTime::now()
                        };

                        // Check if this is a chat history request
                        if crate::events::ChatHistoryRequestMessage::parse(&cb.text).is_some() {
                            debug!("Received chat history request from {}", cb.sender);
                            // Trigger sharing our chat history
                            let _ = command_tx.send(Command::ShareChatHistory);
                            // Don't add this message to chat - it's a protocol message
                            return;
                        }

                        // Check if this is a chat history response — merge messages
                        if let Some(share) = crate::events::ChatHistoryShareMessage::parse(&cb.text) {
                            debug!(
                                "Received chat history from {}: {} messages",
                                cb.sender,
                                share.content.messages.len()
                            );
                            // Pre-dedup against current state so the
                            // projection has minimal work to do.
                            let existing_ids: std::collections::HashSet<[u8; 16]> = {
                                let s = read_state(state);
                                s.chat_messages.iter().map(|m| m.id).collect()
                            };
                            let to_add: Vec<crate::events::ChatMessage> = share
                                .content
                                .to_messages()
                                .into_iter()
                                .filter(|m| !existing_ids.contains(&m.id))
                                .collect();
                            if !to_add.is_empty() {
                                let _ = bus.chat.send(crate::ChatEvent::HistoryMerged { msgs: to_add });
                            }
                            return;
                        }

                        let kind = if cb.tree.unwrap_or(false) {
                            crate::events::ChatMessageKind::Tree
                        } else {
                            crate::events::ChatMessageKind::Room
                        };

                        let attachment = cb.attachment.map(rumble_protocol::chat_attachment_from_proto);

                        let _ = bus.chat.send(crate::ChatEvent::MessageAdded {
                            msg: crate::events::ChatMessage {
                                id,
                                sender: cb.sender,
                                // Server populates sender_id from the authenticated
                                // connection; 0 means a legacy server didn't set it.
                                sender_id: if cb.sender_id != 0 { Some(cb.sender_id) } else { None },
                                text: cb.text,
                                timestamp,
                                kind,
                                attachment,
                                visibility: crate::events::ChatMessageVisibility::Normal,
                                delivery_failed: false,
                            },
                        });
                    }
                    proto::server_event::Kind::DirectMessageReceived(dm) => {
                        // Incoming DM from another user (server no longer echoes to sender)
                        let id: [u8; 16] = dm.id.try_into().unwrap_or_else(|_| uuid::Uuid::new_v4().into_bytes());
                        let timestamp = if dm.timestamp_ms > 0 {
                            std::time::UNIX_EPOCH + std::time::Duration::from_millis(dm.timestamp_ms as u64)
                        } else {
                            std::time::SystemTime::now()
                        };

                        let _ = bus.chat.send(crate::ChatEvent::MessageAdded {
                            msg: crate::events::ChatMessage {
                                id,
                                sender: dm.sender_name.clone(),
                                sender_id: Some(dm.sender_id),
                                text: dm.text,
                                timestamp,
                                kind: crate::events::ChatMessageKind::DirectMessage {
                                    other_user_id: dm.sender_id,
                                    other_username: dm.sender_name,
                                },
                                attachment: None,
                                visibility: crate::events::ChatMessageVisibility::Normal,
                                delivery_failed: false,
                            },
                        });
                    }
                    proto::server_event::Kind::KeepAlive(_) => {
                        // Ignore keep-alive for now
                    }
                    proto::server_event::Kind::WelcomeMessage(wm) => {
                        let _ = bus.chat.send(crate::ChatEvent::SystemNotice { text: wm.text });
                    }
                }
            }
        }
        Some(Payload::PermissionDenied(pd)) => {
            warn!("Permission denied: {}", pd.message);
            // Persistent, copyable record in the chat log (errors are
            // never toasted). The bus event additionally lands in
            // `State::command_results` via the projection, so a modal
            // with a command in flight can surface it inline.
            let _ = bus.chat.send(crate::ChatEvent::ErrorNotice {
                text: pd.message.clone(),
            });
            let _ = bus
                .connection
                .send(crate::ConnectionEvent::PermissionDenied { message: pd.message });
        }
        Some(Payload::UserKicked(uk)) => {
            let my_user_id = read_state(state).my_user_id;
            if my_user_id == Some(uk.user_id) {
                // We were kicked (or banned — the server formats the ban
                // details into `reason`). `state.kicked` drives the
                // persistent disconnect surface; the chat error row keeps
                // a copyable record in the log.
                let display_text = if uk.reason.is_empty() {
                    format!("Removed from the server by {}", uk.kicked_by)
                } else if uk.reason.starts_with("Banned by ") {
                    // Ban messages already name the actor + duration.
                    uk.reason.clone()
                } else {
                    format!("Kicked by {}: {}", uk.kicked_by, uk.reason)
                };
                warn!("{}", display_text);
                let _ = bus.chat.send(crate::ChatEvent::ErrorNotice { text: display_text });
                let _ = bus.connection.send(crate::ConnectionEvent::Kicked {
                    actor: uk.kicked_by,
                    message: uk.reason,
                });
                // The server will close the connection, so we don't need to disconnect explicitly
            } else {
                // Another user was kicked - they'll get a UserLeft event too
                info!("User {} was kicked by {}", uk.user_id, uk.kicked_by);
            }
        }
        Some(Payload::RegisteredUsers(ru)) => {
            // Reply to a Command::RequestRegisteredUsers pull (admin only).
            // Pure delta to the projection — the sole State writer. Convert
            // wire records to domain at the boundary; entries with a
            // non-32-byte public key are dropped as unaddressable.
            let users: Vec<rumble_protocol::RegisteredUser> = ru
                .users
                .into_iter()
                .filter_map(rumble_protocol::RegisteredUser::from_proto)
                .collect();
            let _ = bus.room.send(crate::RoomEvent::RegisteredUsersReplaced { users });
        }
        _ => {}
    }
}

/// Translate a `StateUpdate` envelope into the matching `RoomEvent`
/// emission. The projection task in `projection.rs` is the sole
/// writer of room/user/group state and the sole dispatcher of audio-task
/// notifications and file-transfer-plugin room-id updates.
///
/// Deliberately a *pure* translation: no arm may read `State` to enrich
/// an event. The projection applies events asynchronously, so any
/// receiver-side read here observes a snapshot that may predate events
/// already on the bus — a read-modify-write against it can revert or
/// drop rapid back-to-back updates (issue #39). Deltas go on the bus as
/// deltas; the projection merges them against the State it owns.
fn apply_state_update(update: proto::StateUpdate, bus: &crate::projection::EventBus) {
    use crate::RoomEvent;

    // Server's BLAKE3 hash of the post-apply ServerState. Forwarded to
    // the projection as a checkpoint so it can verify its own apply and
    // request a resync on divergence (the connection task only emits
    // events; the projection is the sole writer that can compute the
    // local hash). Empty for legacy servers that don't populate it —
    // skip the checkpoint in that case.
    let expected_hash = update.expected_hash.clone();

    let Some(u) = update.update else {
        return;
    };
    match u {
        proto::state_update::Update::RoomCreated(rc) => {
            // Convert to domain at the boundary; a room with a missing or
            // malformed id is dropped rather than defaulted to nil (which
            // would alias Root).
            if let Some(room) = rc.room.and_then(rumble_protocol::Room::from_proto) {
                let _ = bus.room.send(RoomEvent::RoomAdded { room });
            }
        }
        proto::state_update::Update::RoomDeleted(rd) => {
            if let Some(rid) = rd.room_id.and_then(|r| rumble_protocol::uuid_from_room_id(&r)) {
                let _ = bus.room.send(RoomEvent::RoomRemoved { room_id: rid });
            }
        }
        proto::state_update::Update::RoomRenamed(rr) => {
            if let Some(rid) = rr.room_id.and_then(|r| rumble_protocol::uuid_from_room_id(&r)) {
                let _ = bus.room.send(RoomEvent::RoomRenamed {
                    room_id: rid,
                    name: rr.new_name,
                });
            }
        }
        proto::state_update::Update::RoomMoved(rm) => {
            if let Some(rid) = rm.room_id.and_then(|r| rumble_protocol::uuid_from_room_id(&r)) {
                let new_parent = rm.new_parent_id.and_then(|r| rumble_protocol::uuid_from_room_id(&r));
                let _ = bus.room.send(RoomEvent::RoomMoved {
                    room_id: rid,
                    new_parent,
                });
            }
        }
        proto::state_update::Update::RoomDescriptionChanged(rdc) => {
            if let Some(rid) = rdc.room_id.and_then(|r| rumble_protocol::uuid_from_room_id(&r)) {
                let description = if rdc.description.is_empty() {
                    None
                } else {
                    Some(rdc.description)
                };
                let _ = bus.room.send(RoomEvent::RoomDescriptionSet {
                    room_id: rid,
                    description,
                });
            }
        }
        proto::state_update::Update::UserJoined(uj) => {
            // Convert to domain at the boundary; a user with no id is dropped
            // (undeliverable garbage).
            if let Some(user) = uj.user.and_then(rumble_protocol::User::from_proto) {
                let _ = bus.room.send(RoomEvent::UserJoined { user });
            }
        }
        proto::state_update::Update::UserLeft(ul) => {
            if let Some(uid) = ul.user_id {
                let _ = bus.room.send(RoomEvent::UserLeft { user_id: uid.value });
            }
        }
        proto::state_update::Update::UserMoved(um) => {
            if let (Some(uid), Some(to_room)) = (um.user_id, um.to_room_id) {
                // Whether this is *us* moving (→ my_room_id update, audio
                // room change, file-transfer nudge) is decided by the
                // projection against the State it owns; reading
                // `my_user_id` here would race the projection's apply of
                // the `Connected` event.
                let _ = bus.room.send(RoomEvent::UserMoved {
                    user_id: uid.value,
                    room_id: rumble_protocol::uuid_from_room_id(&to_room),
                });
            }
        }
        proto::state_update::Update::UserStatusChanged(usc) => {
            // Pure translation: forward the wire delta as-is. The
            // projection overlays it onto the `User` it owns and applies
            // the side effects (SetServerMuted / permission recompute if
            // it affects us) inside its locked section. Pre-merging
            // against a `State` snapshot here would race the
            // projection's apply of earlier events (issue #39).
            if let Some(uid) = usc.user_id {
                let _ = bus.room.send(RoomEvent::UserStatusChanged {
                    user_id: uid.value,
                    is_muted: usc.is_muted,
                    is_deafened: usc.is_deafened,
                    server_muted: usc.server_muted,
                    is_elevated: usc.is_elevated,
                });
            }
        }
        proto::state_update::Update::GroupChanged(gc) => {
            if gc.deleted {
                if let Some(group) = gc.group {
                    let _ = bus.room.send(RoomEvent::GroupRemoved { name: group.name });
                }
            } else if let Some(group) = gc.group {
                // Existing-vs-new is decided in the projection (which
                // holds the source of truth); we emit Modified and the
                // projection upserts.
                let _ = bus.room.send(RoomEvent::GroupModified {
                    group: rumble_protocol::Group::from(group),
                });
            }
        }
        proto::state_update::Update::UserGroupChanged(ugc) => {
            // Pure translation, same shape as UserStatusChanged above.
            let _ = bus.room.send(RoomEvent::UserGroupChanged {
                user_id: ugc.user_id,
                group: ugc.group,
                added: ugc.added,
            });
        }
        proto::state_update::Update::RoomAclChanged(rac) => {
            if let Some(rid) = rac.room_id.and_then(|r| rumble_protocol::uuid_from_room_id(&r)) {
                let _ = bus.room.send(RoomEvent::RoomAclChanged {
                    room_id: rid,
                    inherit_acl: rac.inherit_acl,
                    acls: rac
                        .entries
                        .into_iter()
                        .map(rumble_protocol::RoomAclEntry::from)
                        .collect(),
                    // The server-computed effective bitmask for this
                    // editor isn't included in the proto envelope today;
                    // projection will recompute locally.
                    effective: 0,
                    per_room_recompute: HashMap::new(),
                });
            }
        }
    }

    // Forward the server's expected post-apply hash so the projection
    // can verify and resync on divergence. Ordering within the room
    // channel guarantees the projection sees this after the delta above.
    if !expected_hash.is_empty() {
        let _ = bus.room.send(RoomEvent::StateHashCheckpoint { expected_hash });
    }
}

#[cfg(test)]
mod self_status_interlock_tests {
    use super::SelfStatusInterlock;

    #[test]
    fn deafen_implies_mute_and_undeafen_restores_unmuted() {
        let mut st = SelfStatusInterlock::default();
        assert_eq!(st.apply_deafen(true), (true, true), "deafen mutes");
        assert_eq!(
            st.apply_deafen(false),
            (false, false),
            "undeafen restores pre-deafen unmuted"
        );
    }

    #[test]
    fn explicit_mute_sticks_past_undeafen() {
        let mut st = SelfStatusInterlock::default();
        st.apply_mute(true);
        st.apply_deafen(true);
        assert_eq!(
            st.apply_deafen(false),
            (true, false),
            "was muted before deafen — stays muted"
        );

        // Muting *during* the deafen sticks too.
        let mut st = SelfStatusInterlock::default();
        st.apply_deafen(true);
        st.apply_mute(true);
        assert_eq!(
            st.apply_deafen(false),
            (true, false),
            "explicit mute while deafened sticks"
        );
    }

    #[test]
    fn unmute_while_deafened_undeafens() {
        let mut st = SelfStatusInterlock::default();
        st.apply_deafen(true);
        assert_eq!(
            st.apply_mute(false),
            (false, false),
            "cannot transmit while unable to hear"
        );
    }

    #[test]
    fn redundant_requests_are_stable() {
        let mut st = SelfStatusInterlock::default();
        st.apply_deafen(true);
        assert_eq!(st.apply_deafen(true), (true, true), "double deafen is idempotent");
        st.apply_deafen(false);
        assert_eq!(st.apply_deafen(false), (false, false), "double undeafen is idempotent");
        assert_eq!(st.apply_mute(false), (false, false), "unmute while unmuted is a no-op");
    }
}
