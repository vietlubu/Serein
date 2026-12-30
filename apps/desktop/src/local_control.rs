//! Desktop host for the opt-in local agent control IPC socket (`serein-ctl`).
//! All `State` reads and send confirmations run inside `Desktop::logic()` so hidden
//! tray windows stay responsive within eframe's 100-250 ms logic interval.

use crate::{
	connection::{AgentLiveEvent, Connection},
	tray_window,
};
use agent_ipc::{
	AccountInfo, ChannelFilter, ChannelInfo, ChannelsParams, ChannelsResult, CreateThreadParams,
	CreateThreadResult, CreateThreadStatus, DEFAULT_CHANNELS_LIMIT, DEFAULT_INBOX_LIMIT,
	DEFAULT_MESSAGES_LIMIT, DEFAULT_SEND_TIMEOUT_MS, DEFAULT_WAIT_TIMEOUT_MS, Endpoint, ErrorCode,
	ForwardParams, ForwardResult, InboxEntry, InboxParams, InboxResult, MAX_RESPONSE_BYTES,
	MessageItem, MessageSource, MessagesParams, MessagesResult, Method, Request, Response,
	ResponseData, SendParams, SendResult, SendStatus, StatusResult, WaitEvent, WaitEventKind,
	WaitParams, WaitResult, parse_snowflake, read_frame, truncate_utf8, write_frame,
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
const FORWARD_PREVIEW_MAX_BYTES: usize = 500;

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
	Forward {
		params: ForwardParams,
		reply: oneshot::Sender<Response>,
	},
	CreateThread {
		params: CreateThreadParams,
		reply: oneshot::Sender<CreateThreadDispatch>,
	},
	RegisterCreatedThread {
		account_id: Id,
		generation: u64,
		thread: model::Channel,
		permissions: Option<model::permissions::Channel>,
		reply: oneshot::Sender<bool>,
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

enum CreateThreadDispatch {
	Immediate(Response),
	Execute {
		account_id: Id,
		generation: u64,
		guild: Id,
		channel: Id,
		name: String,
		message: Option<Id>,
		private: bool,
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

enum PendingConfirmAction {
	Send {
		text: String,
		reply_to: Option<Id>,
		reply: oneshot::Sender<Response>,
	},
	Forward {
		from_channel: Id,
		message_id: Id,
		reply: oneshot::Sender<Response>,
	},
	CreateThread {
		guild: Id,
		name: String,
		message: Option<Id>,
		private: bool,
		api: Arc<DiscordApi>,
		reply: oneshot::Sender<CreateThreadDispatch>,
	},
}

impl PendingConfirmAction {
	fn is_closed(&self) -> bool {
		match self {
			Self::Send { reply, .. } | Self::Forward { reply, .. } => reply.is_closed(),
			Self::CreateThread { reply, .. } => reply.is_closed(),
		}
	}

	fn send_error(self, code: ErrorCode, message: &'static str) {
		match self {
			Self::Send { reply, .. } | Self::Forward { reply, .. } => {
				let _ = reply.send(Response::err(code, message));
			}
			Self::CreateThread { reply, .. } => {
				let _ = reply.send(CreateThreadDispatch::Immediate(Response::err(
					code, message,
				)));
			}
		}
	}

	fn send_rejected(self, account_id: Id, channel: Id) {
		match self {
			Self::Send { reply, .. } => {
				let _ = reply.send(Response::ok(ResponseData::Send(SendResult {
					account_id: account_id.to_string(),
					channel_id: channel.to_string(),
					status: SendStatus::RejectedByUser,
					message_id: None,
					detail: Some("Cancelled in Serein".into()),
					retry_safe: true,
				})));
			}
			Self::Forward {
				from_channel,
				message_id,
				reply,
			} => {
				let _ = reply.send(Response::ok(ResponseData::Forward(ForwardResult {
					account_id: account_id.to_string(),
					from_channel_id: from_channel.to_string(),
					source_message_id: message_id.to_string(),
					to_channel_id: channel.to_string(),
					status: SendStatus::RejectedByUser,
					message_id: None,
					detail: Some("Cancelled in Serein".into()),
					retry_safe: true,
				})));
			}
			Self::CreateThread { private, reply, .. } => {
				let _ = reply.send(CreateThreadDispatch::Immediate(Response::ok(
					ResponseData::CreateThread(CreateThreadResult {
						account_id: account_id.to_string(),
						channel_id: channel.to_string(),
						status: CreateThreadStatus::RejectedByUser,
						thread_id: None,
						thread_name: None,
						private,
						allowed: false,
						detail: Some("Cancelled in Serein".into()),
						retry_safe: true,
					}),
				)));
			}
		}
	}

	fn send_timed_out(self, account_id: Id, channel: Id) {
		match self {
			Self::Send { reply, .. } => {
				let _ = reply.send(Response::ok(ResponseData::Send(SendResult {
					account_id: account_id.to_string(),
					channel_id: channel.to_string(),
					status: SendStatus::ConfirmationTimedOut,
					message_id: None,
					detail: Some("Confirmation timed out in Serein".into()),
					retry_safe: true,
				})));
			}
			Self::Forward {
				from_channel,
				message_id,
				reply,
			} => {
				let _ = reply.send(Response::ok(ResponseData::Forward(ForwardResult {
					account_id: account_id.to_string(),
					from_channel_id: from_channel.to_string(),
					source_message_id: message_id.to_string(),
					to_channel_id: channel.to_string(),
					status: SendStatus::ConfirmationTimedOut,
					message_id: None,
					detail: Some("Confirmation timed out in Serein".into()),
					retry_safe: true,
				})));
			}
			Self::CreateThread { private, reply, .. } => {
				let _ = reply.send(CreateThreadDispatch::Immediate(Response::ok(
					ResponseData::CreateThread(CreateThreadResult {
						account_id: account_id.to_string(),
						channel_id: channel.to_string(),
						status: CreateThreadStatus::ConfirmationTimedOut,
						thread_id: None,
						thread_name: None,
						private,
						allowed: false,
						detail: Some("Confirmation timed out in Serein".into()),
						retry_safe: true,
					}),
				)));
			}
		}
	}
}

struct PendingConfirm {
	id: u64,
	generation: u64,
	account_id: Id,
	channel: Id,
	deadline: Instant,
	action: PendingConfirmAction,
}

enum InFlightKind {
	Send,
	Forward {
		from_channel: Id,
		source_message: Id,
	},
}

struct InFlightSend {
	nonce: String,
	generation: u64,
	account_id: Id,
	channel: Id,
	kind: InFlightKind,
	throttled: bool,
	deadline: Instant,
	reply: oneshot::Sender<Response>,
}

impl InFlightSend {
	fn finish(
		self,
		status: SendStatus,
		message_id: Option<String>,
		detail: Option<String>,
		retry_safe: bool,
	) {
		let data = match self.kind {
			InFlightKind::Send => ResponseData::Send(SendResult {
				account_id: self.account_id.to_string(),
				channel_id: self.channel.to_string(),
				status,
				message_id,
				detail,
				retry_safe,
			}),
			InFlightKind::Forward {
				from_channel,
				source_message,
			} => ResponseData::Forward(ForwardResult {
				account_id: self.account_id.to_string(),
				from_channel_id: from_channel.to_string(),
				source_message_id: source_message.to_string(),
				to_channel_id: self.channel.to_string(),
				status,
				message_id,
				detail,
				retry_safe,
			}),
		};
		let _ = self.reply.send(Response::ok(data));
	}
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
	auto_send: bool,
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
			auto_send: false,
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
			pending
				.action
				.send_error(ErrorCode::Disabled, "Local agent control was disabled");
		}
		messaging.agent_confirm_prompt = None;
		messaging.agent_confirm_decision = None;
	}

	/// Resolve all pending and in-flight requests when the active Discord connection stops.
	pub fn on_connection_stopped(&mut self, messaging: &mut ui::MessagingUi) {
		self.storage_error = None;
		if let Some(pending) = self.pending_confirm.take() {
			pending
				.action
				.send_error(ErrorCode::NotConnected, "Connection to Discord stopped");
		}
		messaging.agent_confirm_prompt = None;
		messaging.agent_confirm_decision = None;
		for send in self.in_flight_sends.drain(..) {
			send.finish(
				SendStatus::Unknown,
				None,
				Some("Connection stopped before confirmation".into()),
				false,
			);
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
					send.finish(status, message_id, detail, retry_safe);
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
					send.finish(SendStatus::Sent, Some(message.id.to_string()), None, false);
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
					send.finish(
						SendStatus::NeedsVerification,
						None,
						Some("Verification challenge required in Serein".into()),
						false,
					);
				}
			}
			_ => {}
		}
	}

	fn publish_session_snapshot(
		&self,
		generation: u64,
		account_id: Option<Id>,
		allowed_set: &BTreeSet<Id>,
	) {
		let next_snapshot = SessionSnapshot {
			enabled: self.enabled && self.listener.is_some(),
			generation,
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
	}

	/// Drain IPC requests, update listener state, and advance send/thread confirmations.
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
		let mut allowed_set: BTreeSet<Id> = messaging
			.agent_control_preferences
			.allowed_channels
			.iter()
			.copied()
			.collect();
		let account_id = state.user.as_ref().map(|user| user.id);
		self.auto_send = messaging.agent_control_auto_send;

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
		self.publish_session_snapshot(state.generation, account_id, &allowed_set);

		// Advance pending confirmation modal.
		let now = Instant::now();
		if let Some(cmd) = self.step_pending_confirm(now, ctx, state, messaging, &allowed_set) {
			outgoing.push(cmd);
		}

		// Expire or invalidate in-flight sends.
		self.step_in_flight_sends(now, ctx, state);

		// Drain incoming IPC requests (bounded per frame).
		let before_allowed = allowed_set.len();
		for _ in 0..REQUEST_QUEUE {
			let Ok(request) = self.req_rx.try_recv() else {
				break;
			};
			if let Some(cmd) = self.handle_ui_request(
				request,
				now,
				ctx,
				state,
				messaging,
				connection,
				tray_window,
				&mut allowed_set,
			) {
				outgoing.push(cmd);
			}
		}
		if allowed_set.len() != before_allowed {
			self.publish_session_snapshot(state.generation, account_id, &allowed_set);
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

		if pending.action.is_closed() {
			self.pending_confirm = None;
			messaging.agent_confirm_prompt = None;
			messaging.agent_confirm_decision = None;
			return None;
		}
		if !self.enabled {
			let pending = self.pending_confirm.take()?;
			messaging.agent_confirm_prompt = None;
			messaging.agent_confirm_decision = None;
			pending
				.action
				.send_error(ErrorCode::Disabled, "Local agent control is off");
			return None;
		}
		if pending.generation != state.generation || current_account != Some(pending.account_id) {
			let pending = self.pending_confirm.take()?;
			messaging.agent_confirm_prompt = None;
			messaging.agent_confirm_decision = None;
			pending
				.action
				.send_error(ErrorCode::AccountChanged, "Signed-in account changed");
			return None;
		}
		let source_allowed = match &pending.action {
			PendingConfirmAction::Forward { from_channel, .. } => allowed.contains(from_channel),
			_ => true,
		};
		if !allowed.contains(&pending.channel) || !source_allowed {
			let pending = self.pending_confirm.take()?;
			messaging.agent_confirm_prompt = None;
			messaging.agent_confirm_decision = None;
			pending.action.send_error(
				ErrorCode::NotAllowed,
				"Conversation is no longer allowed for local tools",
			);
			return None;
		}
		if now >= pending.deadline {
			let pending = self.pending_confirm.take()?;
			messaging.agent_confirm_prompt = None;
			messaging.agent_confirm_decision = None;
			pending
				.action
				.send_timed_out(pending.account_id, pending.channel);
			return None;
		}

		let can_execute = match &pending.action {
			PendingConfirmAction::Send { text, .. } => state
				.validate_external_text_send(pending.channel, text)
				.is_ok(),
			PendingConfirmAction::Forward {
				from_channel,
				message_id,
				..
			} => state
				.validate_external_forward(*from_channel, *message_id, pending.channel)
				.is_ok(),
			PendingConfirmAction::CreateThread {
				name,
				message,
				private,
				..
			} => state
				.validate_external_thread_create(pending.channel, name, *message, *private)
				.is_ok(),
		};
		if let Some(prompt) = &mut messaging.agent_confirm_prompt
			&& prompt.id == pending.id
		{
			prompt.can_execute = can_execute;
		}

		let decision = messaging.agent_confirm_decision.take();
		if let Some(decision) = decision {
			match decision {
				ui::agent_control::AgentConfirmDecision::Cancel(id) if id == pending.id => {
					let pending = self.pending_confirm.take()?;
					messaging.agent_confirm_prompt = None;
					pending
						.action
						.send_rejected(pending.account_id, pending.channel);
					return None;
				}
				ui::agent_control::AgentConfirmDecision::Confirm(id) if id == pending.id => {
					let pending = self.pending_confirm.take()?;
					messaging.agent_confirm_prompt = None;
					match pending.action {
						PendingConfirmAction::Send {
							text,
							reply_to,
							reply,
						} => {
							if let Err(reason) =
								state.validate_external_text_send(pending.channel, &text)
							{
								let _ = reply.send(Response::ok(ResponseData::Send(SendResult {
									account_id: pending.account_id.to_string(),
									channel_id: pending.channel.to_string(),
									status: SendStatus::Failed,
									message_id: None,
									detail: Some(reason.into()),
									retry_safe: true,
								})));
								return None;
							}
							let reply_ref = reply_to.map(Reply::to);
							match state.prepare_confirmed_text_send(
								pending.channel,
								&text,
								reply_ref,
							) {
								Some(command) => {
									if let Command::Send { ref nonce, .. } = command {
										self.in_flight_sends.push(InFlightSend {
											nonce: nonce.clone(),
											generation: pending.generation,
											account_id: pending.account_id,
											channel: pending.channel,
											kind: InFlightKind::Send,
											throttled: false,
											deadline: now + POST_CONFIRM_SEND_TIMEOUT,
											reply,
										});
									}
									return Some(command);
								}
								None => {
									let _ =
										reply.send(Response::ok(ResponseData::Send(SendResult {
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
						PendingConfirmAction::Forward {
							from_channel,
							message_id,
							reply,
						} => {
							if let Err(reason) = state.validate_external_forward(
								from_channel,
								message_id,
								pending.channel,
							) {
								let _ = reply.send(Response::ok(ResponseData::Forward(
									ForwardResult {
										account_id: pending.account_id.to_string(),
										from_channel_id: from_channel.to_string(),
										source_message_id: message_id.to_string(),
										to_channel_id: pending.channel.to_string(),
										status: SendStatus::Failed,
										message_id: None,
										detail: Some(reason.into()),
										retry_safe: true,
									},
								)));
								return None;
							}
							match state.prepare_external_forward(
								from_channel,
								message_id,
								pending.channel,
							) {
								Some(command) => {
									if let Command::Forward { ref nonce, .. } = command {
										self.in_flight_sends.push(InFlightSend {
											nonce: nonce.clone(),
											generation: pending.generation,
											account_id: pending.account_id,
											channel: pending.channel,
											kind: InFlightKind::Forward {
												from_channel,
												source_message: message_id,
											},
											throttled: false,
											deadline: now + POST_CONFIRM_SEND_TIMEOUT,
											reply,
										});
									}
									return Some(command);
								}
								None => {
									let _ = reply.send(Response::ok(ResponseData::Forward(
										ForwardResult {
											account_id: pending.account_id.to_string(),
											from_channel_id: from_channel.to_string(),
											source_message_id: message_id.to_string(),
											to_channel_id: pending.channel.to_string(),
											status: SendStatus::Failed,
											message_id: None,
											detail: Some("Forward could not be queued".into()),
											retry_safe: true,
										},
									)));
									return None;
								}
							}
						}
						PendingConfirmAction::CreateThread {
							guild,
							name,
							message,
							private,
							api,
							reply,
						} => {
							if let Err(reason) = state.validate_external_thread_create(
								pending.channel,
								&name,
								message,
								private,
							) {
								let _ = reply.send(CreateThreadDispatch::Immediate(Response::ok(
									ResponseData::CreateThread(CreateThreadResult {
										account_id: pending.account_id.to_string(),
										channel_id: pending.channel.to_string(),
										status: CreateThreadStatus::Failed,
										thread_id: None,
										thread_name: None,
										private,
										allowed: false,
										detail: Some(reason.into()),
										retry_safe: true,
									}),
								)));
								return None;
							}
							let _ = reply.send(CreateThreadDispatch::Execute {
								account_id: pending.account_id,
								generation: pending.generation,
								guild,
								channel: pending.channel,
								name,
								message,
								private,
								api,
							});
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
					"Discord rate-limited the request; outcome is unconfirmed"
				} else if account_changed {
					"Signed-in account changed before confirmation"
				} else {
					"Timed out waiting for Discord confirmation"
				};
				send.finish(status, None, Some(detail.into()), false);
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
		state: &mut State,
		messaging: &mut ui::MessagingUi,
		connection: Option<&Connection>,
		tray_window: &mut tray_window::State,
		allowed: &mut BTreeSet<Id>,
	) -> Option<Command> {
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
					auto_send: self.auto_send,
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
					return None;
				}
				if connection.is_none() && !state.demo {
					let _ = reply.send(Response::err(
						ErrorCode::NotConnected,
						"Serein is not connected to Discord",
					));
					return None;
				}
				let Some(channel_id) = parse_snowflake(&params.channel) else {
					let _ = reply.send(Response::err(
						ErrorCode::InvalidRequest,
						"Invalid channel ID",
					));
					return None;
				};
				if !allowed.contains(&channel_id) || !state.can_view(channel_id) {
					let _ = reply.send(Response::err(
						ErrorCode::NotAllowed,
						"Conversation is not allowed for local tools",
					));
					return None;
				}
				let reply_to = match params.reply_to.as_deref() {
					Some(raw) => match parse_snowflake(raw) {
						Some(id) => Some(id),
						None => {
							let _ = reply.send(Response::err(
								ErrorCode::InvalidRequest,
								"Invalid reply_to message ID",
							));
							return None;
						}
					},
					None => None,
				};
				if self.in_flight_sends.len() >= MAX_IN_FLIGHT_SENDS {
					let _ = reply.send(Response::err(
						ErrorCode::Busy,
						"Too many local send requests are awaiting completion",
					));
					return None;
				}
				if let Err(reason) = state.validate_external_text_send(channel_id, &params.text) {
					let _ = reply.send(Response::err(ErrorCode::Forbidden, reason));
					return None;
				}
				let Some(account_id) = state.user.as_ref().map(|user| user.id) else {
					let _ = reply.send(Response::err(
						ErrorCode::NotAuthenticated,
						"Sign in to Serein first",
					));
					return None;
				};
				let mass_mention = model::has_mass_mention(&params.text);
				let requires_confirmation = !self.auto_send || mass_mention;
				if !requires_confirmation {
					let reply_ref = reply_to.map(Reply::to);
					return match state.prepare_confirmed_text_send(
						channel_id,
						&params.text,
						reply_ref,
					) {
						Some(command) => {
							if let Command::Send { ref nonce, .. } = command {
								self.in_flight_sends.push(InFlightSend {
									nonce: nonce.clone(),
									generation: state.generation,
									account_id,
									channel: channel_id,
									kind: InFlightKind::Send,
									throttled: false,
									deadline: now + POST_CONFIRM_SEND_TIMEOUT,
									reply,
								});
							}
							Some(command)
						}
						None => {
							let _ = reply.send(Response::ok(ResponseData::Send(SendResult {
								account_id: account_id.to_string(),
								channel_id: channel_id.to_string(),
								status: SendStatus::Failed,
								message_id: None,
								detail: Some("Send could not be queued".into()),
								retry_safe: true,
							})));
							None
						}
					};
				}
				if self.pending_confirm.is_some() {
					let _ = reply.send(Response::err(
						ErrorCode::Busy,
						"Another local action is awaiting confirmation",
					));
					return None;
				}
				let destination_label = state.channel(channel_id).map_or_else(
					|| channel_id.to_string(),
					|c| ui::agent_control::channel_label(state, c),
				);
				let prompt_id = self.next_prompt_id;
				self.next_prompt_id = self.next_prompt_id.wrapping_add(1).max(1);
				let timeout =
					Duration::from_millis(params.timeout_ms.unwrap_or(DEFAULT_SEND_TIMEOUT_MS));
				messaging.agent_confirm_prompt = Some(ui::agent_control::AgentConfirmPrompt {
					id: prompt_id,
					generation: state.generation,
					account: account_id,
					channel: channel_id,
					destination_label,
					can_execute: true,
					kind: ui::agent_control::AgentConfirmKind::Send {
						text: params.text.clone(),
						reply_to,
						mass_mention,
					},
				});
				messaging.agent_confirm_decision = None;
				self.pending_confirm = Some(PendingConfirm {
					id: prompt_id,
					generation: state.generation,
					account_id,
					channel: channel_id,
					deadline: now + timeout,
					action: PendingConfirmAction::Send {
						text: params.text,
						reply_to,
						reply,
					},
				});
				if tray_window.hidden {
					tray_window.restore(ctx);
				}
				ctx.request_repaint();
			}
			UiRequest::Forward { params, reply } => {
				if state.auth != AuthState::Authenticated {
					let _ = reply.send(Response::err(
						ErrorCode::NotAuthenticated,
						"Sign in to Serein first",
					));
					return None;
				}
				if connection.is_none() && !state.demo {
					let _ = reply.send(Response::err(
						ErrorCode::NotConnected,
						"Serein is not connected to Discord",
					));
					return None;
				}
				let (Some(from_channel), Some(message_id), Some(to_channel)) = (
					parse_snowflake(&params.from_channel),
					parse_snowflake(&params.message_id),
					parse_snowflake(&params.to_channel),
				) else {
					let _ = reply.send(Response::err(
						ErrorCode::InvalidRequest,
						"Invalid channel or message ID",
					));
					return None;
				};
				if !allowed.contains(&from_channel)
					|| !state.can_read_history(from_channel)
					|| !allowed.contains(&to_channel)
					|| !state.can_view(to_channel)
				{
					let _ = reply.send(Response::err(
						ErrorCode::NotAllowed,
						"Both source and destination conversations must be allowed for local tools",
					));
					return None;
				}
				if self.in_flight_sends.len() >= MAX_IN_FLIGHT_SENDS {
					let _ = reply.send(Response::err(
						ErrorCode::Busy,
						"Too many local send requests are awaiting completion",
					));
					return None;
				}
				if let Err(reason) =
					state.validate_external_forward(from_channel, message_id, to_channel)
				{
					let _ = reply.send(Response::err(ErrorCode::Forbidden, reason));
					return None;
				}
				let Some(account_id) = state.user.as_ref().map(|user| user.id) else {
					let _ = reply.send(Response::err(
						ErrorCode::NotAuthenticated,
						"Sign in to Serein first",
					));
					return None;
				};
				if self.auto_send {
					return match state.prepare_external_forward(
						from_channel,
						message_id,
						to_channel,
					) {
						Some(command) => {
							if let Command::Forward { ref nonce, .. } = command {
								self.in_flight_sends.push(InFlightSend {
									nonce: nonce.clone(),
									generation: state.generation,
									account_id,
									channel: to_channel,
									kind: InFlightKind::Forward {
										from_channel,
										source_message: message_id,
									},
									throttled: false,
									deadline: now + POST_CONFIRM_SEND_TIMEOUT,
									reply,
								});
							}
							Some(command)
						}
						None => {
							let _ =
								reply.send(Response::ok(ResponseData::Forward(ForwardResult {
									account_id: account_id.to_string(),
									from_channel_id: from_channel.to_string(),
									source_message_id: message_id.to_string(),
									to_channel_id: to_channel.to_string(),
									status: SendStatus::Failed,
									message_id: None,
									detail: Some("Forward could not be queued".into()),
									retry_safe: true,
								})));
							None
						}
					};
				}
				if self.pending_confirm.is_some() {
					let _ = reply.send(Response::err(
						ErrorCode::Busy,
						"Another local action is awaiting confirmation",
					));
					return None;
				}
				let source_label = state.channel(from_channel).map_or_else(
					|| from_channel.to_string(),
					|c| ui::agent_control::channel_label(state, c),
				);
				let destination_label = state.channel(to_channel).map_or_else(
					|| to_channel.to_string(),
					|c| ui::agent_control::channel_label(state, c),
				);
				let preview = state
					.message(message_id)
					.filter(|m| m.channel == from_channel && !m.content.trim().is_empty())
					.map(|m| truncate_utf8(&m.content, FORWARD_PREVIEW_MAX_BYTES).0);
				let prompt_id = self.next_prompt_id;
				self.next_prompt_id = self.next_prompt_id.wrapping_add(1).max(1);
				let timeout =
					Duration::from_millis(params.timeout_ms.unwrap_or(DEFAULT_SEND_TIMEOUT_MS));
				messaging.agent_confirm_prompt = Some(ui::agent_control::AgentConfirmPrompt {
					id: prompt_id,
					generation: state.generation,
					account: account_id,
					channel: to_channel,
					destination_label,
					can_execute: true,
					kind: ui::agent_control::AgentConfirmKind::Forward {
						source_channel: from_channel,
						source_label,
						message_id,
						preview,
					},
				});
				messaging.agent_confirm_decision = None;
				self.pending_confirm = Some(PendingConfirm {
					id: prompt_id,
					generation: state.generation,
					account_id,
					channel: to_channel,
					deadline: now + timeout,
					action: PendingConfirmAction::Forward {
						from_channel,
						message_id,
						reply,
					},
				});
				if tray_window.hidden {
					tray_window.restore(ctx);
				}
				ctx.request_repaint();
			}
			UiRequest::CreateThread { params, reply } => {
				let api = connection.and_then(|conn| conn.agent_api.borrow().clone());
				self.handle_create_thread_request(
					params,
					reply,
					now,
					ctx,
					state,
					messaging,
					api,
					tray_window,
					allowed,
				);
			}
			UiRequest::RegisterCreatedThread {
				account_id,
				generation,
				thread,
				permissions,
				reply,
			} => {
				let allowed_now = if state.generation == generation
					&& state.user.as_ref().map(|u| u.id) == Some(account_id)
				{
					let thread_id = thread.id;
					state.register_external_thread(thread, permissions);
					if messaging.agent_control_preferences.set(thread_id, true)
						== model::PreferenceEdit::Changed
					{
						messaging.agent_control_preferences_changed = true;
						allowed.insert(thread_id);
					}
					messaging.agent_control_preferences.allows(thread_id)
				} else {
					false
				};
				let _ = reply.send(allowed_now);
			}
		}
		None
	}

	#[allow(clippy::too_many_arguments)]
	fn handle_create_thread_request(
		&mut self,
		params: CreateThreadParams,
		reply: oneshot::Sender<CreateThreadDispatch>,
		now: Instant,
		ctx: &egui::Context,
		state: &State,
		messaging: &mut ui::MessagingUi,
		api: Option<Arc<DiscordApi>>,
		tray_window: &mut tray_window::State,
		allowed: &BTreeSet<Id>,
	) {
		if state.auth != AuthState::Authenticated {
			let _ = reply.send(CreateThreadDispatch::Immediate(Response::err(
				ErrorCode::NotAuthenticated,
				"Sign in to Serein first",
			)));
			return;
		}
		let Some(api) = api else {
			let _ = reply.send(CreateThreadDispatch::Immediate(Response::err(
				ErrorCode::NotConnected,
				"Serein is not connected to Discord",
			)));
			return;
		};
		let Some(channel_id) = parse_snowflake(&params.channel) else {
			let _ = reply.send(CreateThreadDispatch::Immediate(Response::err(
				ErrorCode::InvalidRequest,
				"Invalid channel ID",
			)));
			return;
		};
		if !allowed.contains(&channel_id) || !state.can_view(channel_id) {
			let _ = reply.send(CreateThreadDispatch::Immediate(Response::err(
				ErrorCode::NotAllowed,
				"Conversation is not allowed for local tools",
			)));
			return;
		}
		let message = match params.message.as_deref() {
			Some(raw) => match parse_snowflake(raw) {
				Some(id) => Some(id),
				None => {
					let _ = reply.send(CreateThreadDispatch::Immediate(Response::err(
						ErrorCode::InvalidRequest,
						"Invalid starter message ID",
					)));
					return;
				}
			},
			None => None,
		};
		let guild = match state.validate_external_thread_create(
			channel_id,
			&params.name,
			message,
			params.private,
		) {
			Ok(guild) => guild,
			Err(reason) => {
				let _ = reply.send(CreateThreadDispatch::Immediate(Response::err(
					ErrorCode::Forbidden,
					reason,
				)));
				return;
			}
		};
		let Some(account_id) = state.user.as_ref().map(|user| user.id) else {
			let _ = reply.send(CreateThreadDispatch::Immediate(Response::err(
				ErrorCode::NotAuthenticated,
				"Sign in to Serein first",
			)));
			return;
		};
		if self.auto_send {
			let _ = reply.send(CreateThreadDispatch::Execute {
				account_id,
				generation: state.generation,
				guild,
				channel: channel_id,
				name: params.name,
				message,
				private: params.private,
				api,
			});
			return;
		}
		if self.pending_confirm.is_some() {
			let _ = reply.send(CreateThreadDispatch::Immediate(Response::err(
				ErrorCode::Busy,
				"Another local action is awaiting confirmation",
			)));
			return;
		}
		let destination_label = state.channel(channel_id).map_or_else(
			|| channel_id.to_string(),
			|c| ui::agent_control::channel_label(state, c),
		);
		let prompt_id = self.next_prompt_id;
		self.next_prompt_id = self.next_prompt_id.wrapping_add(1).max(1);
		let timeout = Duration::from_millis(params.timeout_ms.unwrap_or(DEFAULT_SEND_TIMEOUT_MS));
		messaging.agent_confirm_prompt = Some(ui::agent_control::AgentConfirmPrompt {
			id: prompt_id,
			generation: state.generation,
			account: account_id,
			channel: channel_id,
			destination_label,
			can_execute: true,
			kind: ui::agent_control::AgentConfirmKind::CreateThread {
				name: params.name.clone(),
				starter_message: message,
				private: params.private,
			},
		});
		messaging.agent_confirm_decision = None;
		self.pending_confirm = Some(PendingConfirm {
			id: prompt_id,
			generation: state.generation,
			account_id,
			channel: channel_id,
			deadline: now + timeout,
			action: PendingConfirmAction::CreateThread {
				guild,
				name: params.name,
				message,
				private: params.private,
				api,
				reply,
			},
		});
		if tray_window.hidden {
			tray_window.restore(ctx);
		}
		ctx.request_repaint();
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

fn map_create_thread_error(failure: Failure) -> (CreateThreadStatus, String, bool) {
	match failure {
		Failure::RateLimited => (CreateThreadStatus::Throttled, failure.label().into(), false),
		Failure::Ambiguous | Failure::Network => {
			(CreateThreadStatus::Unknown, failure.label().into(), false)
		}
		Failure::Forbidden => (CreateThreadStatus::Failed, failure.label().into(), true),
		other => (CreateThreadStatus::Failed, other.label().into(), false),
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
			parent_id: channel.parent_id.map(|id| id.to_string()),
			name: display_name,
			kind: channel.kind,
			is_dm,
			last_message_id: channel.last_message.map(|id| id.to_string()),
			can_read_history: state.can_read_history(channel.id),
			can_send: state.can_send_to(channel.id),
			can_create_thread: state.can_create_thread(channel.id),
			can_create_private_thread: state.can_create_private_thread(channel.id),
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
		Method::Forward(params) => {
			let (tx, rx) = oneshot::channel();
			if req_tx
				.try_send(UiRequest::Forward { params, reply: tx })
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
		Method::CreateThread(params) => {
			let (tx, rx) = oneshot::channel();
			if req_tx
				.try_send(UiRequest::CreateThread { params, reply: tx })
				.is_err()
			{
				Response::err(ErrorCode::Busy, "Serein IPC queue is full")
			} else {
				wake.request_repaint();
				let selected = tokio::select! {
					result = rx => result.ok(),
					_ = read_peer_eof(&mut reader) => None,
				};
				let Some(dispatch) = selected else {
					return;
				};
				match dispatch {
					CreateThreadDispatch::Immediate(resp) => resp,
					CreateThreadDispatch::Execute {
						account_id,
						generation,
						guild,
						channel,
						name,
						message,
						private,
						api,
					} => match api
						.create_thread(guild, channel, name, message, private)
						.await
					{
						Ok((thread, permissions)) => {
							let thread_id = thread.id.to_string();
							let thread_name = thread.name.clone();
							let is_private = thread.kind == 12;
							let (reg_tx, reg_rx) = oneshot::channel();
							let allowed = if req_tx
								.try_send(UiRequest::RegisterCreatedThread {
									account_id,
									generation,
									thread,
									permissions,
									reply: reg_tx,
								})
								.is_ok()
							{
								wake.request_repaint();
								matches!(
									tokio::time::timeout(Duration::from_secs(5), reg_rx).await,
									Ok(Ok(true))
								)
							} else {
								false
							};
							Response::ok(ResponseData::CreateThread(CreateThreadResult {
								account_id: account_id.to_string(),
								channel_id: channel.to_string(),
								status: CreateThreadStatus::Created,
								thread_id: Some(thread_id),
								thread_name: Some(thread_name),
								private: is_private,
								allowed,
								detail: None,
								retry_safe: false,
							}))
						}
						Err(failure) => {
							let (status, detail, retry_safe) = map_create_thread_error(failure);
							Response::ok(ResponseData::CreateThread(CreateThreadResult {
								account_id: account_id.to_string(),
								channel_id: channel.to_string(),
								status,
								thread_id: None,
								thread_name: None,
								private,
								allowed: false,
								detail: Some(detail),
								retry_safe,
							}))
						}
					},
				}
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
					kind: InFlightKind::Send,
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

	#[test]
	fn direct_send_skips_modal_except_mass_mentions() {
		let mut state = test_support::demo_state();
		state.auth = AuthState::Authenticated;
		state.demo = true;
		let channel_id = state
			.channels
			.iter()
			.find(|c| c.supports_text() && state.can_send_to(c.id))
			.unwrap()
			.id;

		let ctx = egui::Context::default();
		let mut messaging = ui::MessagingUi::default();
		let mut tray = tray_window::State::default();
		let mut controller = Controller::new(Err(std::io::Error::other("unused")));
		controller.auto_send = true;
		let mut allowed = BTreeSet::from([channel_id]);

		let (tx1, _rx1) = oneshot::channel();
		let cmd = controller.handle_ui_request(
			UiRequest::Send {
				params: SendParams {
					channel: channel_id.to_string(),
					text: "hello <@42> **markdown**".into(),
					reply_to: None,
					timeout_ms: Some(DEFAULT_SEND_TIMEOUT_MS),
				},
				reply: tx1,
			},
			Instant::now(),
			&ctx,
			&mut state,
			&mut messaging,
			None,
			&mut tray,
			&mut allowed,
		);
		assert!(matches!(cmd, Some(Command::Send { channel, .. }) if channel == channel_id));
		assert!(messaging.agent_confirm_prompt.is_none());
		assert!(controller.pending_confirm.is_none());
		assert_eq!(controller.in_flight_sends.len(), 1);

		for mass in ["ping @everyone", "heads up @here"] {
			let (tx, _rx) = oneshot::channel();
			let cmd = controller.handle_ui_request(
				UiRequest::Send {
					params: SendParams {
						channel: channel_id.to_string(),
						text: mass.into(),
						reply_to: None,
						timeout_ms: Some(DEFAULT_SEND_TIMEOUT_MS),
					},
					reply: tx,
				},
				Instant::now(),
				&ctx,
				&mut state,
				&mut messaging,
				None,
				&mut tray,
				&mut allowed,
			);
			assert!(cmd.is_none());
			assert!(matches!(
				messaging.agent_confirm_prompt.as_ref().map(|p| &p.kind),
				Some(ui::agent_control::AgentConfirmKind::Send {
					mass_mention: true,
					..
				})
			));
			controller.pending_confirm = None;
			messaging.agent_confirm_prompt = None;
		}
	}

	#[test]
	fn thread_create_respects_auto_send_and_auto_allowlists_created_thread() {
		let mut state = test_support::demo_state();
		state.auth = AuthState::Authenticated;
		state.gateway_connected = true;
		let parent = state
			.channels
			.iter()
			.find(|c| c.guild.is_some() && c.kind == 0 && state.can_create_thread(c.id))
			.expect("demo guild text channel with CREATE_PUBLIC_THREADS")
			.clone();
		let parent_id = parent.id;
		let account_id = state.user.as_ref().unwrap().id;
		let secret =
			client_core::auth::SessionSecret::from_owner_input("synthetic-test-token-value".into())
				.unwrap();
		let api = Arc::new(DiscordApi::new(Arc::new(secret)).unwrap());

		let ctx = egui::Context::default();
		let mut messaging = ui::MessagingUi::default();
		let mut tray = tray_window::State::default();
		let mut controller = Controller::new(Err(std::io::Error::other("unused")));
		let mut allowed = BTreeSet::from([parent_id]);
		let params = CreateThreadParams {
			channel: parent_id.to_string(),
			name: "Agent discussion".into(),
			message: None,
			private: false,
			timeout_ms: Some(DEFAULT_SEND_TIMEOUT_MS),
		};

		// auto_send = false opens the in-app confirmation modal.
		let (tx1, _rx1) = oneshot::channel();
		controller.handle_create_thread_request(
			params.clone(),
			tx1,
			Instant::now(),
			&ctx,
			&state,
			&mut messaging,
			Some(api.clone()),
			&mut tray,
			&allowed,
		);
		assert!(matches!(
			messaging.agent_confirm_prompt.as_ref().map(|p| &p.kind),
			Some(ui::agent_control::AgentConfirmKind::CreateThread { private: false, .. })
		));
		controller.pending_confirm = None;
		messaging.agent_confirm_prompt = None;

		// auto_send = true skips the confirmation modal and executes immediately.
		controller.auto_send = true;
		let (tx2, mut rx2) = oneshot::channel();
		controller.handle_create_thread_request(
			params,
			tx2,
			Instant::now(),
			&ctx,
			&state,
			&mut messaging,
			Some(api),
			&mut tray,
			&allowed,
		);
		assert!(messaging.agent_confirm_prompt.is_none());
		assert!(matches!(
			rx2.try_recv().unwrap(),
			CreateThreadDispatch::Execute { channel, .. } if channel == parent_id
		));

		// RegisterCreatedThread inserts into State and auto-allowlists.
		let mut thread = parent.clone();
		thread.id = Id(900_001);
		thread.parent_id = Some(parent_id);
		thread.kind = 11;
		thread.name = "Agent discussion".into();
		let (reg_tx, mut reg_rx) = oneshot::channel();
		controller.handle_ui_request(
			UiRequest::RegisterCreatedThread {
				account_id,
				generation: state.generation,
				thread,
				permissions: None,
				reply: reg_tx,
			},
			Instant::now(),
			&ctx,
			&mut state,
			&mut messaging,
			None,
			&mut tray,
			&mut allowed,
		);
		assert!(reg_rx.try_recv().unwrap());
		assert!(state.channel(Id(900_001)).is_some());
		assert!(messaging.agent_control_preferences.allows(Id(900_001)));
		assert!(messaging.agent_control_preferences_changed);
		assert!(allowed.contains(&Id(900_001)));

		// When the allowlist is full (128), registration still succeeds with allowed = false.
		messaging.agent_control_preferences.clear();
		for idx in 1..=model::AgentControlPreferences::MAX_ALLOWED_CHANNELS as u64 {
			messaging.agent_control_preferences.set(Id(idx), true);
		}
		let mut thread2 = parent;
		thread2.id = Id(900_002);
		thread2.parent_id = Some(parent_id);
		thread2.kind = 11;
		thread2.name = "Overflow thread".into();
		let (reg_tx2, mut reg_rx2) = oneshot::channel();
		controller.handle_ui_request(
			UiRequest::RegisterCreatedThread {
				account_id,
				generation: state.generation,
				thread: thread2,
				permissions: None,
				reply: reg_tx2,
			},
			Instant::now(),
			&ctx,
			&mut state,
			&mut messaging,
			None,
			&mut tray,
			&mut allowed,
		);
		assert!(!reg_rx2.try_recv().unwrap());
		assert!(state.channel(Id(900_002)).is_some());
		assert!(!messaging.agent_control_preferences.allows(Id(900_002)));
	}

	#[test]
	fn forward_enforces_both_allowlists_confirmation_and_completion() {
		let mut state = test_support::demo_state();
		state.auth = AuthState::Authenticated;
		state.demo = true;
		let channels: Vec<Id> = state
			.channels
			.iter()
			.filter(|c| {
				c.supports_text() && state.can_read_history(c.id) && state.can_send_to(c.id)
			})
			.map(|c| c.id)
			.take(2)
			.collect();
		let (from_channel, to_channel) = (channels[0], channels[1]);
		let source_message = Id(555);
		let ctx = egui::Context::default();
		let mut messaging = ui::MessagingUi::default();
		let mut tray = tray_window::State::default();
		let mut controller = Controller::new(Err(std::io::Error::other("unused")));
		controller.enabled = true;

		let make_req = |reply| UiRequest::Forward {
			params: ForwardParams {
				from_channel: from_channel.to_string(),
				message_id: source_message.to_string(),
				to_channel: to_channel.to_string(),
				timeout_ms: Some(DEFAULT_SEND_TIMEOUT_MS),
			},
			reply,
		};

		// Only source or only destination allowed must fail with NotAllowed.
		for partial in [BTreeSet::from([from_channel]), BTreeSet::from([to_channel])] {
			let mut allowed = partial;
			let (tx, mut rx) = oneshot::channel();
			let cmd = controller.handle_ui_request(
				make_req(tx),
				Instant::now(),
				&ctx,
				&mut state,
				&mut messaging,
				None,
				&mut tray,
				&mut allowed,
			);
			assert!(cmd.is_none());
			assert_eq!(
				rx.try_recv().unwrap().error.unwrap().code,
				ErrorCode::NotAllowed
			);
		}

		// Both allowed with auto_send = false opens Forward modal; revoking source rejects with NotAllowed.
		let both = BTreeSet::from([from_channel, to_channel]);
		let (tx1, mut rx1) = oneshot::channel();
		let cmd = controller.handle_ui_request(
			make_req(tx1),
			Instant::now(),
			&ctx,
			&mut state,
			&mut messaging,
			None,
			&mut tray,
			&mut both.clone(),
		);
		assert!(cmd.is_none());
		assert!(matches!(
			messaging.agent_confirm_prompt.as_ref().map(|p| &p.kind),
			Some(ui::agent_control::AgentConfirmKind::Forward {
				source_channel,
				message_id,
				..
			}) if *source_channel == from_channel && *message_id == source_message
		));
		let only_dest = BTreeSet::from([to_channel]);
		controller.step_pending_confirm(
			Instant::now(),
			&ctx,
			&mut state,
			&mut messaging,
			&only_dest,
		);
		assert_eq!(
			rx1.try_recv().unwrap().error.unwrap().code,
			ErrorCode::NotAllowed
		);

		// Cancel decision produces RejectedByUser on ForwardResult.
		let (tx2, mut rx2) = oneshot::channel();
		controller.handle_ui_request(
			make_req(tx2),
			Instant::now(),
			&ctx,
			&mut state,
			&mut messaging,
			None,
			&mut tray,
			&mut both.clone(),
		);
		let prompt_id = messaging.agent_confirm_prompt.as_ref().unwrap().id;
		messaging.agent_confirm_decision =
			Some(ui::agent_control::AgentConfirmDecision::Cancel(prompt_id));
		controller.step_pending_confirm(Instant::now(), &ctx, &mut state, &mut messaging, &both);
		let ResponseData::Forward(cancelled) = rx2.try_recv().unwrap().result.unwrap() else {
			panic!("expected forward result");
		};
		assert_eq!(cancelled.status, SendStatus::RejectedByUser);
		assert!(cancelled.retry_safe);

		// auto_send = true emits Command::Forward directly and resolves ForwardResult on completion.
		controller.auto_send = true;
		let (tx3, mut rx3) = oneshot::channel();
		let cmd = controller.handle_ui_request(
			make_req(tx3),
			Instant::now(),
			&ctx,
			&mut state,
			&mut messaging,
			None,
			&mut tray,
			&mut both.clone(),
		);
		let Some(Command::Forward {
			source,
			message,
			channel,
			nonce,
			..
		}) = cmd
		else {
			panic!("expected Command::Forward");
		};
		assert_eq!(
			(source, message, channel),
			(from_channel, source_message, to_channel)
		);
		assert!(messaging.agent_confirm_prompt.is_none());
		controller.observe_event(
			&state,
			&Event::SendResult {
				nonce,
				result: Ok(sample_message(
					888,
					to_channel.0,
					state.user.as_ref().unwrap().id.0,
					None,
				)),
			},
		);
		let ResponseData::Forward(sent) = rx3.try_recv().unwrap().result.unwrap() else {
			panic!("expected forward result");
		};
		assert_eq!(sent.status, SendStatus::Sent);
		assert_eq!(sent.from_channel_id, from_channel.to_string());
		assert_eq!(sent.source_message_id, source_message.to_string());
		assert_eq!(sent.to_channel_id, to_channel.to_string());
		assert_eq!(sent.message_id.as_deref(), Some("888"));
		assert!(!sent.retry_safe);
	}
}
