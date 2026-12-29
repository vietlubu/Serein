//! Desktop host for the opt-in local agent control IPC socket (`serein-ctl`).
//! All `State` reads and send confirmations run inside `Desktop::logic()` so hidden
//! tray windows stay responsive within eframe's 100-250 ms logic interval.

use crate::{
	connection::{AgentLiveEvent, Connection},
	tray_window,
};
use agent_ipc::{
	AccountInfo, ChannelFilter, ChannelInfo, ChannelsParams, ChannelsResult,
	DEFAULT_CHANNELS_LIMIT, DEFAULT_INBOX_LIMIT, DEFAULT_MESSAGES_LIMIT, DEFAULT_SEND_TIMEOUT_MS,
	DEFAULT_WAIT_TIMEOUT_MS, Endpoint, ErrorCode, InboxEntry, InboxParams, InboxResult,
	MAX_RESPONSE_BYTES, MessageItem, MessageSource, MessagesParams, MessagesResult, Method,
	Request, Response, ResponseData, SendParams, SendResult, SendStatus, StatusResult, WaitEvent,
	WaitEventKind, WaitParams, WaitResult, parse_snowflake, read_frame, write_frame,
};
use client_core::{
	Command, Event, Reply, State,
	auth::{AuthState, Failure},
};
use discord_api::DiscordApi;
use eframe::egui;
use model::{Freshness, Id, Message};
use platform::local_control::{Listener, Stream};
use std::{
	collections::BTreeSet,
	sync::Arc,
	time::{Duration, Instant},
};
use tokio::{
	io::AsyncReadExt,
	runtime::Handle,
	sync::{Semaphore, broadcast, mpsc, oneshot, watch},
	task::JoinHandle,
};

const MAX_CLIENTS: usize = 8;
const REQUEST_QUEUE: usize = 16;
const REQUEST_READ_TIMEOUT: Duration = Duration::from_secs(5);
const POST_CONFIRM_SEND_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_IN_FLIGHT_SENDS: usize = 8;
const RESPONSE_BUDGET_SLACK: usize = 8 * 1024;
const PREVIEW_MAX_BYTES: usize = 200;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct SessionSnapshot {
	enabled: bool,
	generation: u64,
	account_id: Option<Id>,
	allowed_channels: Arc<BTreeSet<Id>>,
}

impl SessionSnapshot {
	fn allows(&self, generation: u64, account_id: Id, channel: Id) -> bool {
		self.enabled
			&& self.generation == generation
			&& self.account_id == Some(account_id)
			&& self.allowed_channels.contains(&channel)
	}
}

enum UiRequest {
	Status {
		reply: oneshot::Sender<Response>,
	},
	Channels {
		params: ChannelsParams,
		reply: oneshot::Sender<Response>,
	},
	Inbox {
		params: InboxParams,
		reply: oneshot::Sender<Response>,
	},
	Messages {
		params: MessagesParams,
		reply: oneshot::Sender<MessagesDispatch>,
	},
	Wait {
		params: WaitParams,
		reply: oneshot::Sender<WaitDispatch>,
	},
	Send {
		params: SendParams,
		reply: oneshot::Sender<Response>,
	},
}

enum MessagesDispatch {
	Immediate(Response),
	Fetch {
		account_id: Id,
		generation: u64,
		channel: Id,
		known_last_message: Option<Id>,
		api: Arc<DiscordApi>,
	},
}

enum WaitDispatch {
	Immediate(Response),
	Stream {
		account_id: Id,
		generation: u64,
		targets: BTreeSet<Id>,
		after: Option<Id>,
		mentions_only: bool,
		timeout: Duration,
		catch_up_passive: Vec<(Id, Id)>,
		api: Option<Arc<DiscordApi>>,
		events: broadcast::Receiver<AgentLiveEvent>,
	},
}

struct PendingConfirm {
	id: u64,
	generation: u64,
	account_id: Id,
	channel: Id,
	text: String,
	reply_to: Option<Id>,
	deadline: Instant,
	reply: oneshot::Sender<Response>,
}

struct InFlightSend {
	nonce: String,
	generation: u64,
	account_id: Id,
	channel: Id,
	throttled: bool,
	deadline: Instant,
	reply: oneshot::Sender<Response>,
}

struct AbortTask(JoinHandle<()>);
impl Drop for AbortTask {
	fn drop(&mut self) {
		self.0.abort();
	}
}

pub struct Controller {
	endpoint: Option<Endpoint>,
	endpoint_label: String,
	status_error: Option<String>,
	storage_error: Option<&'static str>,
	enabled: bool,
	listener: Option<AbortTask>,
	session_tx: watch::Sender<SessionSnapshot>,
	req_tx: mpsc::Sender<UiRequest>,
	req_rx: mpsc::Receiver<UiRequest>,
	next_prompt_id: u64,
	pending_confirm: Option<PendingConfirm>,
	in_flight_sends: Vec<InFlightSend>,
}

impl Controller {
	pub fn new(endpoint: Result<Endpoint, std::io::Error>) -> Self {
		let (endpoint, endpoint_label, status_error) = match endpoint {
			Ok(endpoint) => {
				let label = endpoint.display();
				(Some(endpoint), label, None)
			}
			Err(error) => (
				None,
				String::new(),
				Some(format!("Invalid socket: {error}")),
			),
		};
		let (session_tx, _) = watch::channel(SessionSnapshot::default());
		let (req_tx, req_rx) = mpsc::channel(REQUEST_QUEUE);
		Self {
			endpoint,
			endpoint_label,
			status_error,
			storage_error: None,
			enabled: false,
			listener: None,
			session_tx,
			req_tx,
			req_rx,
			next_prompt_id: 1,
			pending_confirm: None,
			in_flight_sends: Vec::new(),
		}
	}

	pub fn socket_label(&self) -> &str {
		&self.endpoint_label
	}

	pub fn set_storage_error(&mut self, error: Option<&'static str>) {
		self.storage_error = error;
	}

	fn stop_listener(&mut self, messaging: &mut ui::MessagingUi) {
		self.listener = None;
		if let Some(pending) = self.pending_confirm.take() {
			let _ = pending.reply.send(Response::err(
				ErrorCode::Disabled,
				"Local agent control was disabled",
			));
		}
		messaging.agent_send_prompt = None;
		messaging.agent_send_decision = None;
	}

	/// Resolve all pending and in-flight requests when the active Discord connection stops.
	pub fn on_connection_stopped(&mut self, messaging: &mut ui::MessagingUi) {
		self.storage_error = None;
		if let Some(pending) = self.pending_confirm.take() {
			let _ = pending.reply.send(Response::err(
				ErrorCode::NotConnected,
				"Connection to Discord stopped",
			));
		}
		messaging.agent_send_prompt = None;
		messaging.agent_send_decision = None;
		for send in self.in_flight_sends.drain(..) {
			let _ = send.reply.send(Response::ok(ResponseData::Send(SendResult {
				account_id: send.account_id.to_string(),
				channel_id: send.channel.to_string(),
				status: SendStatus::Unknown,
				message_id: None,
				detail: Some("Connection stopped before confirmation".into()),
				retry_safe: false,
			})));
		}
	}

	/// Observe live session events BEFORE `state.apply(event)` consumes them.
	pub fn observe_event(&mut self, state: &State, event: &Event) {
		if self.in_flight_sends.is_empty() {
			return;
		}
		let own_id = state.user.as_ref().map(|user| user.id);
		match event {
			Event::SendResult { nonce, result } => {
				if let Some(index) = self.in_flight_sends.iter().position(|s| s.nonce == *nonce) {
					let send = self.in_flight_sends.swap_remove(index);
					let (status, message_id, detail, retry_safe) = map_send_result(result);
					let _ = send.reply.send(Response::ok(ResponseData::Send(SendResult {
						account_id: send.account_id.to_string(),
						channel_id: send.channel.to_string(),
						status,
						message_id,
						detail,
						retry_safe,
					})));
				}
			}
			Event::Message(message) => {
				if let Some(nonce) = message.nonce.as_deref()
					&& own_id == Some(message.author.id)
					&& let Some(index) = self
						.in_flight_sends
						.iter()
						.position(|s| s.nonce == nonce && s.channel == message.channel)
				{
					let send = self.in_flight_sends.swap_remove(index);
					let _ = send.reply.send(Response::ok(ResponseData::Send(SendResult {
						account_id: send.account_id.to_string(),
						channel_id: send.channel.to_string(),
						status: SendStatus::Sent,
						message_id: Some(message.id.to_string()),
						detail: None,
						retry_safe: false,
					})));
				}
			}
			Event::SendThrottled { nonce } => {
				if let Some(send) = self.in_flight_sends.iter_mut().find(|s| s.nonce == *nonce) {
					send.throttled = true;
				}
			}
			Event::SendChallenge { nonce, .. } => {
				if let Some(index) = self.in_flight_sends.iter().position(|s| s.nonce == *nonce) {
					let send = self.in_flight_sends.swap_remove(index);
					let _ = send.reply.send(Response::ok(ResponseData::Send(SendResult {
						account_id: send.account_id.to_string(),
						channel_id: send.channel.to_string(),
						status: SendStatus::NeedsVerification,
						message_id: None,
						detail: Some("Verification challenge required in Serein".into()),
						retry_safe: false,
					})));
				}
			}
			_ => {}
		}
	}

	/// Drain IPC requests, update listener state, and advance send confirmations.
	/// Returns optional `Command::Send` to dispatch through the normal desktop pipeline.
	pub fn pump(
		&mut self,
		runtime: &Handle,
		ctx: &egui::Context,
		state: &mut State,
		messaging: &mut ui::MessagingUi,
		connection: Option<&Connection>,
		tray_window: &mut tray_window::State,
	) -> Vec<Command> {
		let mut outgoing = Vec::new();
		let allowed_set: BTreeSet<Id> = messaging
			.agent_control_preferences
			.allowed_channels
			.iter()
			.copied()
			.collect();
		let account_id = state.user.as_ref().map(|user| user.id);

		// Manage listener lifecycle on opt-in toggle changes.
		if messaging.agent_control_enabled != self.enabled {
			self.enabled = messaging.agent_control_enabled;
			if !self.enabled {
				self.stop_listener(messaging);
				self.status_error = None;
			} else if let Some(endpoint) = self.endpoint.clone() {
				match bind_and_spawn(
					runtime,
					endpoint,
					self.req_tx.clone(),
					self.session_tx.subscribe(),
					ctx.clone(),
				) {
					Ok(task) => {
						self.listener = Some(task);
						self.status_error = None;
					}
					Err(error) => {
						self.listener = None;
						self.status_error = Some(format!("Socket unavailable: {error}"));
					}
				}
			} else if self.status_error.is_none() {
				self.status_error = Some("Socket unavailable".into());
			}
		}

		messaging
			.agent_control_socket
			.clone_from(&self.endpoint_label);
		messaging.agent_control_status = self
			.status_error
			.clone()
			.or_else(|| self.storage_error.map(str::to_owned))
			.unwrap_or_default();

		// Publish updated session snapshot to background wait/messages tasks.
		let next_snapshot = SessionSnapshot {
			enabled: self.enabled && self.listener.is_some(),
			generation: state.generation,
			account_id,
			allowed_channels: Arc::new(allowed_set.clone()),
		};
		self.session_tx.send_if_modified(|current| {
			if current.enabled == next_snapshot.enabled
				&& current.generation == next_snapshot.generation
				&& current.account_id == next_snapshot.account_id
				&& *current.allowed_channels == *next_snapshot.allowed_channels
			{
				false
			} else {
				*current = next_snapshot;
				true
			}
		});

		// Advance pending confirmation modal.
		let now = Instant::now();
		if let Some(cmd) = self.step_pending_confirm(now, ctx, state, messaging, &allowed_set) {
			outgoing.push(cmd);
		}

		// Expire or invalidate in-flight sends.
		self.step_in_flight_sends(now, ctx, state);

		// Drain incoming IPC requests (bounded per frame).
		for _ in 0..REQUEST_QUEUE {
			let Ok(request) = self.req_rx.try_recv() else {
				break;
			};
			self.handle_ui_request(
				request,
				now,
				ctx,
				state,
				messaging,
				connection,
				tray_window,
				&allowed_set,
			);
		}

		outgoing
	}

	fn step_pending_confirm(
		&mut self,
		now: Instant,
		ctx: &egui::Context,
		state: &mut State,
		messaging: &mut ui::MessagingUi,
		allowed: &BTreeSet<Id>,
	) -> Option<Command> {
		let pending = self.pending_confirm.as_ref()?;
		let current_account = state.user.as_ref().map(|user| user.id);

		if pending.reply.is_closed() {
			self.pending_confirm = None;
			messaging.agent_send_prompt = None;
			messaging.agent_send_decision = None;
			return None;
		}
		if !self.enabled {
			let pending = self.pending_confirm.take()?;
			messaging.agent_send_prompt = None;
			messaging.agent_send_decision = None;
			let _ = pending.reply.send(Response::err(
				ErrorCode::Disabled,
				"Local agent control is off",
			));
			return None;
		}
		if pending.generation != state.generation || current_account != Some(pending.account_id) {
			let pending = self.pending_confirm.take()?;
			messaging.agent_send_prompt = None;
			messaging.agent_send_decision = None;
			let _ = pending.reply.send(Response::err(
				ErrorCode::AccountChanged,
				"Signed-in account changed",
			));
			return None;
		}
		if !allowed.contains(&pending.channel) {
			let pending = self.pending_confirm.take()?;
			messaging.agent_send_prompt = None;
			messaging.agent_send_decision = None;
			let _ = pending.reply.send(Response::err(
				ErrorCode::NotAllowed,
				"Conversation is no longer allowed for local tools",
			));
			return None;
		}
		if now >= pending.deadline {
			let pending = self.pending_confirm.take()?;
			messaging.agent_send_prompt = None;
			messaging.agent_send_decision = None;
			let _ = pending
				.reply
				.send(Response::ok(ResponseData::Send(SendResult {
					account_id: pending.account_id.to_string(),
					channel_id: pending.channel.to_string(),
					status: SendStatus::ConfirmationTimedOut,
					message_id: None,
					detail: Some("Confirmation timed out in Serein".into()),
					retry_safe: true,
				})));
			return None;
		}

		let can_send = state
			.validate_external_text_send(pending.channel, &pending.text)
			.is_ok();
		if let Some(prompt) = &mut messaging.agent_send_prompt
			&& prompt.id == pending.id
		{
			prompt.can_send = can_send;
		}

		let decision = messaging.agent_send_decision.take();
		if let Some(decision) = decision {
			match decision {
				ui::agent_control::AgentSendDecision::Cancel(id) if id == pending.id => {
					let pending = self.pending_confirm.take()?;
					messaging.agent_send_prompt = None;
					let _ = pending
						.reply
						.send(Response::ok(ResponseData::Send(SendResult {
							account_id: pending.account_id.to_string(),
							channel_id: pending.channel.to_string(),
							status: SendStatus::RejectedByUser,
							message_id: None,
							detail: Some("Cancelled in Serein".into()),
							retry_safe: true,
						})));
					return None;
				}
				ui::agent_control::AgentSendDecision::Confirm(id) if id == pending.id => {
					let pending = self.pending_confirm.take()?;
					messaging.agent_send_prompt = None;
					if let Err(reason) =
						state.validate_external_text_send(pending.channel, &pending.text)
					{
						let _ = pending
							.reply
							.send(Response::ok(ResponseData::Send(SendResult {
								account_id: pending.account_id.to_string(),
								channel_id: pending.channel.to_string(),
								status: SendStatus::Failed,
								message_id: None,
								detail: Some(reason.into()),
								retry_safe: true,
							})));
						return None;
					}
					let reply_ref = pending.reply_to.map(Reply::to);
					match state.prepare_confirmed_text_send(
						pending.channel,
						&pending.text,
						reply_ref,
					) {
						Some(command) => {
							if let Command::Send { ref nonce, .. } = command {
								self.in_flight_sends.push(InFlightSend {
									nonce: nonce.clone(),
									generation: pending.generation,
									account_id: pending.account_id,
									channel: pending.channel,
									throttled: false,
									deadline: now + POST_CONFIRM_SEND_TIMEOUT,
									reply: pending.reply,
								});
							}
							return Some(command);
						}
						None => {
							let _ =
								pending
									.reply
									.send(Response::ok(ResponseData::Send(SendResult {
										account_id: pending.account_id.to_string(),
										channel_id: pending.channel.to_string(),
										status: SendStatus::Failed,
										message_id: None,
										detail: Some("Send could not be queued".into()),
										retry_safe: true,
									})));
							return None;
						}
					}
				}
				_ => {}
			}
		}

		ctx.request_repaint_after(
			pending
				.deadline
				.saturating_duration_since(now)
				.min(Duration::from_secs(1)),
		);
		None
	}

	fn step_in_flight_sends(&mut self, now: Instant, ctx: &egui::Context, state: &State) {
		let current_account = state.user.as_ref().map(|user| user.id);
		let mut index = 0;
		while index < self.in_flight_sends.len() {
			let send = &self.in_flight_sends[index];
			let expired = now >= send.deadline;
			let account_changed =
				send.generation != state.generation || current_account != Some(send.account_id);
			if expired || account_changed {
				let send = self.in_flight_sends.swap_remove(index);
				let status = if expired && send.throttled {
					SendStatus::Throttled
				} else {
					SendStatus::Unknown
				};
				let detail = if expired && send.throttled {
					"Discord rate-limited the send; outcome is unconfirmed"
				} else if account_changed {
					"Signed-in account changed before send confirmation"
				} else {
					"Timed out waiting for Discord send confirmation"
				};
				let _ = send.reply.send(Response::ok(ResponseData::Send(SendResult {
					account_id: send.account_id.to_string(),
					channel_id: send.channel.to_string(),
					status,
					message_id: None,
					detail: Some(detail.into()),
					retry_safe: false,
				})));
			} else {
				index += 1;
			}
		}
		if !self.in_flight_sends.is_empty() {
			ctx.request_repaint_after(Duration::from_millis(500));
		}
	}

	#[allow(clippy::too_many_arguments)]
	fn handle_ui_request(
		&mut self,
		request: UiRequest,
		now: Instant,
		ctx: &egui::Context,
		state: &State,
		messaging: &mut ui::MessagingUi,
		connection: Option<&Connection>,
		tray_window: &mut tray_window::State,
		allowed: &BTreeSet<Id>,
	) {
		match request {
			UiRequest::Status { reply } => {
				let connected = state.gateway_connected || state.demo;
				let authenticated = state.auth == AuthState::Authenticated;
				let account = state.user.as_ref().map(|user| AccountInfo {
					id: user.id.to_string(),
					name: user.name.clone(),
				});
				let allowed_count = if authenticated { allowed.len() } else { 0 };
				let _ = reply.send(Response::ok(ResponseData::Status(StatusResult {
					protocol_version: agent_ipc::PROTOCOL_VERSION,
					connected,
					authenticated,
					demo: state.demo,
					account,
					allowed_channel_count: allowed_count,
					socket: self.endpoint_label.clone(),
					pending_send_confirmation: self.pending_confirm.is_some(),
				})));
			}
			UiRequest::Channels { params, reply } => {
				let _ = reply.send(handle_channels(state, allowed, &params));
			}
			UiRequest::Inbox { params, reply } => {
				let _ = reply.send(handle_inbox(state, allowed, &params));
			}
			UiRequest::Messages { params, reply } => {
				let _ = reply.send(handle_messages(state, allowed, connection, &params));
			}
			UiRequest::Wait { params, reply } => {
				let _ = reply.send(handle_wait(state, allowed, connection, &params));
			}
			UiRequest::Send { params, reply } => {
				if state.auth != AuthState::Authenticated {
					let _ = reply.send(Response::err(
						ErrorCode::NotAuthenticated,
						"Sign in to Serein first",
					));
					return;
				}
				if connection.is_none() && !state.demo {
					let _ = reply.send(Response::err(
						ErrorCode::NotConnected,
						"Serein is not connected to Discord",
					));
					return;
				}
				let Some(channel_id) = parse_snowflake(&params.channel) else {
					let _ = reply.send(Response::err(
						ErrorCode::InvalidRequest,
						"Invalid channel ID",
					));
					return;
				};
				if !allowed.contains(&channel_id) || !state.can_view(channel_id) {
					let _ = reply.send(Response::err(
						ErrorCode::NotAllowed,
						"Conversation is not allowed for local tools",
					));
					return;
				}
				let reply_to = match params.reply_to.as_deref() {
					Some(raw) => match parse_snowflake(raw) {
						Some(id) => Some(id),
						None => {
							let _ = reply.send(Response::err(
								ErrorCode::InvalidRequest,
								"Invalid reply_to message ID",
							));
							return;
						}
					},
					None => None,
				};
				if self.pending_confirm.is_some()
					|| self.in_flight_sends.len() >= MAX_IN_FLIGHT_SENDS
				{
					let _ = reply.send(Response::err(
						ErrorCode::Busy,
						"Another local send request is awaiting confirmation or completion",
					));
					return;
				}
				if let Err(reason) = state.validate_external_text_send(channel_id, &params.text) {
					let _ = reply.send(Response::err(ErrorCode::Forbidden, reason));
					return;
				}
				let Some(account_id) = state.user.as_ref().map(|user| user.id) else {
					let _ = reply.send(Response::err(
						ErrorCode::NotAuthenticated,
						"Sign in to Serein first",
					));
					return;
				};
				let destination_label = state.channel(channel_id).map_or_else(
					|| channel_id.to_string(),
					|c| ui::agent_control::channel_label(state, c),
				);
				let prompt_id = self.next_prompt_id;
				self.next_prompt_id = self.next_prompt_id.wrapping_add(1).max(1);
				let timeout =
					Duration::from_millis(params.timeout_ms.unwrap_or(DEFAULT_SEND_TIMEOUT_MS));
				messaging.agent_send_prompt = Some(ui::agent_control::AgentSendPrompt {
					id: prompt_id,
					generation: state.generation,
					account: account_id,
					channel: channel_id,
					destination_label,
					text: params.text.clone(),
					reply_to,
					can_send: true,
				});
				messaging.agent_send_decision = None;
				self.pending_confirm = Some(PendingConfirm {
					id: prompt_id,
					generation: state.generation,
					account_id,
					channel: channel_id,
					text: params.text,
					reply_to,
					deadline: now + timeout,
					reply,
				});
				if tray_window.hidden {
					tray_window.restore(ctx);
				}
				ctx.request_repaint();
			}
		}
	}
}

fn map_send_result(
	result: &Result<Message, Failure>,
) -> (SendStatus, Option<String>, Option<String>, bool) {
	match result {
		Ok(message) => (SendStatus::Sent, Some(message.id.to_string()), None, false),
		Err(Failure::RateLimited) => (
			SendStatus::Throttled,
			None,
			Some(Failure::RateLimited.label().into()),
			false,
		),
		Err(Failure::Ambiguous) => (
			SendStatus::Unknown,
			None,
			Some(Failure::Ambiguous.label().into()),
			false,
		),
		Err(failure) => (
			SendStatus::Failed,
			None,
			Some(failure.label().into()),
			matches!(failure, Failure::Forbidden | Failure::Capacity),
		),
	}
}

fn guild_name_of(state: &State, guild: Option<Id>) -> Option<String> {
	let guild_id = guild?;
	state
		.guilds
		.iter()
		.find(|g| g.id == guild_id)
		.map(|g| g.name.clone())
}

fn handle_channels(state: &State, allowed: &BTreeSet<Id>, params: &ChannelsParams) -> Response {
	if state.auth != AuthState::Authenticated {
		return Response::err(ErrorCode::NotAuthenticated, "Sign in to Serein first");
	}
	let Some(account_id) = state.user.as_ref().map(|u| u.id) else {
		return Response::err(ErrorCode::NotAuthenticated, "Sign in to Serein first");
	};
	let limit = params.limit.unwrap_or(DEFAULT_CHANNELS_LIMIT) as usize;
	let filter_kind = params.kind.unwrap_or(ChannelFilter::All);
	let query = params
		.query
		.as_deref()
		.map(|q| q.trim().to_lowercase())
		.unwrap_or_default();

	let mut channels = Vec::new();
	let mut truncated = false;
	for channel in &state.channels {
		if !allowed.contains(&channel.id) || !channel.supports_text() || !state.can_view(channel.id)
		{
			continue;
		}
		let is_dm = channel.guild.is_none();
		match filter_kind {
			ChannelFilter::All => {}
			ChannelFilter::Dm => {
				if !is_dm {
					continue;
				}
			}
			ChannelFilter::Guild => {
				if is_dm {
					continue;
				}
			}
		}
		let display_name = ui::agent_control::channel_label(state, channel);
		if !query.is_empty()
			&& !display_name.to_lowercase().contains(&query)
			&& !channel.name.to_lowercase().contains(&query)
			&& !channel.id.to_string().contains(&query)
		{
			continue;
		}
		if channels.len() >= limit {
			truncated = true;
			break;
		}
		channels.push(ChannelInfo {
			id: channel.id.to_string(),
			guild_id: channel.guild.map(|id| id.to_string()),
			guild_name: guild_name_of(state, channel.guild),
			name: display_name,
			kind: channel.kind,
			is_dm,
			last_message_id: channel.last_message.map(|id| id.to_string()),
			can_read_history: state.can_read_history(channel.id),
			can_send: state.can_send_to(channel.id),
		});
	}
	Response::ok(ResponseData::Channels(ChannelsResult {
		account_id: account_id.to_string(),
		channels,
		truncated,
	}))
}

fn handle_inbox(state: &State, allowed: &BTreeSet<Id>, params: &InboxParams) -> Response {
	if state.auth != AuthState::Authenticated {
		return Response::err(ErrorCode::NotAuthenticated, "Sign in to Serein first");
	}
	let Some(account_id) = state.user.as_ref().map(|u| u.id) else {
		return Response::err(ErrorCode::NotAuthenticated, "Sign in to Serein first");
	};
	let limit = params.limit.unwrap_or(DEFAULT_INBOX_LIMIT) as usize;
	let mut rows: Vec<(Id, Id)> = state
		.channels
		.iter()
		.filter(|channel| {
			allowed.contains(&channel.id)
				&& state.can_read_history(channel.id)
				&& state.inbox_unread(channel.id)
		})
		.map(|channel| (state.channel_activity(channel), channel.id))
		.collect();
	rows.sort_unstable_by_key(|&row| std::cmp::Reverse(row));
	rows.truncate(limit);

	let mut cursor: Option<Id> = None;
	let mut items = Vec::with_capacity(rows.len());
	for (_, channel_id) in rows {
		let Some(channel) = state.channel(channel_id) else {
			continue;
		};
		if let Some(last) = channel.last_message {
			cursor = Some(cursor.map_or(last, |cur| cur.max(last)));
		}
		let preview = state
			.latest_notification_preview(channel_id)
			.map(|text| agent_ipc::truncate_utf8(text, PREVIEW_MAX_BYTES).0);
		items.push(InboxEntry {
			channel_id: channel_id.to_string(),
			guild_id: channel.guild.map(|id| id.to_string()),
			guild_name: guild_name_of(state, channel.guild),
			name: ui::agent_control::channel_label(state, channel),
			is_dm: channel.guild.is_none(),
			unread_count: state.unread_count(channel_id),
			mention_count: state.mention_count(channel_id),
			last_message_id: channel.last_message.map(|id| id.to_string()),
			read_marker_id: state
				.read_marker(channel_id)
				.flatten()
				.map(|id| id.to_string()),
			preview,
		});
	}
	Response::ok(ResponseData::Inbox(InboxResult {
		account_id: account_id.to_string(),
		items,
		cursor: cursor.map(|id| id.to_string()),
	}))
}

fn handle_messages(
	state: &State,
	allowed: &BTreeSet<Id>,
	connection: Option<&Connection>,
	params: &MessagesParams,
) -> MessagesDispatch {
	if state.auth != AuthState::Authenticated {
		return MessagesDispatch::Immediate(Response::err(
			ErrorCode::NotAuthenticated,
			"Sign in to Serein first",
		));
	}
	let Some(account_id) = state.user.as_ref().map(|u| u.id) else {
		return MessagesDispatch::Immediate(Response::err(
			ErrorCode::NotAuthenticated,
			"Sign in to Serein first",
		));
	};
	let Some(channel_id) = parse_snowflake(&params.channel) else {
		return MessagesDispatch::Immediate(Response::err(
			ErrorCode::InvalidRequest,
			"Invalid channel ID",
		));
	};
	if !allowed.contains(&channel_id) || !state.can_read_history(channel_id) {
		return MessagesDispatch::Immediate(Response::err(
			ErrorCode::NotAllowed,
			"Conversation is not allowed for local tools",
		));
	}
	let before = params.before.as_deref().and_then(parse_snowflake);
	let after = params.after.as_deref().and_then(parse_snowflake);
	let limit = params.limit.unwrap_or(DEFAULT_MESSAGES_LIMIT);
	let known_last_message = state.channel(channel_id).and_then(|c| c.last_message);

	// Serve directly from fresh active timeline (0 REST) when it covers the requested window.
	let active_fresh = state.selected == Some(channel_id)
		&& state.freshness == Freshness::Fresh
		&& !state.history_targeted;
	if active_fresh || state.demo {
		if active_fresh {
			if before.is_none() && after.is_none() {
				let mut page: Vec<Message> = state
					.timeline
					.iter()
					.rev()
					.take(usize::from(limit))
					.cloned()
					.collect();
				page.reverse();
				let result = build_messages_result(
					account_id,
					channel_id,
					MessageSource::Cache,
					page,
					before,
					after,
					limit,
					known_last_message,
				);
				return MessagesDispatch::Immediate(Response::ok(ResponseData::Messages(result)));
			}
			if let Some(after_id) = after
				&& (state.older_exhausted
					|| state
						.timeline
						.iter()
						.next()
						.is_some_and(|first| first.id <= after_id))
			{
				let page: Vec<Message> = state
					.timeline
					.iter()
					.filter(|m| m.id > after_id)
					.take(usize::from(limit))
					.cloned()
					.collect();
				let result = build_messages_result(
					account_id,
					channel_id,
					MessageSource::Cache,
					page,
					before,
					after,
					limit,
					known_last_message,
				);
				return MessagesDispatch::Immediate(Response::ok(ResponseData::Messages(result)));
			}
		} else if state.demo {
			return MessagesDispatch::Immediate(Response::err(
				ErrorCode::NotConnected,
				"Demo history is only available for the open conversation",
			));
		}
	}

	let Some(api) = connection.and_then(|conn| conn.agent_api.borrow().clone()) else {
		return MessagesDispatch::Immediate(Response::err(
			ErrorCode::NotConnected,
			"Serein is not connected to Discord",
		));
	};
	MessagesDispatch::Fetch {
		account_id,
		generation: state.generation,
		channel: channel_id,
		known_last_message,
		api,
	}
}

fn handle_wait(
	state: &State,
	allowed: &BTreeSet<Id>,
	connection: Option<&Connection>,
	params: &WaitParams,
) -> WaitDispatch {
	if state.auth != AuthState::Authenticated {
		return WaitDispatch::Immediate(Response::err(
			ErrorCode::NotAuthenticated,
			"Sign in to Serein first",
		));
	}
	let Some(account_id) = state.user.as_ref().map(|u| u.id) else {
		return WaitDispatch::Immediate(Response::err(
			ErrorCode::NotAuthenticated,
			"Sign in to Serein first",
		));
	};
	let Some(connection) = connection else {
		return WaitDispatch::Immediate(Response::err(
			ErrorCode::NotConnected,
			"Serein is not connected to Discord",
		));
	};
	let after = params.after.as_deref().and_then(parse_snowflake);
	let mut targets = BTreeSet::new();
	if params.channels.is_empty() {
		for &channel_id in allowed {
			if state.can_read_history(channel_id) {
				targets.insert(channel_id);
			}
		}
		if targets.is_empty() {
			return WaitDispatch::Immediate(Response::err(
				ErrorCode::NotAllowed,
				"No allowed conversations are available to watch",
			));
		}
	} else {
		for raw in &params.channels {
			let Some(channel_id) = parse_snowflake(raw) else {
				return WaitDispatch::Immediate(Response::err(
					ErrorCode::InvalidRequest,
					"Invalid channel ID in wait",
				));
			};
			if !allowed.contains(&channel_id) || !state.can_read_history(channel_id) {
				return WaitDispatch::Immediate(Response::err(
					ErrorCode::NotAllowed,
					"Conversation is not allowed for local tools",
				));
			}
			targets.insert(channel_id);
		}
	}

	let mut catch_up_passive = Vec::new();
	if let Some(after_id) = after
		&& !params.mentions_only
	{
		for &channel_id in &targets {
			if let Some(last) = state.channel(channel_id).and_then(|c| c.last_message)
				&& last > after_id
			{
				catch_up_passive.push((channel_id, last));
			}
		}
	}

	WaitDispatch::Stream {
		account_id,
		generation: state.generation,
		targets,
		after,
		mentions_only: params.mentions_only,
		timeout: Duration::from_millis(params.timeout_ms.unwrap_or(DEFAULT_WAIT_TIMEOUT_MS)),
		catch_up_passive,
		api: connection.agent_api.borrow().clone(),
		events: connection.agent_events.subscribe(),
	}
}

#[allow(clippy::too_many_arguments)]
fn build_messages_result(
	account_id: Id,
	channel_id: Id,
	source: MessageSource,
	mut messages: Vec<Message>,
	before: Option<Id>,
	after: Option<Id>,
	limit: u8,
	known_last_message: Option<Id>,
) -> MessagesResult {
	let raw_len = messages.len();
	messages.sort_by_key(|message| message.id);
	let mut has_more = if after.is_some() {
		raw_len == usize::from(limit)
			|| messages
				.last()
				.is_some_and(|last| known_last_message.is_some_and(|latest| latest > last.id))
	} else if before.is_some() {
		raw_len == usize::from(limit)
	} else {
		false
	};

	let budget = MAX_RESPONSE_BYTES.saturating_sub(RESPONSE_BUDGET_SLACK);
	let mut items = Vec::with_capacity(messages.len());
	let mut used = 0usize;
	let mut truncated = false;

	if after.is_some() {
		for message in &messages {
			let item = MessageItem::from_model(message);
			let cost = serde_json::to_vec(&item).map_or(usize::MAX, |b| b.len() + 1);
			if used.saturating_add(cost) > budget {
				truncated = true;
				has_more = true;
				break;
			}
			used += cost;
			items.push(item);
		}
	} else {
		for message in messages.iter().rev() {
			let item = MessageItem::from_model(message);
			let cost = serde_json::to_vec(&item).map_or(usize::MAX, |b| b.len() + 1);
			if used.saturating_add(cost) > budget {
				truncated = true;
				break;
			}
			used += cost;
			items.push(item);
		}
		items.reverse();
	}

	let next_cursor = items
		.last()
		.map(|item| item.id.clone())
		.or_else(|| after.map(|id| id.to_string()));

	MessagesResult {
		account_id: account_id.to_string(),
		channel_id: channel_id.to_string(),
		source,
		messages: items,
		next_cursor,
		has_more,
		truncated,
	}
}

fn bind_and_spawn(
	runtime: &Handle,
	endpoint: Endpoint,
	req_tx: mpsc::Sender<UiRequest>,
	session_rx: watch::Receiver<SessionSnapshot>,
	wake: egui::Context,
) -> std::io::Result<AbortTask> {
	let _guard = runtime.enter();
	let mut listener = Listener::bind(&endpoint)?;
	let permits = Arc::new(Semaphore::new(MAX_CLIENTS));
	let task = runtime.spawn(async move {
		loop {
			let Ok(stream) = listener.accept().await else {
				break;
			};
			let Ok(permit) = permits.clone().try_acquire_owned() else {
				drop(stream);
				continue;
			};
			let req_tx = req_tx.clone();
			let session_rx = session_rx.clone();
			let wake = wake.clone();
			tokio::spawn(async move {
				let _permit = permit;
				handle_client(stream, req_tx, session_rx, wake).await;
			});
		}
	});
	Ok(AbortTask(task))
}

async fn read_peer_eof<R: AsyncReadExt + Unpin>(reader: &mut R) {
	let mut buf = [0u8; 16];
	let _ = reader.read(&mut buf).await;
}

async fn handle_client(
	stream: Stream,
	req_tx: mpsc::Sender<UiRequest>,
	session_rx: watch::Receiver<SessionSnapshot>,
	wake: egui::Context,
) {
	let (mut reader, mut writer) = tokio::io::split(stream);
	let frame = match tokio::time::timeout(
		REQUEST_READ_TIMEOUT,
		read_frame(&mut reader, agent_ipc::MAX_REQUEST_BYTES),
	)
	.await
	{
		Ok(Ok(bytes)) => bytes,
		_ => return,
	};
	let request: Request = match serde_json::from_slice(&frame) {
		Ok(req) => req,
		Err(_) => {
			let _ = write_frame(
				&mut writer,
				&Response::err(ErrorCode::InvalidRequest, "Malformed JSON request"),
				MAX_RESPONSE_BYTES,
			)
			.await;
			return;
		}
	};
	if let Err((code, message)) = request.validate() {
		let _ = write_frame(
			&mut writer,
			&Response::err(code, message),
			MAX_RESPONSE_BYTES,
		)
		.await;
		return;
	}

	let response = match request.method {
		Method::Status => {
			let (tx, rx) = oneshot::channel();
			send_ui(&req_tx, &wake, UiRequest::Status { reply: tx }, rx).await
		}
		Method::Channels(params) => {
			let (tx, rx) = oneshot::channel();
			send_ui(
				&req_tx,
				&wake,
				UiRequest::Channels { params, reply: tx },
				rx,
			)
			.await
		}
		Method::Inbox(params) => {
			let (tx, rx) = oneshot::channel();
			send_ui(&req_tx, &wake, UiRequest::Inbox { params, reply: tx }, rx).await
		}
		Method::Messages(params) => {
			let (tx, rx) = oneshot::channel();
			if req_tx
				.try_send(UiRequest::Messages {
					params: params.clone(),
					reply: tx,
				})
				.is_err()
			{
				Response::err(ErrorCode::Busy, "Serein IPC queue is full")
			} else {
				wake.request_repaint();
				match tokio::time::timeout(Duration::from_secs(5), rx).await {
					Ok(Ok(MessagesDispatch::Immediate(resp))) => resp,
					Ok(Ok(MessagesDispatch::Fetch {
						account_id,
						generation,
						channel,
						known_last_message,
						api,
					})) => {
						let before = params.before.as_deref().and_then(parse_snowflake);
						let after = params.after.as_deref().and_then(parse_snowflake);
						let limit = params.limit.unwrap_or(DEFAULT_MESSAGES_LIMIT);
						match api
							.fetch_channel_messages(channel, before, after, limit)
							.await
						{
							Ok(messages) => {
								if !session_rx.borrow().allows(generation, account_id, channel) {
									Response::err(
										ErrorCode::AccountChanged,
										"Session or allowlist changed while reading messages",
									)
								} else {
									let result = build_messages_result(
										account_id,
										channel,
										MessageSource::Rest,
										messages,
										before,
										after,
										limit,
										known_last_message,
									);
									Response::ok(ResponseData::Messages(result))
								}
							}
							Err(Failure::RateLimited | Failure::Capacity) => Response::err(
								ErrorCode::RateLimited,
								"Discord rate limit or spare REST capacity reached",
							),
							Err(Failure::Forbidden) => {
								Response::err(ErrorCode::Forbidden, "Cannot read this conversation")
							}
							Err(Failure::Network) => Response::err(
								ErrorCode::NotConnected,
								"Network request to Discord failed",
							),
							Err(_) => Response::err(ErrorCode::Internal, "Failed to read messages"),
						}
					}
					Ok(Err(_)) => Response::err(ErrorCode::Cancelled, "Request cancelled"),
					Err(_) => Response::err(ErrorCode::Timeout, "Timed out waiting for Serein UI"),
				}
			}
		}
		Method::Wait(params) => {
			let (tx, rx) = oneshot::channel();
			if req_tx
				.try_send(UiRequest::Wait { params, reply: tx })
				.is_err()
			{
				Response::err(ErrorCode::Busy, "Serein IPC queue is full")
			} else {
				wake.request_repaint();
				match tokio::time::timeout(Duration::from_secs(5), rx).await {
					Ok(Ok(WaitDispatch::Immediate(resp))) => resp,
					Ok(Ok(WaitDispatch::Stream {
						account_id,
						generation,
						targets,
						after,
						mentions_only,
						timeout,
						catch_up_passive,
						api,
						events,
					})) => {
						let selected = tokio::select! {
							result = run_wait_stream(
								account_id,
								generation,
								targets,
								after,
								mentions_only,
								timeout,
								catch_up_passive,
								api,
								events,
								session_rx,
							) => Some(result),
							_ = read_peer_eof(&mut reader) => None,
						};
						let Some(resp) = selected else {
							return;
						};
						resp
					}
					Ok(Err(_)) => Response::err(ErrorCode::Cancelled, "Request cancelled"),
					Err(_) => Response::err(ErrorCode::Timeout, "Timed out waiting for Serein UI"),
				}
			}
		}
		Method::Send(params) => {
			let (tx, rx) = oneshot::channel();
			if req_tx
				.try_send(UiRequest::Send { params, reply: tx })
				.is_err()
			{
				Response::err(ErrorCode::Busy, "Serein IPC queue is full")
			} else {
				wake.request_repaint();
				let selected = tokio::select! {
					result = rx => result.ok(),
					_ = read_peer_eof(&mut reader) => None,
				};
				let Some(resp) = selected else {
					return;
				};
				resp
			}
		}
	};

	let _ = write_frame(&mut writer, &response, MAX_RESPONSE_BYTES).await;
}

async fn send_ui(
	req_tx: &mpsc::Sender<UiRequest>,
	wake: &egui::Context,
	request: UiRequest,
	rx: oneshot::Receiver<Response>,
) -> Response {
	if req_tx.try_send(request).is_err() {
		return Response::err(ErrorCode::Busy, "Serein IPC queue is full");
	}
	wake.request_repaint();
	match tokio::time::timeout(Duration::from_secs(5), rx).await {
		Ok(Ok(response)) => response,
		Ok(Err(_)) => Response::err(ErrorCode::Cancelled, "Request cancelled"),
		Err(_) => Response::err(ErrorCode::Timeout, "Timed out waiting for Serein UI"),
	}
}

#[allow(clippy::too_many_arguments)]
async fn run_wait_stream(
	account_id: Id,
	generation: u64,
	targets: BTreeSet<Id>,
	after: Option<Id>,
	mentions_only: bool,
	timeout: Duration,
	catch_up_passive: Vec<(Id, Id)>,
	api: Option<Arc<DiscordApi>>,
	mut events: broadcast::Receiver<AgentLiveEvent>,
	mut session_rx: watch::Receiver<SessionSnapshot>,
) -> Response {
	if !catch_up_passive.is_empty() {
		return resolve_passive_updates(
			account_id,
			generation,
			&targets,
			after,
			&catch_up_passive,
			api.as_ref(),
			&session_rx,
		)
		.await;
	}

	let deadline = tokio::time::Instant::now() + timeout;
	loop {
		tokio::select! {
			_ = tokio::time::sleep_until(deadline) => {
				return Response::ok(ResponseData::Wait(WaitResult {
					account_id: account_id.to_string(),
					timed_out: true,
					cursor: after.map(|id| id.to_string()),
					events: Vec::new(),
				}));
			}
			changed = session_rx.changed() => {
				if changed.is_err() {
					return Response::err(ErrorCode::Cancelled, "Serein shut down");
				}
				let snapshot = session_rx.borrow();
				if !snapshot.enabled {
					return Response::err(ErrorCode::Disabled, "Local agent control was disabled");
				}
				if snapshot.generation != generation || snapshot.account_id != Some(account_id) {
					return Response::err(ErrorCode::AccountChanged, "Signed-in account changed");
				}
				if targets.iter().any(|ch| !snapshot.allowed_channels.contains(ch)) {
					return Response::err(ErrorCode::NotAllowed, "Allowlist changed while waiting");
				}
			}
			incoming = events.recv() => {
				match incoming {
					Ok(AgentLiveEvent::SessionEnded) => {
						return Response::err(ErrorCode::NotConnected, "Discord session ended");
					}
					Ok(AgentLiveEvent::Message(message)) => {
						if !targets.contains(&message.channel) {
							continue;
						}
						if after.is_some_and(|cursor| message.id <= cursor) {
							continue;
						}
						if mentions_only
							&& !message.mention_everyone
							&& !message.mentions.iter().any(|user| user.id == account_id)
						{
							continue;
						}
						if !session_rx.borrow().allows(generation, account_id, message.channel) {
							return Response::err(ErrorCode::NotAllowed, "Allowlist changed while waiting");
						}
						return Response::ok(ResponseData::Wait(WaitResult {
							account_id: account_id.to_string(),
							timed_out: false,
							cursor: Some(message.id.to_string()),
							events: vec![WaitEvent {
								channel_id: message.channel.to_string(),
								message_id: message.id.to_string(),
								kind: WaitEventKind::Message,
								message: Some(MessageItem::from_model(&message)),
							}],
						}));
					}
					Ok(AgentLiveEvent::PassiveUpdate(pairs)) => {
						if mentions_only {
							continue;
						}
						let matching: Vec<(Id, Id)> = pairs
							.iter()
							.copied()
							.filter(|(ch, last)| {
								targets.contains(ch) && after.is_none_or(|cursor| *last > cursor)
							})
							.collect();
						if !matching.is_empty() {
							return resolve_passive_updates(
								account_id,
								generation,
								&targets,
								after,
								&matching,
								api.as_ref(),
								&session_rx,
							)
							.await;
						}
					}
					Err(broadcast::error::RecvError::Lagged(_)) => {
						continue;
					}
					Err(broadcast::error::RecvError::Closed) => {
						return Response::err(ErrorCode::NotConnected, "Discord session ended");
					}
				}
			}
		}
	}
}

async fn resolve_passive_updates(
	account_id: Id,
	generation: u64,
	targets: &BTreeSet<Id>,
	after: Option<Id>,
	updates: &[(Id, Id)],
	api: Option<&Arc<DiscordApi>>,
	session_rx: &watch::Receiver<SessionSnapshot>,
) -> Response {
	if updates.len() == 1
		&& targets.len() == 1
		&& let Some(api) = api
	{
		let (channel, last) = updates[0];
		if !session_rx.borrow().allows(generation, account_id, channel) {
			return Response::err(ErrorCode::NotAllowed, "Allowlist changed while waiting");
		}
		if let Ok(mut messages) = api.fetch_channel_messages(channel, None, after, 20).await {
			if !session_rx.borrow().allows(generation, account_id, channel) {
				return Response::err(ErrorCode::NotAllowed, "Allowlist changed while waiting");
			}
			messages.sort_by_key(|m| m.id);
			let events: Vec<WaitEvent> = messages
				.into_iter()
				.filter(|m| after.is_none_or(|cursor| m.id > cursor))
				.map(|m| WaitEvent {
					channel_id: m.channel.to_string(),
					message_id: m.id.to_string(),
					kind: WaitEventKind::Message,
					message: Some(MessageItem::from_model(&m)),
				})
				.collect();
			if !events.is_empty() {
				let cursor = events.last().map(|e| e.message_id.clone());
				return Response::ok(ResponseData::Wait(WaitResult {
					account_id: account_id.to_string(),
					timed_out: false,
					cursor,
					events,
				}));
			}
		}
		// Fall back to PassiveUpdate without retrying when spare REST capacity is unavailable.
		return Response::ok(ResponseData::Wait(WaitResult {
			account_id: account_id.to_string(),
			timed_out: false,
			cursor: Some(last.to_string()),
			events: vec![WaitEvent {
				channel_id: channel.to_string(),
				message_id: last.to_string(),
				kind: WaitEventKind::PassiveUpdate,
				message: None,
			}],
		}));
	}

	let mut cursor: Option<Id> = after;
	let mut wait_events = Vec::with_capacity(updates.len());
	for &(channel, last) in updates {
		if !session_rx.borrow().allows(generation, account_id, channel) {
			continue;
		}
		cursor = Some(cursor.map_or(last, |cur| cur.max(last)));
		wait_events.push(WaitEvent {
			channel_id: channel.to_string(),
			message_id: last.to_string(),
			kind: WaitEventKind::PassiveUpdate,
			message: None,
		});
	}
	if wait_events.is_empty() {
		return Response::err(ErrorCode::NotAllowed, "Allowlist changed while waiting");
	}
	Response::ok(ResponseData::Wait(WaitResult {
		account_id: account_id.to_string(),
		timed_out: false,
		cursor: cursor.map(|id| id.to_string()),
		events: wait_events,
	}))
}

#[cfg(test)]
mod tests {
	use super::*;

	fn sample_message(id: u64, channel: u64, author: u64, nonce: Option<&str>) -> Message {
		let mut message = test_support::message(id, Id(channel));
		message.author.id = Id(author);
		message.nonce = nonce.map(str::to_owned);
		message
	}

	#[test]
	fn allowlist_gates_channels_inbox_and_messages() {
		let mut state = test_support::demo_state();
		state.auth = AuthState::Authenticated;
		let allowed_id = state
			.channels
			.iter()
			.find(|c| c.supports_text())
			.unwrap()
			.id;
		let blocked_id = state
			.channels
			.iter()
			.find(|c| c.supports_text() && c.id != allowed_id)
			.unwrap()
			.id;

		let mut allowed = BTreeSet::new();
		allowed.insert(allowed_id);

		let resp = handle_channels(&state, &allowed, &ChannelsParams::default());
		let Some(ResponseData::Channels(list)) = resp.result else {
			panic!("expected channels result");
		};
		assert!(list.channels.iter().all(|c| c.id == allowed_id.to_string()));

		let denied = handle_messages(
			&state,
			&allowed,
			None,
			&MessagesParams {
				channel: blocked_id.to_string(),
				after: None,
				before: None,
				limit: Some(10),
			},
		);
		assert!(matches!(
			denied,
			MessagesDispatch::Immediate(resp) if resp.error.as_ref().is_some_and(|e| e.code == ErrorCode::NotAllowed)
		));

		let inbox = handle_inbox(&state, &allowed, &InboxParams::default());
		let Some(ResponseData::Inbox(inbox)) = inbox.result else {
			panic!("expected inbox result");
		};
		assert!(
			inbox
				.items
				.iter()
				.all(|i| i.channel_id == allowed_id.to_string())
		);
	}

	#[test]
	fn after_pagination_sorts_ascending_and_sets_has_more() {
		let messages = vec![
			sample_message(103, 5, 9, None),
			sample_message(101, 5, 9, None),
			sample_message(102, 5, 9, None),
		];
		let page = build_messages_result(
			Id(1),
			Id(5),
			MessageSource::Rest,
			messages,
			None,
			Some(Id(100)),
			3,
			Some(Id(103)),
		);
		assert_eq!(
			page.messages
				.iter()
				.map(|m| m.id.as_str())
				.collect::<Vec<_>>(),
			vec!["101", "102", "103"]
		);
		assert_eq!(page.next_cursor.as_deref(), Some("103"));
		assert!(page.has_more);

		let tail = build_messages_result(
			Id(1),
			Id(5),
			MessageSource::Rest,
			vec![sample_message(104, 5, 9, None)],
			None,
			Some(Id(103)),
			3,
			Some(Id(105)),
		);
		assert!(tail.has_more);

		let exact_end = build_messages_result(
			Id(1),
			Id(5),
			MessageSource::Rest,
			vec![sample_message(104, 5, 9, None)],
			None,
			Some(Id(103)),
			3,
			Some(Id(104)),
		);
		assert!(!exact_end.has_more);
	}

	#[tokio::test]
	async fn wait_cancels_when_account_changes() {
		let mut allowed = BTreeSet::new();
		allowed.insert(Id(5));
		let (session_tx, session_rx) = watch::channel(SessionSnapshot {
			enabled: true,
			generation: 1,
			account_id: Some(Id(10)),
			allowed_channels: Arc::new(allowed.clone()),
		});
		let (_events_tx, events_rx) = broadcast::channel(8);

		let wait_task = tokio::spawn(run_wait_stream(
			Id(10),
			1,
			allowed,
			Some(Id(1)),
			false,
			Duration::from_secs(10),
			Vec::new(),
			None,
			events_rx,
			session_rx,
		));

		tokio::task::yield_now().await;
		session_tx.send_modify(|snapshot| {
			snapshot.generation = 2;
			snapshot.account_id = Some(Id(20));
		});
		let resp = wait_task.await.unwrap();
		assert!(!resp.ok);
		assert_eq!(resp.error.unwrap().code, ErrorCode::AccountChanged);
	}

	#[test]
	fn send_state_machine_maps_terminal_and_non_retryable_outcomes() {
		let mut author = test_support::message(1, Id(5)).author;
		author.id = Id(10);
		let state = State {
			user: Some(author),
			..Default::default()
		};

		let mut controller = Controller::new(Err(std::io::Error::other("unused")));
		let make_send = |nonce: &str| {
			let (tx, rx) = oneshot::channel();
			(
				InFlightSend {
					nonce: nonce.into(),
					generation: 1,
					account_id: Id(10),
					channel: Id(5),
					throttled: false,
					deadline: Instant::now() + Duration::from_secs(30),
					reply: tx,
				},
				rx,
			)
		};

		// Sent
		let (s, mut rx) = make_send("n1");
		controller.in_flight_sends.push(s);
		controller.observe_event(
			&state,
			&Event::SendResult {
				nonce: "n1".into(),
				result: Ok(sample_message(77, 5, 10, Some("n1"))),
			},
		);
		let ResponseData::Send(res) = rx.try_recv().unwrap().result.unwrap() else {
			panic!("send result");
		};
		assert_eq!(res.status, SendStatus::Sent);
		assert_eq!(res.message_id.as_deref(), Some("77"));
		assert!(!res.retry_safe);

		// Throttled
		let (s, mut rx) = make_send("n2");
		controller.in_flight_sends.push(s);
		controller.observe_event(&state, &Event::SendThrottled { nonce: "n2".into() });
		assert!(controller.in_flight_sends[0].throttled);
		controller.observe_event(
			&state,
			&Event::SendResult {
				nonce: "n2".into(),
				result: Err(Failure::RateLimited),
			},
		);
		let ResponseData::Send(res) = rx.try_recv().unwrap().result.unwrap() else {
			panic!("send result");
		};
		assert_eq!(res.status, SendStatus::Throttled);
		assert!(!res.retry_safe);

		// NeedsVerification
		let (s, mut rx) = make_send("n3");
		controller.in_flight_sends.push(s);
		controller.observe_event(
			&state,
			&Event::SendChallenge {
				nonce: "n3".into(),
				reply: None,
				challenge: Box::new(
					client_core::captcha::Challenge::new("site".into(), None, None, None, false)
						.unwrap(),
				),
			},
		);
		let ResponseData::Send(res) = rx.try_recv().unwrap().result.unwrap() else {
			panic!("send result");
		};
		assert_eq!(res.status, SendStatus::NeedsVerification);
		assert!(!res.retry_safe);

		// Unknown on connection stop
		let (s, mut rx) = make_send("n4");
		controller.in_flight_sends.push(s);
		let mut messaging = ui::MessagingUi::default();
		controller.on_connection_stopped(&mut messaging);
		let ResponseData::Send(res) = rx.try_recv().unwrap().result.unwrap() else {
			panic!("send result");
		};
		assert_eq!(res.status, SendStatus::Unknown);
		assert!(!res.retry_safe);
	}
}
