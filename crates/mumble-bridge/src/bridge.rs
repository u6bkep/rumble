use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{Arc, RwLock},
};

use anyhow::Result;
use prost::Message;
use rumble_protocol::proto::{self, envelope::Payload};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::{
    config::BridgeConfig,
    mumble_proto::{MessageType, mumble},
    mumble_server::{self, MumbleOutbound},
    mumble_voice,
    reconcile::{self, SkipRules, SyncMessage},
    rumble_client,
    state::{BridgeState, ChannelMap},
};

/// Acquire a read lock, recovering from poison if another thread panicked.
pub fn read_bridge(state: &RwLock<BridgeState>) -> std::sync::RwLockReadGuard<'_, BridgeState> {
    state.read().unwrap_or_else(|e| e.into_inner())
}

/// Acquire a write lock, recovering from poison if another thread panicked.
pub fn write_bridge(state: &RwLock<BridgeState>) -> std::sync::RwLockWriteGuard<'_, BridgeState> {
    state.write().unwrap_or_else(|e| e.into_inner())
}

/// Events from Mumble clients or the Rumble connection, funneled into the bridge.
#[derive(Debug)]
pub enum BridgeEvent {
    /// A Mumble client completed authentication.
    MumbleClientJoined { session: u32, username: String },
    /// A Mumble client disconnected.
    MumbleClientLeft { session: u32 },
    /// Register a sender for a Mumble client.
    MumbleClientSender {
        session: u32,
        sender: mpsc::UnboundedSender<MumbleOutbound>,
    },
    /// Mumble client sent a ping.
    MumblePing { session: u32, payload: Vec<u8> },
    /// Mumble client sent voice data.
    MumbleVoice { session: u32, data: Vec<u8> },
    /// Mumble client sent a text message.
    MumbleChat {
        session: u32,
        message: String,
        /// Target session IDs for private messages (Mumble TextMessage.session field).
        target_sessions: Vec<u32>,
        /// Target tree IDs for tree messages (Mumble TextMessage.tree_id field).
        target_tree_ids: Vec<u32>,
    },
    /// Mumble client changed channel.
    MumbleChannelChange { session: u32, channel_id: u32 },
    /// Mumble client changed mute/deaf state.
    MumbleMuteDeafChange {
        session: u32,
        is_muted: Option<bool>,
        is_deafened: Option<bool>,
    },
    /// Received a Rumble envelope from the server.
    RumbleEnvelope(proto::Envelope),
    /// Received a Rumble voice datagram.
    RumbleVoice(proto::VoiceDatagram),
    /// The Rumble receiver task has exited (connection error or stream closed).
    ///
    /// This signals `run_bridge` to break and trigger reconnect logic, because
    /// inbound Rumble events are no longer flowing.
    RumbleReceiverDied,
}

/// Per-client sender handle.
pub(crate) struct ClientSender {
    pub tx: mpsc::UnboundedSender<MumbleOutbound>,
}

/// Persistent state that survives across reconnects.
pub struct BridgeLoopState {
    /// Outbound channels for each connected Mumble client.
    pub(crate) client_senders: HashMap<u32, ClientSender>,
    /// Per-Mumble-session sequence counters (Mumble->Rumble direction).
    pub(crate) mumble_to_rumble_seq: HashMap<u32, u32>,
    /// Per-Rumble-user outbound sequence counters (Rumble->Mumble direction).
    pub(crate) rumble_outbound_seq: HashMap<u64, u64>,
}

impl Default for BridgeLoopState {
    fn default() -> Self {
        Self::new()
    }
}

impl BridgeLoopState {
    pub fn new() -> Self {
        Self {
            client_senders: HashMap::new(),
            mumble_to_rumble_seq: HashMap::new(),
            rumble_outbound_seq: HashMap::new(),
        }
    }
}

/// Run the core bridge event loop.
///
/// Consumes events from both Mumble clients and the Rumble connection,
/// translating and forwarding messages between the two protocols.
/// Returns when the shutdown signal fires or the event channel closes.
/// `loop_state` persists across reconnects to preserve client senders and
/// sequence counters.
/// Why [`run_bridge`] returned (beyond hard errors).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BridgeExit {
    /// Event loop ended: shutdown signal, connection loss, or channel close.
    EventLoopEnded,
    /// The server rejected our ControllerHello (bridge key not authorized as a
    /// controller). The connection is still alive but useless as a bridge —
    /// the caller must tear it down and retry, so a later `add-controller` on
    /// the server is picked up without restarting the bridge.
    ControllerRejected,
}

pub async fn run_bridge(
    config: Arc<BridgeConfig>,
    bridge_state: Arc<RwLock<BridgeState>>,
    mut bridge_rx: mpsc::UnboundedReceiver<BridgeEvent>,
    rumble_conn: rumble_desktop::QuinnConnection,
    rumble_send: &mut rumble_desktop::QuinnTransport,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
    loop_state: &mut BridgeLoopState,
) -> (Result<BridgeExit>, mpsc::UnboundedReceiver<BridgeEvent>) {
    let client_senders = &mut loop_state.client_senders;
    let rumble_outbound_seq = &mut loop_state.rumble_outbound_seq;
    let mumble_to_rumble_seq = &mut loop_state.mumble_to_rumble_seq;
    // (virtual_user_id, mumble_session) pairs that need MoveParticipant after registration
    let mut pending_join_rooms: Vec<(u64, u32)> = Vec::new();
    // Virtual user IDs that arrived late (Mumble client already left) and need cleanup
    let mut pending_unregister: Vec<u64> = Vec::new();

    info!("Bridge event loop started");

    let mut shutdown_requested = false;
    let mut exit_reason = BridgeExit::EventLoopEnded;

    loop {
        let event = tokio::select! {
            event = bridge_rx.recv() => {
                match event {
                    Some(e) => e,
                    None => break,
                }
            }
            _ = shutdown_rx.changed() => {
                info!("Shutdown signal received");
                shutdown_requested = true;
                break;
            }
            reason = rumble_conn.closed() => {
                warn!(%reason, "Rumble QUIC connection closed");
                break;
            }
        };
        match event {
            BridgeEvent::MumbleClientJoined { session, username } => {
                info!(session, %username, "Mumble client joined bridge");

                // Notify all existing Mumble clients about the new user
                let user_state = mumble::UserState {
                    session: Some(session),
                    name: Some(username.clone()),
                    channel_id: Some(0),
                    ..Default::default()
                };
                broadcast_to_mumble_except(client_senders, session, MessageType::UserState, &user_state);

                // Register this Mumble client as a virtual user on the Rumble server
                {
                    let mut state = write_bridge(&bridge_state);
                    state.pending_registrations.push((username.clone(), session));
                }
                if let Err(e) = rumble_client::send_register_participant(rumble_send, &username, Some("Mumble")).await {
                    warn!(error = %e, %username, "Failed to send RegisterParticipant");
                }
            }

            BridgeEvent::MumbleClientLeft { session } => {
                client_senders.remove(&session);
                mumble_to_rumble_seq.remove(&session);

                let (username, virtual_user_id) = {
                    let mut state = write_bridge(&bridge_state);
                    let username = state.mumble_clients.get(&session).map(|c| c.username.clone());
                    let virtual_user_id = state.virtual_user_map.remove(&session);
                    if let Some(vid) = virtual_user_id {
                        state.reverse_virtual_user_map.remove(&vid);
                    }
                    // Also clean up any pending registration for this session
                    state.pending_registrations.retain(|(_, s)| *s != session);
                    (username, virtual_user_id)
                };
                info!(session, username = ?username, virtual_user_id = ?virtual_user_id, "Mumble client left bridge");

                // Unregister the virtual user on the Rumble server
                if let Some(vid) = virtual_user_id
                    && let Err(e) = rumble_client::send_unregister_participant(rumble_send, vid).await
                {
                    warn!(error = %e, vid, "Failed to send UnregisterParticipant");
                }

                // Notify remaining Mumble clients
                let remove = mumble::UserRemove {
                    session,
                    actor: None,
                    reason: Some("Disconnected".to_string()),
                    ban: None,
                    ban_certificate: None,
                    ban_ip: None,
                };
                broadcast_to_all_mumble(client_senders, MessageType::UserRemove, &remove);
            }

            BridgeEvent::MumbleClientSender { session, sender } => {
                // Send the initial channel/user snapshot and register the
                // sender in the same event-loop step. Doing both here means no
                // StateUpdate/ServerState can land between snapshot and
                // registration (it is either reflected in the snapshot or
                // broadcast to the now-registered sender) — previously the
                // handshake snapshotted before this event was processed, so an
                // update in that window was lost for the new client.
                send_initial_sync(&config, &bridge_state, session, &sender);
                client_senders.insert(session, ClientSender { tx: sender });
            }

            BridgeEvent::MumblePing { session, payload } => {
                if let Some(client) = client_senders.get(&session) {
                    // Parse the client's Ping, preserve timestamp, zero server stats
                    let response = if let Ok(ping) = mumble::Ping::decode(&*payload) {
                        mumble::Ping {
                            timestamp: ping.timestamp,
                            good: Some(0),
                            late: Some(0),
                            lost: Some(0),
                            resync: Some(0),
                            udp_packets: Some(0),
                            tcp_packets: Some(0),
                            udp_ping_avg: Some(0.0),
                            udp_ping_var: Some(0.0),
                            tcp_ping_avg: Some(0.0),
                            tcp_ping_var: Some(0.0),
                        }
                        .encode_to_vec()
                    } else {
                        payload
                    };
                    let _ = client.tx.send(MumbleOutbound::Protobuf {
                        msg_type: MessageType::Ping as u16,
                        payload: response,
                    });
                }
            }

            BridgeEvent::MumbleVoice { session, data } => {
                // Look up the virtual user ID and self-mute state for this session
                let (virtual_user_id, sender_muted) = {
                    let state = read_bridge(&bridge_state);
                    (
                        state.virtual_user_map.get(&session).copied(),
                        state.mumble_clients.get(&session).is_some_and(|c| c.is_muted),
                    )
                };

                // Drop voice from self-muted senders, as murmur does. The
                // Rumble server also drops them once SetParticipantStatus has
                // synced; this covers the window before that.
                if sender_muted {
                    continue;
                }

                // Drop voice if the virtual user hasn't been registered yet
                let virtual_user_id = match virtual_user_id {
                    Some(id) => id,
                    None => continue,
                };

                // Parse the Mumble voice packet and forward to Rumble as datagram
                if let Some(voice) = mumble_voice::parse_voice_packet(&data) {
                    // Target 31 = server loopback (the client's echo test):
                    // echo straight back to the sender and nothing else.
                    if voice.target == 31 {
                        if let Some(client) = client_senders.get(&session) {
                            let echo = mumble_voice::encode_voice_packet(
                                session,
                                voice.sequence,
                                &voice.opus_data,
                                voice.is_last,
                            );
                            let _ = client.tx.send(MumbleOutbound::Voice(echo));
                        }
                        continue;
                    }
                    // Other non-zero targets are whispers/shouts, which the
                    // bridge doesn't support. Drop them rather than leaking a
                    // whisper to the whole room as normal speech.
                    if voice.target != 0 {
                        debug!(
                            session,
                            target = voice.target,
                            "Dropping unsupported whisper-target voice"
                        );
                        continue;
                    }
                    // Use bridge-owned sequence counter instead of Mumble's sequence.
                    // Mumble sequences increment by iFramesPerPacket (e.g. 2) per packet,
                    // but Rumble's jitter buffer expects consecutive per-packet sequences.
                    let seq = mumble_to_rumble_seq.entry(session).or_insert(0);
                    *seq = seq.wrapping_add(1);
                    // Media timestamp on the Rumble clock: the bridge relays a
                    // contiguous stream (one 20 ms frame per packet), so frame
                    // index == bridge sequence and the timestamp is seq * 20 ms.
                    // The Rumble receiver uses this to tell silence from loss.
                    let datagram = proto::VoiceDatagram {
                        opus_data: voice.opus_data,
                        sequence: *seq,
                        timestamp_us: *seq as u64 * 20_000,
                        end_of_stream: voice.is_last,
                        sender_id: Some(virtual_user_id),
                        room_id: None,
                    };
                    let encoded = datagram.encode_to_vec();
                    if let Err(e) = rumble_conn.send_datagram(encoded.into()) {
                        warn!(error = %e, "Failed to send voice datagram to Rumble");
                    }
                }
            }

            BridgeEvent::MumbleChat {
                session,
                message,
                target_sessions,
                target_tree_ids,
            } => {
                // Look up the virtual user ID for per-user chat attribution
                let virtual_user_id = {
                    let state = read_bridge(&bridge_state);
                    state.virtual_user_map.get(&session).copied()
                };

                if !target_sessions.is_empty() {
                    // Private message targeting specific sessions.
                    // Resolve Mumble sessions to Rumble user IDs while holding the
                    // lock, then drop the lock before the async sends. All routing
                    // (including to Mumble clients on this bridge) goes through the
                    // server, which delivers back via DirectMessageReceived —
                    // private messages must never hit the local broadcast below.
                    let target_rumble_ids: Vec<u64> = {
                        let state = read_bridge(&bridge_state);
                        target_sessions
                            .iter()
                            .filter_map(|&ts| {
                                state
                                    .virtual_user_map
                                    .get(&ts)
                                    .copied()
                                    .or_else(|| state.users.get_rumble_id(ts))
                            })
                            .collect()
                    };
                    for target_id in target_rumble_ids {
                        if let Err(e) = rumble_client::send_direct_message(rumble_send, target_id, &message).await {
                            warn!(error = %e, target_id, "Failed to send DM to Rumble");
                        }
                    }
                    continue;
                }

                let is_tree = !target_tree_ids.is_empty();

                if let Some(vid) = virtual_user_id {
                    // Route as the virtual user so the server attributes the
                    // message to the actual sender and runs the TEXT_MESSAGE ACL
                    // against the participant, not the bridge. A tree message
                    // targets the subtree rooted at the first listed channel
                    // (Mumble allows several targets; the bridge supports the
                    // primary one, matching the old flattening).
                    let room_id = if is_tree {
                        let state = read_bridge(&bridge_state);
                        target_tree_ids
                            .first()
                            .and_then(|&ch| {
                                state
                                    .channels
                                    .get_rumble_uuid(ch)
                                    .or((ch == 0).then_some(rumble_protocol::ROOT_ROOM_UUID))
                            })
                            .map(rumble_protocol::room_id_from_uuid)
                    } else {
                        None
                    };
                    if let Err(e) =
                        rumble_client::send_participant_chat(rumble_send, vid, &message, room_id, is_tree).await
                    {
                        warn!(error = %e, "Failed to send ParticipantChat to Rumble");
                    }
                } else {
                    // Virtual user not registered yet, fall back to prefixed bridge chat
                    let username = {
                        let state = read_bridge(&bridge_state);
                        state
                            .mumble_clients
                            .get(&session)
                            .map(|c| c.username.clone())
                            .unwrap_or_else(|| format!("session-{}", session))
                    };
                    let prefixed = format!("[{}] {}", username, message);
                    if let Err(e) = rumble_client::send_chat(rumble_send, &config.bridge_name, &prefixed, is_tree).await
                    {
                        warn!(error = %e, "Failed to send chat to Rumble");
                    }
                }

                // Also deliver locally to other Mumble clients (the server never
                // echoes a participant's chat back to its own controller). Plain
                // channel messages go only to clients in the sender's channel;
                // tree messages only to clients in the targeted subtree(s),
                // matching murmur's room scoping.
                let state = read_bridge(&bridge_state);
                let (origin_channel, target_channels) = if is_tree {
                    let mut set = HashSet::new();
                    for &ch in &target_tree_ids {
                        set.extend(collect_subtree_channels(&state.rumble_rooms, &state.channels, ch));
                    }
                    (target_tree_ids[0], set)
                } else {
                    let ch = state.mumble_clients.get(&session).map(|c| c.channel_id).unwrap_or(0);
                    (ch, HashSet::from([ch]))
                };
                let text_msg = mumble::TextMessage {
                    actor: Some(session),
                    channel_id: vec![origin_channel],
                    message: Some(message),
                    ..Default::default()
                };
                let payload = text_msg.encode_to_vec();
                for (&client_session, sender) in client_senders.iter() {
                    if client_session == session {
                        continue;
                    }
                    let in_target = state
                        .mumble_clients
                        .get(&client_session)
                        .is_some_and(|c| target_channels.contains(&c.channel_id));
                    if in_target {
                        let _ = sender.tx.send(MumbleOutbound::Protobuf {
                            msg_type: MessageType::TextMessage as u16,
                            payload: payload.clone(),
                        });
                    }
                }
            }

            BridgeEvent::MumbleChannelChange { session, channel_id } => {
                let (virtual_user_id, room_uuid) = {
                    let mut state = write_bridge(&bridge_state);
                    if let Some(client) = state.mumble_clients.get_mut(&session) {
                        client.channel_id = channel_id;
                    }
                    let vid = state.virtual_user_map.get(&session).copied();
                    let room_uuid = state.channels.get_rumble_uuid(channel_id);
                    (vid, room_uuid)
                };

                // Move the virtual user to the corresponding Rumble room
                if let (Some(vid), Some(uuid)) = (virtual_user_id, room_uuid) {
                    let room_id = rumble_protocol::room_id_from_uuid(uuid);
                    if let Err(e) = rumble_client::send_move_participant(rumble_send, vid, room_id).await {
                        warn!(error = %e, vid, "Failed to send MoveParticipant");
                    }
                }

                let user_state = mumble::UserState {
                    session: Some(session),
                    channel_id: Some(channel_id),
                    ..Default::default()
                };
                broadcast_to_all_mumble(client_senders, MessageType::UserState, &user_state);
            }

            BridgeEvent::MumbleMuteDeafChange {
                session,
                is_muted,
                is_deafened,
            } => {
                let (virtual_user_id, final_muted, final_deafened) = {
                    let mut state = write_bridge(&bridge_state);
                    if let Some(client) = state.mumble_clients.get_mut(&session) {
                        if let Some(m) = is_muted {
                            client.is_muted = m;
                        }
                        if let Some(d) = is_deafened {
                            client.is_deafened = d;
                        }
                        // Enforce Mumble invariant: deaf implies mute, unmute clears deaf
                        if client.is_deafened {
                            client.is_muted = true;
                        }
                        if !client.is_muted {
                            client.is_deafened = false;
                        }
                    }
                    let vid = state.virtual_user_map.get(&session).copied();
                    let client = state.mumble_clients.get(&session);
                    let m = client.map(|c| c.is_muted).unwrap_or(false);
                    let d = client.map(|c| c.is_deafened).unwrap_or(false);
                    (vid, m, d)
                };

                if let Some(vid) = virtual_user_id
                    && let Err(e) =
                        rumble_client::send_set_participant_status(rumble_send, vid, final_muted, final_deafened).await
                {
                    warn!(error = %e, vid, "Failed to send SetParticipantStatus");
                }

                // Broadcast the enforced mute/deaf state to all Mumble clients,
                // including the actor: a Mumble client only updates its own
                // mute/deaf flags from the server's UserState echo.
                let user_state = mumble::UserState {
                    session: Some(session),
                    actor: Some(session),
                    self_mute: Some(final_muted),
                    self_deaf: Some(final_deafened),
                    ..Default::default()
                };
                broadcast_to_all_mumble(client_senders, MessageType::UserState, &user_state);
            }

            BridgeEvent::RumbleEnvelope(env) => {
                let controller_rejected = handle_rumble_envelope(
                    env,
                    &bridge_state,
                    client_senders,
                    rumble_outbound_seq,
                    &mut pending_join_rooms,
                    &mut pending_unregister,
                );
                if controller_rejected {
                    // Connected but not authorized as a controller: staying on
                    // this connection would leave the bridge visible as a
                    // plain user and it would never re-attempt ControllerHello.
                    // Hand control back so the caller reconnects periodically
                    // until the operator runs `server add-controller`.
                    exit_reason = BridgeExit::ControllerRejected;
                    break;
                }

                // Process any pending join-room requests from ParticipantRegistered
                for (vid, session) in pending_join_rooms.drain(..) {
                    let (room_id, is_muted, is_deafened) = {
                        let state = read_bridge(&bridge_state);
                        let client = state.mumble_clients.get(&session);
                        let channel_id = client.map(|c| c.channel_id);
                        let room_id = channel_id
                            .and_then(|ch| state.channels.get_rumble_uuid(ch))
                            .map(rumble_protocol::room_id_from_uuid)
                            .unwrap_or_else(rumble_protocol::root_room_id);
                        let is_muted = client.map(|c| c.is_muted).unwrap_or(false);
                        let is_deafened = client.map(|c| c.is_deafened).unwrap_or(false);
                        (room_id, is_muted, is_deafened)
                    };
                    if let Err(e) = rumble_client::send_move_participant(rumble_send, vid, room_id).await {
                        warn!(error = %e, vid, "Failed to send MoveParticipant for new virtual user");
                    }
                    // Sync mute/deaf state for the newly registered virtual user
                    if (is_muted || is_deafened)
                        && let Err(e) =
                            rumble_client::send_set_participant_status(rumble_send, vid, is_muted, is_deafened).await
                    {
                        warn!(error = %e, vid, "Failed to sync mute/deaf state for new virtual user");
                    }
                }

                // Clean up orphaned virtual users (Mumble client left before registration completed)
                for vid in pending_unregister.drain(..) {
                    if let Err(e) = rumble_client::send_unregister_participant(rumble_send, vid).await {
                        warn!(error = %e, vid, "Failed to send UnregisterParticipant for orphaned virtual user");
                    }
                }
            }

            BridgeEvent::RumbleVoice(datagram) => {
                handle_rumble_voice(datagram, &bridge_state, client_senders, rumble_outbound_seq);
            }

            BridgeEvent::RumbleReceiverDied => {
                // The Rumble receiver task exited (connection error or stream EOF).
                // Break so the outer reconnect loop can tear down and retry.
                warn!("Rumble receiver task died — inbound events halted, triggering reconnect");
                break;
            }
        }
    }

    // Only attempt graceful cleanup on intentional shutdown (signal),
    // not when the QUIC connection died underneath us.
    if shutdown_requested {
        let virtual_users: Vec<u64> = {
            let state = read_bridge(&bridge_state);
            state.virtual_user_map.values().copied().collect()
        };
        if !virtual_users.is_empty() {
            info!(count = virtual_users.len(), "Unregistering virtual users on shutdown");
            for vid in virtual_users {
                if let Err(e) = rumble_client::send_unregister_participant(rumble_send, vid).await {
                    warn!(error = %e, vid, "Failed to unregister virtual user on shutdown");
                }
            }
        }
        rumble_conn.close(0u32.into(), b"bridge shutdown");
    }

    info!("Bridge event loop ended");
    (Ok(exit_reason), bridge_rx)
}

/// Send the post-handshake state snapshot (channels, users, self, ServerSync,
/// ServerConfig) to a freshly authenticated Mumble client.
///
/// Runs inside the bridge event loop (see `MumbleClientSender`) so the
/// snapshot is atomic with sender registration relative to state updates.
fn send_initial_sync(
    config: &BridgeConfig,
    bridge_state: &Arc<RwLock<BridgeState>>,
    session: u32,
    sender: &mpsc::UnboundedSender<MumbleOutbound>,
) {
    let (channels, users, client, welcome) = {
        let mut state = write_bridge(bridge_state);
        let state = &mut *state;
        let channels = mumble_server::build_channel_states(state);
        let users = mumble_server::build_user_states(state, session);
        let client = state.mumble_clients.get(&session).cloned();
        let welcome = state.welcome_message.clone();
        (channels, users, client, welcome)
    };
    let Some(client) = client else {
        // The client disconnected while this event was queued; the
        // MumbleClientLeft event behind us cleans up the sender again.
        debug!(session, "Mumble client gone before initial sync");
        return;
    };

    fn send(sender: &mpsc::UnboundedSender<MumbleOutbound>, msg_type: MessageType, msg: &impl Message) {
        let _ = sender.send(MumbleOutbound::Protobuf {
            msg_type: msg_type as u16,
            payload: msg.encode_to_vec(),
        });
    }

    for ch in &channels {
        send(sender, MessageType::ChannelState, ch);
    }
    for us in &users {
        send(sender, MessageType::UserState, us);
    }

    // The connecting client's own state.
    let self_user = mumble::UserState {
        session: Some(session),
        name: Some(client.username),
        channel_id: Some(client.channel_id),
        ..Default::default()
    };
    send(sender, MessageType::UserState, &self_user);

    // Use the Rumble server's welcome message if available, otherwise fall
    // back to config.
    let welcome_text = welcome.unwrap_or_else(|| config.welcome_text.clone());

    let sync = mumble::ServerSync {
        session: Some(session),
        max_bandwidth: Some(config.max_bandwidth),
        welcome_text: Some(welcome_text.clone()),
        permissions: Some(0x07FFFFFF), // All permissions
    };
    send(sender, MessageType::ServerSync, &sync);

    let server_config = mumble::ServerConfig {
        max_bandwidth: Some(config.max_bandwidth),
        welcome_text: Some(welcome_text),
        allow_html: Some(true),
        message_length: Some(5000),
        image_message_length: Some(131072),
        max_users: Some(100),
        recording_allowed: Some(false),
    };
    send(sender, MessageType::ServerConfig, &server_config);
}

/// Handle a Rumble server envelope and forward relevant events to Mumble clients.
///
/// Returns `true` when the server rejected our ControllerHello — the caller
/// must tear the connection down and retry (see [`BridgeExit::ControllerRejected`]).
fn handle_rumble_envelope(
    env: proto::Envelope,
    bridge_state: &Arc<RwLock<BridgeState>>,
    client_senders: &HashMap<u32, ClientSender>,
    rumble_outbound_seq: &mut HashMap<u64, u64>,
    pending_join_rooms: &mut Vec<(u64, u32)>,
    pending_unregister: &mut Vec<u64>,
) -> bool {
    match env.payload {
        Some(Payload::ServerEvent(se)) => {
            if let Some(kind) = se.kind {
                match kind {
                    proto::server_event::Kind::ServerState(ss) => {
                        // Full snapshot (initial connect, reconnect refresh, or
                        // server resync): diff it against the previously
                        // projected state and broadcast the delta to all
                        // connected Mumble clients. This is the single
                        // reconciliation point for anything missed while the
                        // Rumble connection was down (ghost users, missing
                        // joins, channel changes) and prunes stale proxy
                        // sessions.
                        // Convert the wire snapshot to domain types at this
                        // boundary; malformed records (missing id) are dropped.
                        let new_rooms: Vec<rumble_protocol::Room> = ss
                            .rooms
                            .into_iter()
                            .filter_map(rumble_protocol::Room::from_proto)
                            .collect();
                        let new_users: Vec<rumble_protocol::User> = ss
                            .users
                            .into_iter()
                            .filter_map(rumble_protocol::User::from_proto)
                            .collect();
                        let (rooms, users) = (new_rooms.len(), new_users.len());
                        let out = {
                            let mut state = write_bridge(bridge_state);
                            let state = &mut *state;
                            // Same skip rules as handle_state_update: never
                            // give our own user or virtual users (registered
                            // or in-flight, matched by username) a proxy
                            // session or broadcast them as duplicates.
                            let skip = SkipRules {
                                bridge_user_id: state.bridge_user_id,
                                virtual_user_ids: state.reverse_virtual_user_map.keys().copied().collect(),
                                pending_usernames: state
                                    .pending_registrations
                                    .iter()
                                    .map(|(name, _)| name.clone())
                                    .collect(),
                            };
                            let old_rooms = std::mem::take(&mut state.rumble_rooms);
                            let old_users = std::mem::take(&mut state.rumble_users);
                            let out = reconcile::reconcile_server_state(
                                &old_rooms,
                                &old_users,
                                &new_rooms,
                                &new_users,
                                &mut state.channels,
                                &mut state.users,
                                &skip,
                            );
                            state.rumble_rooms = new_rooms;
                            state.rumble_users = new_users;
                            out
                        };
                        for rumble_id in &out.removed_user_ids {
                            rumble_outbound_seq.remove(rumble_id);
                        }
                        if !out.messages.is_empty() {
                            info!(
                                delta = out.messages.len(),
                                pruned_users = out.removed_user_ids.len(),
                                "Reconciled full Rumble state -> broadcasting delta to Mumble clients"
                            );
                        }
                        for msg in &out.messages {
                            match msg {
                                SyncMessage::UserRemove(m) => {
                                    broadcast_to_all_mumble(client_senders, MessageType::UserRemove, m)
                                }
                                SyncMessage::UserState(m) => {
                                    broadcast_to_all_mumble(client_senders, MessageType::UserState, m)
                                }
                                SyncMessage::ChannelRemove(m) => {
                                    broadcast_to_all_mumble(client_senders, MessageType::ChannelRemove, m)
                                }
                                SyncMessage::ChannelState(m) => {
                                    broadcast_to_all_mumble(client_senders, MessageType::ChannelState, m)
                                }
                            }
                        }
                        debug!(rooms, users, "Rumble state refreshed");
                    }

                    proto::server_event::Kind::StateUpdate(su) => {
                        handle_state_update(su, bridge_state, client_senders, rumble_outbound_seq);
                    }

                    proto::server_event::Kind::ChatBroadcast(cb) => {
                        let text = format!("{}: {}", cb.sender, cb.text);
                        let is_tree = cb.tree.unwrap_or(false);

                        // Resolve the sender for attribution (Mumble session ID)
                        // and room scoping. The server only sent this broadcast
                        // because someone in the sender's room (subtree, if tree)
                        // should see it — mirror that scoping here instead of
                        // fanning out to every connected Mumble client.
                        let (actor, targets) = {
                            let state = read_bridge(bridge_state);
                            // Prefer the server-assigned sender_id (0 = unset on
                            // older servers); fall back to a username match.
                            let rumble_user_id = if cb.sender_id != 0 {
                                Some(cb.sender_id)
                            } else {
                                state
                                    .rumble_users
                                    .iter()
                                    .find(|u| u.username == cb.sender)
                                    .map(|u| u.user_id)
                            };
                            let actor = rumble_user_id.and_then(|rid| {
                                // Check if this is one of our virtual users (Mumble client)
                                state
                                    .reverse_virtual_user_map
                                    .get(&rid)
                                    .copied()
                                    // Otherwise look up as a remote Rumble user
                                    .or_else(|| state.users.get_mumble_session(rid))
                            });
                            let targets =
                                resolve_chat_sender_channel(&state, cb.sender_id, &cb.sender).map(|sender_channel| {
                                    let set = if is_tree {
                                        collect_subtree_channels(&state.rumble_rooms, &state.channels, sender_channel)
                                    } else {
                                        HashSet::from([sender_channel])
                                    };
                                    (sender_channel, set)
                                });
                            (actor, targets)
                        };

                        if let Some((sender_channel, target_channels)) = targets {
                            let text_msg = mumble::TextMessage {
                                actor,
                                channel_id: vec![sender_channel],
                                message: Some(text),
                                ..Default::default()
                            };
                            let payload = text_msg.encode_to_vec();
                            let state = read_bridge(bridge_state);
                            for (&client_session, sender) in client_senders.iter() {
                                let in_target = state
                                    .mumble_clients
                                    .get(&client_session)
                                    .is_some_and(|c| target_channels.contains(&c.channel_id));
                                if in_target {
                                    let _ = sender.tx.send(MumbleOutbound::Protobuf {
                                        msg_type: MessageType::TextMessage as u16,
                                        payload: payload.clone(),
                                    });
                                }
                            }
                        } else {
                            // The sender's room couldn't be resolved (e.g. a
                            // hidden author not in the roster) — over-delivering
                            // beats dropping, so keep the broadcast-to-all path.
                            let text_msg = mumble::TextMessage {
                                actor,
                                channel_id: vec![0],
                                message: Some(text),
                                ..Default::default()
                            };
                            broadcast_to_all_mumble(client_senders, MessageType::TextMessage, &text_msg);
                        }
                    }

                    proto::server_event::Kind::DirectMessageReceived(dm) => {
                        // A DM directed at one of our virtual users.
                        // Use target_user_id to find the correct Mumble session.
                        let target_session = {
                            let state = read_bridge(bridge_state);
                            state.reverse_virtual_user_map.get(&dm.target_user_id).copied()
                        };

                        if let Some(session) = target_session {
                            let actor = {
                                let state = read_bridge(bridge_state);
                                state.users.get_mumble_session(dm.sender_id)
                            };
                            let text = format!("[DM] {}: {}", dm.sender_name, dm.text);
                            let text_msg = mumble::TextMessage {
                                actor,
                                message: Some(text),
                                ..Default::default()
                            };
                            send_to_mumble_session(client_senders, session, MessageType::TextMessage, &text_msg);
                        } else {
                            debug!(
                                target_user_id = dm.target_user_id,
                                "DM target is not a virtual user on this bridge, ignoring"
                            );
                        }
                    }

                    proto::server_event::Kind::KeepAlive(_) => {}

                    proto::server_event::Kind::WelcomeMessage(wm) => {
                        info!("Received welcome message from Rumble server");
                        let mut state = write_bridge(bridge_state);
                        state.welcome_message = Some(wm.text);
                    }
                }
            }
        }
        Some(Payload::ParticipantRegistered(bur)) => {
            let mut state = write_bridge(bridge_state);
            let pending_idx = state
                .pending_registrations
                .iter()
                .position(|(name, _)| name == &bur.username);
            if let Some(session) = pending_idx.map(|i| state.pending_registrations.remove(i).1) {
                state.virtual_user_map.insert(session, bur.user_id);
                state.reverse_virtual_user_map.insert(bur.user_id, session);
                info!(
                    session,
                    virtual_user_id = bur.user_id,
                    username = %bur.username,
                    "Virtual user registered"
                );

                // Place the virtual user in the correct room
                pending_join_rooms.push((bur.user_id, session));
            } else {
                // Mumble client disconnected while registration was pending.
                // The virtual user was created on the server but has no owner -- clean it up.
                warn!(
                    username = %bur.username,
                    user_id = bur.user_id,
                    "ParticipantRegistered for departed client, scheduling cleanup"
                );
                pending_unregister.push(bur.user_id);
            }
        }
        Some(Payload::CommandResult(cr)) => {
            if cr.success {
                debug!(command = %cr.command, message = %cr.message, "Rumble command result");
            } else {
                // Failures here are the bridge's only feedback channel for the
                // controller protocol (e.g. ControllerHello rejected because the
                // bridge key lacks MANAGE_PARTICIPANTS) — never swallow them.
                warn!(command = %cr.command, message = %cr.message, "Rumble command failed");
                if cr.command == "ControllerHello" {
                    return true;
                }
            }
        }
        _ => {}
    }
    false
}

/// Handle a Rumble StateUpdate and forward to Mumble clients.
fn handle_state_update(
    su: proto::StateUpdate,
    bridge_state: &Arc<RwLock<BridgeState>>,
    client_senders: &HashMap<u32, ClientSender>,
    rumble_outbound_seq: &mut HashMap<u64, u64>,
) {
    match su.update {
        Some(proto::state_update::Update::UserJoined(uj)) => {
            if let Some(user) = uj.user {
                let rumble_id = user.user_id.as_ref().map(|id| id.value).unwrap_or(0);

                let mut state = write_bridge(bridge_state);
                if Some(rumble_id) == state.bridge_user_id {
                    return;
                }
                // Skip events for our own virtual users (already registered)
                if state.reverse_virtual_user_map.contains_key(&rumble_id) {
                    return;
                }
                // Also skip if this user matches a pending registration —
                // the UserJoined can arrive before ParticipantRegistered,
                // and we don't want to broadcast the virtual user as a
                // duplicate to Mumble clients who already have their own session.
                if state
                    .pending_registrations
                    .iter()
                    .any(|(name, _)| name == &user.username)
                {
                    return;
                }

                let session = state.users.get_or_insert(rumble_id);
                let channel_id = user
                    .current_room
                    .as_ref()
                    .and_then(rumble_protocol::uuid_from_room_id)
                    .map(|uuid| state.channels.get_or_insert(uuid))
                    .unwrap_or(0);

                if let Some(domain_user) = rumble_protocol::User::from_proto(user.clone()) {
                    state.rumble_users.push(domain_user);
                }

                let user_state = mumble::UserState {
                    session: Some(session),
                    name: Some(user.username.clone()),
                    channel_id: Some(channel_id),
                    self_mute: Some(user.is_muted),
                    self_deaf: Some(user.is_deafened),
                    ..Default::default()
                };
                drop(state);
                broadcast_to_all_mumble(client_senders, MessageType::UserState, &user_state);
                info!(rumble_id, session, "Rumble user joined -> Mumble UserState");
            }
        }

        Some(proto::state_update::Update::UserLeft(ul)) => {
            let rumble_id = ul.user_id.as_ref().map(|id| id.value).unwrap_or(0);

            let mut state = write_bridge(bridge_state);
            // Skip events for our own virtual users
            if state.reverse_virtual_user_map.contains_key(&rumble_id) {
                return;
            }
            let session = state.users.get_mumble_session(rumble_id);
            state.users.remove_by_rumble_id(rumble_id);
            state.rumble_users.retain(|u| u.user_id != rumble_id);

            // Clean up outbound sequence counter for this user
            rumble_outbound_seq.remove(&rumble_id);

            if let Some(session) = session {
                let remove = mumble::UserRemove {
                    session,
                    actor: None,
                    reason: Some("Left".to_string()),
                    ban: None,
                    ban_certificate: None,
                    ban_ip: None,
                };
                drop(state);
                broadcast_to_all_mumble(client_senders, MessageType::UserRemove, &remove);
                info!(rumble_id, session, "Rumble user left -> Mumble UserRemove");
            }
        }

        Some(proto::state_update::Update::UserMoved(um)) => {
            let rumble_id = um.user_id.as_ref().map(|id| id.value).unwrap_or(0);
            let mut state = write_bridge(bridge_state);
            // Skip events for our own virtual users
            if state.reverse_virtual_user_map.contains_key(&rumble_id) {
                return;
            }
            // Keep the cached roster current so late-joining Mumble clients
            // (build_user_states) see the user's actual room.
            if let Some(user) = state.rumble_users.iter_mut().find(|u| u.user_id == rumble_id) {
                user.current_room = um
                    .to_room_id
                    .as_ref()
                    .and_then(rumble_protocol::uuid_from_room_id)
                    .unwrap_or(rumble_protocol::ROOT_ROOM_UUID);
            }
            let session = state.users.get_mumble_session(rumble_id);
            let channel_id = um
                .to_room_id
                .as_ref()
                .and_then(rumble_protocol::uuid_from_room_id)
                .map(|uuid| state.channels.get_or_insert(uuid));

            if let (Some(session), Some(channel_id)) = (session, channel_id) {
                let user_state = mumble::UserState {
                    session: Some(session),
                    channel_id: Some(channel_id),
                    ..Default::default()
                };
                drop(state);
                broadcast_to_all_mumble(client_senders, MessageType::UserState, &user_state);
            }
        }

        Some(proto::state_update::Update::UserStatusChanged(usc)) => {
            let rumble_id = usc.user_id.as_ref().map(|id| id.value).unwrap_or(0);
            let mut state = write_bridge(bridge_state);
            // Skip events for our own virtual users
            if state.reverse_virtual_user_map.contains_key(&rumble_id) {
                return;
            }
            // Keep the cached roster current so late-joining Mumble clients
            // (build_user_states) see the user's actual mute/deaf state.
            if let Some(user) = state.rumble_users.iter_mut().find(|u| u.user_id == rumble_id) {
                user.is_muted = usc.is_muted;
                user.is_deafened = usc.is_deafened;
            }
            let session = state.users.get_mumble_session(rumble_id);

            if let Some(session) = session {
                let user_state = mumble::UserState {
                    session: Some(session),
                    self_mute: Some(usc.is_muted),
                    self_deaf: Some(usc.is_deafened),
                    ..Default::default()
                };
                drop(state);
                broadcast_to_all_mumble(client_senders, MessageType::UserState, &user_state);
            }
        }

        Some(proto::state_update::Update::RoomCreated(rc)) => {
            if let Some(room) = rc.room {
                let mut state = write_bridge(bridge_state);
                let uuid = room.id.as_ref().and_then(rumble_protocol::uuid_from_room_id);
                if let Some(uuid) = uuid {
                    let channel_id = state.channels.get_or_insert(uuid);
                    let parent = room
                        .parent_id
                        .as_ref()
                        .and_then(rumble_protocol::uuid_from_room_id)
                        .map(|p| state.channels.get_or_insert(p))
                        .unwrap_or(0);

                    if let Some(domain_room) = rumble_protocol::Room::from_proto(room.clone()) {
                        state.rumble_rooms.push(domain_room);
                    }

                    let channel_state = mumble::ChannelState {
                        channel_id: Some(channel_id),
                        parent: Some(parent),
                        name: Some(room.name.clone()),
                        description: room.description.clone(),
                        ..Default::default()
                    };
                    drop(state);
                    broadcast_to_all_mumble(client_senders, MessageType::ChannelState, &channel_state);
                    info!(channel_id, "Rumble room created -> Mumble ChannelState");
                }
            }
        }

        Some(proto::state_update::Update::RoomDeleted(rd)) => {
            let uuid = rd.room_id.as_ref().and_then(rumble_protocol::uuid_from_room_id);
            if let Some(uuid) = uuid {
                let mut state = write_bridge(bridge_state);
                let channel_id = state.channels.get_mumble_id(&uuid);
                state.channels.remove_by_uuid(&uuid);
                state.rumble_rooms.retain(|r| r.id != uuid);

                if let Some(channel_id) = channel_id {
                    let remove = mumble::ChannelRemove { channel_id };
                    drop(state);
                    broadcast_to_all_mumble(client_senders, MessageType::ChannelRemove, &remove);
                    info!(channel_id, "Rumble room deleted -> Mumble ChannelRemove");
                }
            }
        }

        Some(proto::state_update::Update::RoomRenamed(rr)) => {
            let uuid = rr.room_id.as_ref().and_then(rumble_protocol::uuid_from_room_id);
            if let Some(uuid) = uuid {
                let state = read_bridge(bridge_state);
                let channel_id = state.channels.get_mumble_id(&uuid);
                if let Some(channel_id) = channel_id {
                    let channel_state = mumble::ChannelState {
                        channel_id: Some(channel_id),
                        name: Some(rr.new_name.clone()),
                        ..Default::default()
                    };
                    drop(state);
                    broadcast_to_all_mumble(client_senders, MessageType::ChannelState, &channel_state);
                }
            }
        }

        Some(proto::state_update::Update::RoomMoved(rm)) => {
            let uuid = rm.room_id.as_ref().and_then(rumble_protocol::uuid_from_room_id);
            let new_parent_uuid = rm.new_parent_id.as_ref().and_then(rumble_protocol::uuid_from_room_id);
            if let (Some(uuid), Some(parent_uuid)) = (uuid, new_parent_uuid) {
                let state = read_bridge(bridge_state);
                let channel_id = state.channels.get_mumble_id(&uuid);
                let parent_id = state.channels.get_mumble_id(&parent_uuid);
                if let (Some(channel_id), Some(parent_id)) = (channel_id, parent_id) {
                    let channel_state = mumble::ChannelState {
                        channel_id: Some(channel_id),
                        parent: Some(parent_id),
                        ..Default::default()
                    };
                    drop(state);
                    broadcast_to_all_mumble(client_senders, MessageType::ChannelState, &channel_state);
                }
            }
        }

        Some(proto::state_update::Update::RoomDescriptionChanged(rdc)) => {
            let uuid = rdc.room_id.as_ref().and_then(rumble_protocol::uuid_from_room_id);
            if let Some(uuid) = uuid {
                // Update cached room description
                {
                    let mut state = write_bridge(bridge_state);
                    if let Some(room) = state.rumble_rooms.iter_mut().find(|r| r.id == uuid) {
                        room.description = if rdc.description.is_empty() {
                            None
                        } else {
                            Some(rdc.description.clone())
                        };
                    }
                }

                let state = read_bridge(bridge_state);
                let channel_id = state.channels.get_mumble_id(&uuid);
                if let Some(channel_id) = channel_id {
                    let description = if rdc.description.is_empty() {
                        None
                    } else {
                        Some(rdc.description.clone())
                    };
                    let channel_state = mumble::ChannelState {
                        channel_id: Some(channel_id),
                        description,
                        ..Default::default()
                    };
                    drop(state);
                    broadcast_to_all_mumble(client_senders, MessageType::ChannelState, &channel_state);
                }
            }
        }

        // ACL state updates - not relevant to bridge
        Some(proto::state_update::Update::GroupChanged(_)) => {}
        Some(proto::state_update::Update::UserGroupChanged(_)) => {}
        Some(proto::state_update::Update::RoomAclChanged(_)) => {}

        None => {}
    }
}

/// Handle a Rumble voice datagram and forward to Mumble clients in the matching channel.
fn handle_rumble_voice(
    datagram: proto::VoiceDatagram,
    bridge_state: &Arc<RwLock<BridgeState>>,
    client_senders: &HashMap<u32, ClientSender>,
    outbound_seq: &mut HashMap<u64, u64>,
) {
    if datagram.opus_data.is_empty() && !datagram.end_of_stream {
        return;
    }

    let sender_id = match datagram.sender_id {
        Some(id) => id,
        None => return,
    };

    // Resolve the sender's Mumble session and echo-exclusion in a single lock.
    // Virtual users aren't in UserMap, so we get their session from reverse_virtual_user_map.
    // For virtual users we also set exclude_session to prevent echoing voice back to the sender.
    let (session, exclude_session, target_channel) = {
        let state = read_bridge(bridge_state);

        let vu_session = state.reverse_virtual_user_map.get(&sender_id).copied();
        let session = vu_session.or_else(|| state.users.get_mumble_session(sender_id));
        let exclude_session = vu_session;

        let target_channel = datagram
            .room_id
            .as_ref()
            .and_then(|bytes| uuid::Uuid::from_slice(bytes).ok())
            .and_then(|uuid| state.channels.get_mumble_id(&uuid));

        (session, exclude_session, target_channel)
    };

    let session = match session {
        Some(s) => s,
        None => return,
    };

    // Increment per-sender outbound sequence. Mumble sequence numbers count
    // 10 ms frames (the client's jitter buffer timestamps packets at
    // sequence * 10 ms), and each relayed packet carries one 20 ms Opus
    // frame, so advance by 2 per packet.
    let seq = outbound_seq.entry(sender_id).or_insert(0);
    *seq += 2;
    let current_seq = *seq;

    let voice_data =
        mumble_voice::encode_voice_packet(session, current_seq, &datagram.opus_data, datagram.end_of_stream);

    // Deafen is server-enforced in Mumble: clients do not gate playback on
    // their own self-deaf state, the server simply stops sending them audio.
    if let Some(target_channel) = target_channel {
        // Only relay to Mumble clients in the matching channel, skipping the
        // original sender's Mumble session to prevent echo
        let state = read_bridge(bridge_state);
        for (&client_session, sender) in client_senders {
            if exclude_session == Some(client_session) {
                continue;
            }
            let client = state.mumble_clients.get(&client_session);
            if client.is_some_and(|c| !c.is_deafened && c.channel_id == target_channel) {
                let _ = sender.tx.send(MumbleOutbound::Voice(voice_data.clone()));
            }
        }
    } else {
        // No room_id on the datagram — fall back to broadcasting to all clients,
        // skipping the original sender's Mumble session to prevent echo
        let state = read_bridge(bridge_state);
        for (&client_session, sender) in client_senders {
            if exclude_session == Some(client_session) {
                continue;
            }
            if state.mumble_clients.get(&client_session).is_some_and(|c| c.is_deafened) {
                continue;
            }
            let _ = sender.tx.send(MumbleOutbound::Voice(voice_data.clone()));
        }
    }
}

/// Send a protobuf message to a single Mumble client by session ID.
fn send_to_mumble_session(
    senders: &HashMap<u32, ClientSender>,
    session: u32,
    msg_type: MessageType,
    msg: &impl Message,
) {
    if let Some(sender) = senders.get(&session) {
        let payload = msg.encode_to_vec();
        let _ = sender.tx.send(MumbleOutbound::Protobuf {
            msg_type: msg_type as u16,
            payload,
        });
    }
}

/// Broadcast a protobuf message to all connected Mumble clients.
fn broadcast_to_all_mumble(senders: &HashMap<u32, ClientSender>, msg_type: MessageType, msg: &impl Message) {
    let payload = msg.encode_to_vec();
    for sender in senders.values() {
        let _ = sender.tx.send(MumbleOutbound::Protobuf {
            msg_type: msg_type as u16,
            payload: payload.clone(),
        });
    }
}

/// Broadcast a protobuf message to all Mumble clients except the specified session.
fn broadcast_to_mumble_except(
    senders: &HashMap<u32, ClientSender>,
    exclude_session: u32,
    msg_type: MessageType,
    msg: &impl Message,
) {
    let payload = msg.encode_to_vec();
    for (&session, sender) in senders {
        if session == exclude_session {
            continue;
        }
        let _ = sender.tx.send(MumbleOutbound::Protobuf {
            msg_type: msg_type as u16,
            payload: payload.clone(),
        });
    }
}

/// Resolve the Mumble channel of a `ChatBroadcast` sender.
///
/// Checks the bridge's own virtual users first (the sender is a Mumble client
/// on this bridge), then the cached Rumble roster (`current_room` mapped
/// through the channel map). `sender_id` 0 means "unset" (older servers); in
/// that case — or when the id is in neither cache — a username match is
/// attempted. Returns `None` when the sender's room cannot be resolved at all;
/// the caller falls back to broadcast-to-all (over-delivering beats dropping).
pub(crate) fn resolve_chat_sender_channel(state: &BridgeState, sender_id: u64, sender_name: &str) -> Option<u32> {
    if sender_id != 0 {
        if let Some(session) = state.reverse_virtual_user_map.get(&sender_id)
            && let Some(client) = state.mumble_clients.get(session)
        {
            return Some(client.channel_id);
        }
        if let Some(channel) = state
            .rumble_users
            .iter()
            .find(|u| u.user_id == sender_id)
            .and_then(|u| roster_user_channel(state, u))
        {
            return Some(channel);
        }
    }
    // Username fallback: sender_id unset (older server) or unknown.
    if let Some(client) = state.mumble_clients.values().find(|c| c.username == sender_name) {
        return Some(client.channel_id);
    }
    state
        .rumble_users
        .iter()
        .find(|u| u.username == sender_name)
        .and_then(|u| roster_user_channel(state, u))
}

/// Map a cached roster user's `current_room` to its Mumble channel.
fn roster_user_channel(state: &BridgeState, user: &rumble_protocol::User) -> Option<u32> {
    let uuid = user.current_room;
    state
        .channels
        .get_mumble_id(&uuid)
        // Channel 0 is always Root, even before the map has seen the root room.
        .or((uuid == rumble_protocol::ROOT_ROOM_UUID).then_some(0))
}

/// Collect the Mumble channel IDs of `root_channel` plus all of its
/// descendants, walking the cached Rumble room tree's parent links through the
/// channel map. Rooms without a `parent_id` hang directly under Root. The
/// visited set guards against malformed parent-link cycles, so the walk always
/// terminates.
pub(crate) fn collect_subtree_channels(
    rooms: &[rumble_protocol::Room],
    channels: &ChannelMap,
    root_channel: u32,
) -> HashSet<u32> {
    let mut result = HashSet::from([root_channel]);

    let root_uuid = match channels
        .get_rumble_uuid(root_channel)
        // Channel 0 is always Root, even before the map has seen the root room.
        .or((root_channel == 0).then_some(rumble_protocol::ROOT_ROOM_UUID))
    {
        Some(uuid) => uuid,
        None => return result,
    };

    // Parent UUID -> child room UUIDs. The Root room itself is skipped to
    // avoid a self-edge (its parent_id is unset, like root-level rooms').
    let mut children: HashMap<uuid::Uuid, Vec<uuid::Uuid>> = HashMap::new();
    for room in rooms {
        if room.id == rumble_protocol::ROOT_ROOM_UUID {
            continue;
        }
        children.entry(room.parent).or_default().push(room.id);
    }

    let mut visited = HashSet::from([root_uuid]);
    let mut queue = VecDeque::from([root_uuid]);
    while let Some(current) = queue.pop_front() {
        if let Some(kids) = children.get(&current) {
            for &kid in kids {
                if visited.insert(kid) {
                    queue.push_back(kid);
                    if let Some(ch) = channels.get_mumble_id(&kid) {
                        result.insert(ch);
                    }
                }
            }
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::MumbleClient;
    use uuid::Uuid;

    fn room(id: Uuid, parent: Option<Uuid>) -> rumble_protocol::Room {
        rumble_protocol::Room {
            id,
            name: String::new(),
            parent: parent.unwrap_or(rumble_protocol::ROOT_ROOM_UUID),
            description: None,
            inherit_acl: true,
            acls: Vec::new(),
            effective_permissions: 0,
        }
    }

    fn roster_user(user_id: u64, username: &str, current_room: Uuid) -> rumble_protocol::User {
        rumble_protocol::User {
            user_id,
            username: username.to_string(),
            current_room,
            is_muted: false,
            is_deafened: false,
            server_muted: false,
            is_elevated: false,
            groups: Vec::new(),
            label: None,
            public_key: None,
        }
    }

    fn mumble_client(session: u32, username: &str, channel_id: u32) -> MumbleClient {
        MumbleClient {
            session,
            username: username.to_string(),
            channel_id,
            is_muted: false,
            is_deafened: false,
        }
    }

    /// Root(0) <- a, Root(0) <- c, a <- b. `a` encodes its root parent
    /// explicitly while `c` uses the unset-parent form; both mean "directly
    /// under Root" and must be treated identically.
    fn sample_tree() -> (Vec<rumble_protocol::Room>, ChannelMap, [u32; 3]) {
        let root = rumble_protocol::ROOT_ROOM_UUID;
        let a = Uuid::from_u128(0xA);
        let b = Uuid::from_u128(0xB);
        let c = Uuid::from_u128(0xC);
        let mut channels = ChannelMap::new();
        channels.get_or_insert(root);
        let ch_a = channels.get_or_insert(a);
        let ch_b = channels.get_or_insert(b);
        let ch_c = channels.get_or_insert(c);
        let rooms = vec![room(root, None), room(a, Some(root)), room(b, Some(a)), room(c, None)];
        (rooms, channels, [ch_a, ch_b, ch_c])
    }

    #[test]
    fn subtree_of_leaf_is_just_the_room() {
        let (rooms, channels, [_, ch_b, _]) = sample_tree();
        assert_eq!(collect_subtree_channels(&rooms, &channels, ch_b), HashSet::from([ch_b]));
    }

    #[test]
    fn subtree_includes_nested_descendants() {
        let (rooms, channels, [ch_a, ch_b, _]) = sample_tree();
        assert_eq!(
            collect_subtree_channels(&rooms, &channels, ch_a),
            HashSet::from([ch_a, ch_b])
        );
    }

    #[test]
    fn subtree_from_root_channel_covers_everything() {
        let (rooms, channels, [ch_a, ch_b, ch_c]) = sample_tree();
        assert_eq!(
            collect_subtree_channels(&rooms, &channels, 0),
            HashSet::from([0, ch_a, ch_b, ch_c])
        );
    }

    #[test]
    fn subtree_of_unmapped_channel_is_just_the_channel() {
        let (rooms, channels, _) = sample_tree();
        assert_eq!(collect_subtree_channels(&rooms, &channels, 99), HashSet::from([99]));
    }

    #[test]
    fn subtree_terminates_on_parent_cycle() {
        let x = Uuid::from_u128(1);
        let y = Uuid::from_u128(2);
        let mut channels = ChannelMap::new();
        let ch_x = channels.get_or_insert(x);
        let ch_y = channels.get_or_insert(y);
        // Malformed state: x and y are each other's parent.
        let rooms = vec![room(x, Some(y)), room(y, Some(x))];
        assert_eq!(
            collect_subtree_channels(&rooms, &channels, ch_x),
            HashSet::from([ch_x, ch_y])
        );
    }

    #[test]
    fn resolve_virtual_user_by_sender_id() {
        let mut state = BridgeState::new();
        state.reverse_virtual_user_map.insert(42, 1000);
        state.mumble_clients.insert(1000, mumble_client(1000, "alice", 5));
        assert_eq!(resolve_chat_sender_channel(&state, 42, "alice"), Some(5));
    }

    #[test]
    fn resolve_roster_user_by_sender_id() {
        let mut state = BridgeState::new();
        let room_uuid = Uuid::from_u128(7);
        let ch = state.channels.get_or_insert(room_uuid);
        state.rumble_users.push(roster_user(9, "bob", room_uuid));
        assert_eq!(resolve_chat_sender_channel(&state, 9, "bob"), Some(ch));
    }

    #[test]
    fn resolve_roster_user_in_root_room_without_channel_mapping() {
        // The roster user sits in Root, but the channel map has never seen the
        // root room — channel 0 must still resolve.
        let mut state = BridgeState::new();
        state
            .rumble_users
            .push(roster_user(9, "bob", rumble_protocol::ROOT_ROOM_UUID));
        assert_eq!(resolve_chat_sender_channel(&state, 9, "bob"), Some(0));
    }

    #[test]
    fn resolve_falls_back_to_username_when_sender_id_unset() {
        let mut state = BridgeState::new();
        let room_uuid = Uuid::from_u128(7);
        let ch = state.channels.get_or_insert(room_uuid);
        state.rumble_users.push(roster_user(9, "bob", room_uuid));
        state.mumble_clients.insert(1000, mumble_client(1000, "alice", 3));
        // Older server: sender_id == 0, only the username identifies the sender.
        assert_eq!(resolve_chat_sender_channel(&state, 0, "bob"), Some(ch));
        assert_eq!(resolve_chat_sender_channel(&state, 0, "alice"), Some(3));
    }

    #[test]
    fn resolve_unknown_sender_is_none() {
        // Unresolvable sender (e.g. a hidden author in no cache): callers fall
        // back to broadcast-to-all, since over-delivering beats dropping.
        let state = BridgeState::new();
        assert_eq!(resolve_chat_sender_channel(&state, 0, "ghost"), None);
        assert_eq!(resolve_chat_sender_channel(&state, 1234, "ghost"), None);
    }
}
