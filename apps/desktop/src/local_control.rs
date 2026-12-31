//! Desktop host for the opt-in local agent control IPC socket (`serein-ctl`).
//! All `State` reads and send confirmations run inside `Desktop::logic()` so hidden
//! tray windows stay responsive within eframe's 100-250 ms logic interval.

use crate::{
	connection::{AgentLiveEvent, Connection},
	tray_window,
};
use agent_ipc::{
	AccountInfo, AttachmentItem, ChannelFilter, ChannelInfo, ChannelsParams, ChannelsResult,
	CreateThreadParams, CreateThreadResult, CreateThreadStatus, DEFAULT_CHANNELS_LIMIT,
	DEFAULT_INBOX_LIMIT, DEFAULT_MESSAGES_LIMIT, DEFAULT_WAIT_TIMEOUT_MS, DownloadAttachmentParams,
	DownloadAttachmentResult, Endpoint, ErrorCode, ForwardParams, ForwardResult, InboxEntry,
	InboxParams, InboxResult, MAX_AGENT_ATTACHMENT_BYTES, MAX_ATTACHMENT_CHUNK_BYTES,
	MAX_RESPONSE_BYTES, MessageItem, MessageSource, MessagesParams, MessagesResult, Method,
	Request, Response, ResponseData, SendParams, SendResult, SendStatus, StatusResult, WaitEvent,
	WaitEventKind, WaitParams, WaitResult, parse_snowflake, read_frame, truncate_utf8,
	write_binary_chunk, write_binary_eof, write_frame,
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
	collections::{BTreeMap, BTreeSet},
	sync::Arc,
	time::{Duration, Instant},
};
use tokio::{
	io::{AsyncReadExt, AsyncWrite},
	runtime::Handle,
	sync::{Semaphore, broadcast, mpsc, oneshot, watch},
	task::JoinHandle,
};

const MAX_CLIENTS: usize = 8;
const MAX_AGENT_DOWNLOADS: usize = 2;
const DOWNLOAD_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const REQUEST_QUEUE: usize = 16;
const REQUEST_READ_TIMEOUT: Duration = Duration::from_secs(5);
const POST_CONFIRM_SEND_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_IN_FLIGHT_SENDS: usize = 8;
const MAX_STAGED_THREAD_CREATES: usize = 4;
const MAX_WAIT_EVENTS: usize = 128;
const MAX_WAIT_TARGETS: usize = 4_096;
const RESPONSE_BUDGET_SLACK: usize = 8 * 1024;
const PREVIEW_MAX_BYTES: usize = 200;
const FORWARD_PREVIEW_MAX_BYTES: usize = 500;
const ALERT_TITLE_BYTES: usize = 256;
const ALERT_BODY_BYTES: usize = 512;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DraftAlert {
	pub channel: Id,
	pub title: String,
	pub body: String,
}

#[derive(Default)]
pub struct PumpOutput {
	pub commands: Vec<Command>,
	pub alerts: Vec<DraftAlert>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct AllowPolicy {
	allow_all: bool,
	allowed_channels: BTreeSet<Id>,
}

impl AllowPolicy {
	fn from_preferences(prefs: &model::AgentControlPreferences) -> Self {
		Self {
			allow_all: prefs.allow_all,
			allowed_channels: prefs.allowed_channels.iter().copied().collect(),
		}
	}

	fn thread_parent(state: &State, channel_id: Id) -> Option<Id> {
		let channel = state.channel(channel_id)?;
		if !channel.is_thread() {
			return None;
		}
		let parent_id = channel.parent_id?;
		state
			.channel(parent_id)
			.filter(|parent| parent.guild == channel.guild && parent.can_host_threads())
			.map(|parent| parent.id)
	}

	fn allows(&self, state: &State, channel_id: Id) -> bool {
		channel_id.0 != 0
			&& (self.allow_all
				|| self.allowed_channels.contains(&channel_id)
				|| Self::thread_parent(state, channel_id)
					.is_some_and(|parent| self.allowed_channels.contains(&parent)))
	}
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct SessionSnapshot {
	enabled: bool,
	generation: u64,
	account_id: Option<Id>,
	allow_all: bool,
	allowed_channels: Arc<BTreeSet<Id>>,
}

impl SessionSnapshot {
	fn allows(&self, generation: u64, account_id: Id, channel: Id, parent: Option<Id>) -> bool {
		self.enabled
			&& self.generation == generation
			&& self.account_id == Some(account_id)
			&& (self.allow_all
				|| self.allowed_channels.contains(&channel)
				|| parent.is_some_and(|p| self.allowed_channels.contains(&p)))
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
	DownloadAttachment {
		params: DownloadAttachmentParams,
		reply: oneshot::Sender<DownloadDispatch>,
	},
	RegisterCreatedThread {
		account_id: Id,
		generation: u64,
		thread: model::Channel,
		permissions: Option<model::permissions::Channel>,
		reply: oneshot::Sender<bool>,
	},
	StagedThreadOutcome {
		account_id: Id,
		generation: u64,
		result: Result<String, String>,
	},
}

enum MessagesDispatch {
	Immediate(Response),
	Fetch {
		account_id: Id,
		generation: u64,
		channel: Id,
		parent: Option<Id>,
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

enum DownloadDispatch {
	Immediate(Response),
	Stream {
		account_id: Id,
		generation: u64,
		channel: Id,
		parent: Option<Id>,
		message_id: Id,
		attachment_id: Id,
		max_bytes: u64,
		cached: Option<model::Attachment>,
		api: Arc<DiscordApi>,
	},
}

enum WaitDispatch {
	Immediate(Response),
	Stream {
		account_id: Id,
		generation: u64,
		targets: BTreeMap<Id, Option<Id>>,
		watched_parents: BTreeSet<Id>,
		watch_all: bool,
		single_scope: bool,
		after: Option<Id>,
		mentions_only: bool,
		timeout: Duration,
		catch_up_passive: Vec<(Id, Id)>,
		api: Option<Arc<DiscordApi>>,
		events: broadcast::Receiver<AgentLiveEvent>,
	},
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
	next_draft_id: u64,
	staged_thread_permits: Arc<Semaphore>,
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
			next_draft_id: 1,
			staged_thread_permits: Arc::new(Semaphore::new(MAX_STAGED_THREAD_CREATES)),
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
		messaging.agent_staged_drafts.clear();
		messaging.agent_draft_action = None;
	}

	/// Resolve all in-flight requests and clear staged drafts when the Discord connection stops.
	pub fn on_connection_stopped(&mut self, messaging: &mut ui::MessagingUi) {
		self.storage_error = None;
		messaging.agent_staged_drafts.clear();
		messaging.agent_draft_action = None;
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
		allowed: &AllowPolicy,
	) {
		let next_snapshot = SessionSnapshot {
			enabled: self.enabled && self.listener.is_some(),
			generation,
			account_id,
			allow_all: allowed.allow_all,
			allowed_channels: Arc::new(allowed.allowed_channels.clone()),
		};
		self.session_tx.send_if_modified(|current| {
			if current.enabled == next_snapshot.enabled
				&& current.generation == next_snapshot.generation
				&& current.account_id == next_snapshot.account_id
				&& current.allow_all == next_snapshot.allow_all
				&& *current.allowed_channels == *next_snapshot.allowed_channels
			{
				false
			} else {
				*current = next_snapshot;
				true
			}
		});
	}

	/// Drain IPC requests, update listener state, and advance staged agent drafts.
	/// Returns commands to dispatch through the normal desktop pipeline plus OS draft alerts.
	pub fn pump(
		&mut self,
		runtime: &Handle,
		ctx: &egui::Context,
		state: &mut State,
		messaging: &mut ui::MessagingUi,
		connection: Option<&Connection>,
		tray_window: &tray_window::State,
	) -> PumpOutput {
		let mut output = PumpOutput::default();
		let allowed = AllowPolicy::from_preferences(&messaging.agent_control_preferences);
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

		// Keep Gateway guild subscriptions aligned with watched conversations (bounded).
		if let Some(conn) = connection {
			let watched =
				compute_watched_guilds(self.enabled && self.listener.is_some(), state, &allowed);
			conn.agent_watched_guilds.send_if_modified(|current| {
				if *current == watched {
					false
				} else {
					*current = watched;
					true
				}
			});
		}

		// Publish updated session snapshot to background wait/messages tasks.
		self.publish_session_snapshot(state.generation, account_id, &allowed);

		// Prune, revalidate, and act on staged agent drafts.
		if let Some(cmd) =
			self.step_staged_drafts(runtime, ctx, state, messaging, connection, &allowed)
		{
			output.commands.push(cmd);
		}

		// Expire or invalidate in-flight direct sends.
		let now = Instant::now();
		self.step_in_flight_sends(now, ctx, state);

		// Drain incoming IPC requests (bounded per frame).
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
				&allowed,
				&mut output.alerts,
			) {
				output.commands.push(cmd);
			}
		}

		output
	}

	#[allow(clippy::too_many_arguments)]
	fn stage_draft(
		&mut self,
		ctx: &egui::Context,
		state: &State,
		messaging: &mut ui::MessagingUi,
		tray_window: &tray_window::State,
		account_id: Id,
		channel: Id,
		kind: ui::agent_control::AgentDraftKind,
		alerts: &mut Vec<DraftAlert>,
	) -> bool {
		if messaging.agent_staged_drafts.len() >= ui::agent_control::MAX_STAGED_DRAFTS {
			return false;
		}
		let destination_label = state.channel(channel).map_or_else(
			|| channel.to_string(),
			|c| ui::agent_control::channel_label(state, c),
		);
		let draft_id = self.next_draft_id;
		self.next_draft_id = self.next_draft_id.wrapping_add(1).max(1);
		let draft = ui::agent_control::AgentStagedDraft {
			id: draft_id,
			generation: state.generation,
			account: account_id,
			channel,
			destination_label,
			can_execute: true,
			kind,
		};
		if !is_channel_visible(ctx, state, messaging, tray_window, channel) {
			alerts.push(build_staged_alert(&draft));
		}
		messaging.agent_staged_drafts.push(draft);
		ctx.request_repaint();
		true
	}

	fn step_staged_drafts(
		&mut self,
		runtime: &Handle,
		ctx: &egui::Context,
		state: &mut State,
		messaging: &mut ui::MessagingUi,
		connection: Option<&Connection>,
		allowed: &AllowPolicy,
	) -> Option<Command> {
		if !self.enabled || state.auth != AuthState::Authenticated {
			messaging.agent_staged_drafts.clear();
			messaging.agent_draft_action = None;
			return None;
		}
		let current_account = state.user.as_ref().map(|user| user.id);
		messaging.agent_staged_drafts.retain(|draft| {
			let source_allowed = match &draft.kind {
				ui::agent_control::AgentDraftKind::Forward { source_channel, .. } => {
					allowed.allows(state, *source_channel)
				}
				_ => true,
			};
			draft.generation == state.generation
				&& current_account == Some(draft.account)
				&& allowed.allows(state, draft.channel)
				&& source_allowed
		});

		let has_transport = connection.is_some() || state.demo;
		let has_api = connection.is_some();
		for draft in &mut messaging.agent_staged_drafts {
			draft.can_execute = match &mut draft.kind {
				ui::agent_control::AgentDraftKind::Send {
					text, mass_mention, ..
				} => {
					*mass_mention = model::has_mass_mention(text);
					has_transport
						&& state
							.validate_external_text_send(draft.channel, text)
							.is_ok()
				}
				ui::agent_control::AgentDraftKind::Forward {
					source_channel,
					message_id,
					..
				} => {
					has_transport
						&& state
							.validate_external_forward(*source_channel, *message_id, draft.channel)
							.is_ok()
				}
				ui::agent_control::AgentDraftKind::CreateThread {
					name,
					starter_message,
					private,
					..
				} => {
					has_api
						&& state
							.validate_external_thread_create(
								draft.channel,
								name,
								*starter_message,
								*private,
							)
							.is_ok()
				}
			};
		}

		let action = messaging.agent_draft_action.take()?;
		match action {
			ui::agent_control::AgentDraftAction::Dismiss(id) => {
				messaging.agent_staged_drafts.retain(|draft| draft.id != id);
				None
			}
			ui::agent_control::AgentDraftAction::Send(id) => {
				let index = messaging
					.agent_staged_drafts
					.iter()
					.position(|draft| draft.id == id)?;
				let channel = messaging.agent_staged_drafts[index].channel;
				if !allowed.allows(state, channel) {
					messaging.agent_staged_drafts.remove(index);
					return None;
				}
				match &messaging.agent_staged_drafts[index].kind {
					ui::agent_control::AgentDraftKind::Send { text, reply_to, .. } => {
						if let Err(reason) = state.validate_external_text_send(channel, text) {
							messaging.toasts.push(ui::design::Level::Error, reason);
							return None;
						}
						let text = text.clone();
						let reply_ref = (*reply_to).map(Reply::to);
						match state.prepare_confirmed_text_send(channel, &text, reply_ref) {
							Some(command) => {
								messaging.agent_staged_drafts.remove(index);
								Some(command)
							}
							None => {
								messaging
									.toasts
									.push(ui::design::Level::Error, "Send could not be queued");
								None
							}
						}
					}
					ui::agent_control::AgentDraftKind::Forward {
						source_channel,
						message_id,
						..
					} => {
						let (source_channel, message_id) = (*source_channel, *message_id);
						if !allowed.allows(state, source_channel) {
							messaging.agent_staged_drafts.remove(index);
							return None;
						}
						if let Err(reason) =
							state.validate_external_forward(source_channel, message_id, channel)
						{
							messaging.toasts.push(ui::design::Level::Error, reason);
							return None;
						}
						match state.prepare_external_forward(source_channel, message_id, channel) {
							Some(command) => {
								messaging.agent_staged_drafts.remove(index);
								Some(command)
							}
							None => {
								messaging
									.toasts
									.push(ui::design::Level::Error, "Forward could not be queued");
								None
							}
						}
					}
					ui::agent_control::AgentDraftKind::CreateThread {
						name,
						starter_message,
						private,
						..
					} => {
						let (name, starter_message, private) =
							(name.clone(), *starter_message, *private);
						let guild = match state.validate_external_thread_create(
							channel,
							&name,
							starter_message,
							private,
						) {
							Ok(guild) => guild,
							Err(reason) => {
								messaging.toasts.push(ui::design::Level::Error, reason);
								return None;
							}
						};
						let Some(api) = connection.and_then(|conn| conn.agent_api.borrow().clone())
						else {
							messaging.toasts.push(
								ui::design::Level::Error,
								"Serein is not connected to Discord",
							);
							return None;
						};
						let Ok(permit) = self.staged_thread_permits.clone().try_acquire_owned()
						else {
							messaging.toasts.push(
								ui::design::Level::Error,
								"Too many thread creations are in progress",
							);
							return None;
						};
						let account_id = messaging.agent_staged_drafts[index].account;
						let generation = messaging.agent_staged_drafts[index].generation;
						messaging.agent_staged_drafts.remove(index);
						let req_tx = self.req_tx.clone();
						let wake = ctx.clone();
						runtime.spawn(async move {
							let _permit = permit;
							let result = match api
								.create_thread(guild, channel, name, starter_message, private)
								.await
							{
								Ok((thread, permissions)) => {
									let thread_name = thread.name.clone();
									let (reg_tx, reg_rx) = oneshot::channel();
									if req_tx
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
										let _ =
											tokio::time::timeout(Duration::from_secs(5), reg_rx)
												.await;
									}
									Ok(thread_name)
								}
								Err(failure) => Err(map_create_thread_error(failure).1),
							};
							let _ = req_tx.try_send(UiRequest::StagedThreadOutcome {
								account_id,
								generation,
								result,
							});
							wake.request_repaint();
						});
						None
					}
				}
			}
			ui::agent_control::AgentDraftAction::OpenChannel(_)
			| ui::agent_control::AgentDraftAction::JumpToMessage(_) => None,
		}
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
}

fn compute_watched_guilds(enabled: bool, state: &State, allowed: &AllowPolicy) -> BTreeSet<Id> {
	let mut guilds = BTreeSet::new();
	if !enabled || state.auth != AuthState::Authenticated {
		return guilds;
	}
	for &channel_id in &allowed.allowed_channels {
		if guilds.len() >= discord_gateway::MAX_WATCHED_GUILDS {
			break;
		}
		if let Some(channel) = state.channel(channel_id)
			&& state.can_view(channel_id)
			&& let Some(guild) = channel.guild
		{
			guilds.insert(guild);
		}
	}
	if allowed.allow_all {
		if guilds.len() < discord_gateway::MAX_WATCHED_GUILDS
			&& let Some(selected) = state.selected
			&& let Some(channel) = state.channel(selected)
			&& state.can_view(selected)
			&& let Some(guild) = channel.guild
		{
			guilds.insert(guild);
		}
		for guild in &state.guilds {
			if guilds.len() >= discord_gateway::MAX_WATCHED_GUILDS {
				break;
			}
			let has_viewable = state.channels.iter().any(|c| {
				c.guild == Some(guild.id)
					&& (c.supports_text() || c.is_forum_like())
					&& state.can_view(c.id)
			});
			if has_viewable {
				guilds.insert(guild.id);
			}
		}
	}
	guilds
}

impl Controller {
	#[allow(clippy::too_many_arguments)]
	fn handle_ui_request(
		&mut self,
		request: UiRequest,
		now: Instant,
		ctx: &egui::Context,
		state: &mut State,
		messaging: &mut ui::MessagingUi,
		connection: Option<&Connection>,
		tray_window: &tray_window::State,
		allowed: &AllowPolicy,
		alerts: &mut Vec<DraftAlert>,
	) -> Option<Command> {
		match request {
			UiRequest::Status { reply } => {
				let connected = state.gateway_connected || state.demo;
				let authenticated = state.auth == AuthState::Authenticated;
				let account = state.user.as_ref().map(|user| AccountInfo {
					id: user.id.to_string(),
					name: user.name.clone(),
				});
				let allowed_count = if authenticated {
					state
						.channels
						.iter()
						.filter(|c| {
							c.supports_text() && state.can_view(c.id) && allowed.allows(state, c.id)
						})
						.count()
				} else {
					0
				};
				let staged_count = messaging.agent_staged_drafts.len();
				let _ = reply.send(Response::ok(ResponseData::Status(StatusResult {
					protocol_version: agent_ipc::PROTOCOL_VERSION,
					connected,
					authenticated,
					demo: state.demo,
					account,
					allowed_channel_count: allowed_count,
					allow_all: authenticated && allowed.allow_all,
					socket: self.endpoint_label.clone(),
					pending_send_confirmation: staged_count > 0,
					staged_draft_count: staged_count,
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
				if !allowed.allows(state, channel_id) || !state.can_view(channel_id) {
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
				let requires_review = !self.auto_send || mass_mention;
				if !requires_review {
					if self.in_flight_sends.len() >= MAX_IN_FLIGHT_SENDS {
						let _ = reply.send(Response::err(
							ErrorCode::Busy,
							"Too many local send requests are awaiting completion",
						));
						return None;
					}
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
				if self.stage_draft(
					ctx,
					state,
					messaging,
					tray_window,
					account_id,
					channel_id,
					ui::agent_control::AgentDraftKind::Send {
						text: params.text,
						reply_to,
						mass_mention,
					},
					alerts,
				) {
					let _ = reply.send(Response::ok(ResponseData::Send(SendResult {
						account_id: account_id.to_string(),
						channel_id: channel_id.to_string(),
						status: SendStatus::Staged,
						message_id: None,
						detail: Some("Staged as draft in Serein".into()),
						retry_safe: false,
					})));
				} else {
					let _ = reply.send(Response::err(
						ErrorCode::Busy,
						"Too many staged agent drafts awaiting review",
					));
				}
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
				if !allowed.allows(state, from_channel)
					|| !state.can_read_history(from_channel)
					|| !allowed.allows(state, to_channel)
					|| !state.can_view(to_channel)
				{
					let _ = reply.send(Response::err(
						ErrorCode::NotAllowed,
						"Both source and destination conversations must be allowed for local tools",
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
					if self.in_flight_sends.len() >= MAX_IN_FLIGHT_SENDS {
						let _ = reply.send(Response::err(
							ErrorCode::Busy,
							"Too many local send requests are awaiting completion",
						));
						return None;
					}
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
				let source_label = state.channel(from_channel).map_or_else(
					|| from_channel.to_string(),
					|c| ui::agent_control::channel_label(state, c),
				);
				let preview = state
					.message(message_id)
					.filter(|m| m.channel == from_channel && !m.content.trim().is_empty())
					.map(|m| truncate_utf8(&m.content, FORWARD_PREVIEW_MAX_BYTES).0);
				if self.stage_draft(
					ctx,
					state,
					messaging,
					tray_window,
					account_id,
					to_channel,
					ui::agent_control::AgentDraftKind::Forward {
						source_channel: from_channel,
						source_label,
						message_id,
						preview,
					},
					alerts,
				) {
					let _ = reply.send(Response::ok(ResponseData::Forward(ForwardResult {
						account_id: account_id.to_string(),
						from_channel_id: from_channel.to_string(),
						source_message_id: message_id.to_string(),
						to_channel_id: to_channel.to_string(),
						status: SendStatus::Staged,
						message_id: None,
						detail: Some("Staged as draft in Serein".into()),
						retry_safe: false,
					})));
				} else {
					let _ = reply.send(Response::err(
						ErrorCode::Busy,
						"Too many staged agent drafts awaiting review",
					));
				}
			}
			UiRequest::CreateThread { params, reply } => {
				let api = connection.and_then(|conn| conn.agent_api.borrow().clone());
				self.handle_create_thread_request(
					params,
					reply,
					ctx,
					state,
					messaging,
					api,
					tray_window,
					allowed,
					alerts,
				);
			}
			UiRequest::DownloadAttachment { params, reply } => {
				let api = connection.and_then(|conn| conn.agent_api.borrow().clone());
				let _ = reply.send(handle_download_attachment(state, allowed, api, &params));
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
					// Threads inherit access from their allowed parent channel or allow_all;
					// avoid consuming extra allowlist slots.
					allowed.allows(state, thread_id)
				} else {
					false
				};
				let _ = reply.send(allowed_now);
			}
			UiRequest::StagedThreadOutcome {
				account_id,
				generation,
				result,
			} => {
				if state.generation == generation
					&& state.user.as_ref().map(|u| u.id) == Some(account_id)
				{
					match result {
						Ok(thread_name) => {
							messaging.toasts.push(
								ui::design::Level::Success,
								ui::i18n::translate_args(
									"agent-control-thread-created-toast",
									&[("name", &thread_name)],
								),
							);
						}
						Err(detail) => {
							messaging.toasts.push(ui::design::Level::Error, detail);
						}
					}
				}
			}
		}
		None
	}

	#[allow(clippy::too_many_arguments)]
	fn handle_create_thread_request(
		&mut self,
		params: CreateThreadParams,
		reply: oneshot::Sender<CreateThreadDispatch>,
		ctx: &egui::Context,
		state: &State,
		messaging: &mut ui::MessagingUi,
		api: Option<Arc<DiscordApi>>,
		tray_window: &tray_window::State,
		allowed: &AllowPolicy,
		alerts: &mut Vec<DraftAlert>,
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
		if !allowed.allows(state, channel_id) || !state.can_view(channel_id) {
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
		if self.stage_draft(
			ctx,
			state,
			messaging,
			tray_window,
			account_id,
			channel_id,
			ui::agent_control::AgentDraftKind::CreateThread {
				guild,
				name: params.name,
				starter_message: message,
				private: params.private,
			},
			alerts,
		) {
			let _ = reply.send(CreateThreadDispatch::Immediate(Response::ok(
				ResponseData::CreateThread(CreateThreadResult {
					account_id: account_id.to_string(),
					channel_id: channel_id.to_string(),
					status: CreateThreadStatus::Staged,
					thread_id: None,
					thread_name: None,
					private: params.private,
					allowed: false,
					detail: Some("Staged as draft in Serein".into()),
					retry_safe: false,
				}),
			)));
		} else {
			let _ = reply.send(CreateThreadDispatch::Immediate(Response::err(
				ErrorCode::Busy,
				"Too many staged agent drafts awaiting review",
			)));
		}
	}
}

fn is_channel_visible(
	ctx: &egui::Context,
	state: &State,
	messaging: &ui::MessagingUi,
	tray_window: &tray_window::State,
	channel_id: Id,
) -> bool {
	let focused = ctx.input(|i| {
		i.focused && i.viewport().visible() != Some(false) && i.viewport().minimized != Some(true)
	});
	focused
		&& !tray_window.hidden
		&& !messaging.settings_open()
		&& (state.selected == Some(channel_id)
			|| state
				.thread_pane()
				.is_some_and(|pane| pane.thread == channel_id))
}

fn sanitize_alert_line(input: &str, max_bytes: usize) -> String {
	if max_bytes == 0 {
		return String::new();
	}
	let mut out = String::new();
	let mut pending_space = false;
	let mut truncated = false;
	let ellipsis = '…';
	let ellipsis_len = ellipsis.len_utf8();
	for ch in input.chars() {
		if ch.is_control() || ch.is_whitespace() {
			if !out.is_empty() {
				pending_space = true;
			}
			continue;
		}
		let extra = usize::from(pending_space) + ch.len_utf8();
		if out.len() + extra > max_bytes {
			truncated = true;
			break;
		}
		if pending_space {
			out.push(' ');
			pending_space = false;
		}
		out.push(ch);
	}
	if truncated && max_bytes >= ellipsis_len {
		while out.len() + ellipsis_len > max_bytes {
			out.pop();
		}
		out.push(ellipsis);
	}
	out
}

fn build_staged_alert(draft: &ui::agent_control::AgentStagedDraft) -> DraftAlert {
	let (title_key, raw_body) = match &draft.kind {
		ui::agent_control::AgentDraftKind::Send {
			text, mass_mention, ..
		} => {
			let body = if *mass_mention {
				format!("[@everyone/@here] {text}")
			} else {
				text.clone()
			};
			("agent-control-notify-send-title", body)
		}
		ui::agent_control::AgentDraftKind::Forward {
			source_label,
			message_id,
			preview,
			..
		} => {
			let body = if let Some(preview_text) = preview {
				ui::i18n::translate_args(
					"agent-control-notify-forward-preview",
					&[("source", source_label), ("preview", preview_text)],
				)
			} else {
				ui::i18n::translate_args(
					"agent-control-notify-forward-body",
					&[("id", &message_id.to_string()), ("source", source_label)],
				)
			};
			("agent-control-notify-forward-title", body)
		}
		ui::agent_control::AgentDraftKind::CreateThread { name, private, .. } => {
			let key = if *private {
				"agent-control-notify-thread-private"
			} else {
				"agent-control-notify-thread-public"
			};
			(
				"agent-control-notify-thread-title",
				ui::i18n::translate_args(key, &[("name", name)]),
			)
		}
	};
	let title = sanitize_alert_line(
		&ui::i18n::translate_args(title_key, &[("channel", &draft.destination_label)]),
		ALERT_TITLE_BYTES,
	);
	let mut body = sanitize_alert_line(&raw_body, ALERT_BODY_BYTES);
	if body.is_empty() {
		body = sanitize_alert_line(
			&ui::i18n::translate("agent-control-notify-empty-body"),
			ALERT_BODY_BYTES,
		);
	}
	DraftAlert {
		channel: draft.channel,
		title,
		body,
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

fn handle_channels(state: &State, allowed: &AllowPolicy, params: &ChannelsParams) -> Response {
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
		if !allowed.allows(state, channel.id)
			|| !channel.supports_text()
			|| !state.can_view(channel.id)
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

fn handle_inbox(state: &State, allowed: &AllowPolicy, params: &InboxParams) -> Response {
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
			allowed.allows(state, channel.id)
				&& state
					.inbox_row_eligible(client_core::notifications::InboxFilter::Unread, channel.id)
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
	allowed: &AllowPolicy,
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
	if !allowed.allows(state, channel_id) {
		return MessagesDispatch::Immediate(Response::err(
			ErrorCode::NotAllowed,
			"Conversation is not allowed for local tools",
		));
	}
	if !state
		.channel(channel_id)
		.is_some_and(model::Channel::supports_text)
	{
		return MessagesDispatch::Immediate(Response::err(
			ErrorCode::Forbidden,
			"This conversation does not support direct messages; read its threads instead",
		));
	}
	if !state.can_read_history(channel_id) {
		return MessagesDispatch::Immediate(Response::err(
			ErrorCode::NotAllowed,
			"Conversation is not allowed for local tools",
		));
	}
	let before = params.before.as_deref().and_then(parse_snowflake);
	let after = params.after.as_deref().and_then(parse_snowflake);
	let limit = params.limit.unwrap_or(DEFAULT_MESSAGES_LIMIT);
	let known_last_message = state.channel(channel_id).and_then(|c| c.last_message);
	let parent = AllowPolicy::thread_parent(state, channel_id);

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
		parent,
		known_last_message,
		api,
	}
}

struct WaitScope {
	targets: BTreeMap<Id, Option<Id>>,
	watched_parents: BTreeSet<Id>,
	watch_all: bool,
	single_scope: bool,
}

fn resolve_wait_targets(
	state: &State,
	allowed: &AllowPolicy,
	channels: &[String],
) -> Result<WaitScope, (ErrorCode, &'static str)> {
	let mut targets = BTreeMap::new();
	let mut watched_parents = BTreeSet::new();
	let watch_all;
	let single_scope;
	if channels.is_empty() {
		for ch in &state.channels {
			if ch.supports_text()
				&& allowed.allows(state, ch.id)
				&& state.can_read_history(ch.id)
				&& (targets.len() < MAX_WAIT_TARGETS || targets.contains_key(&ch.id))
			{
				targets.insert(ch.id, AllowPolicy::thread_parent(state, ch.id));
			}
		}
		watch_all = allowed.allow_all;
		if !watch_all {
			for &id in &allowed.allowed_channels {
				if state
					.channel(id)
					.is_some_and(|c| c.can_host_threads() && state.can_view(id))
				{
					watched_parents.insert(id);
				}
			}
		}
		single_scope = targets.len() == 1 && watched_parents.len() <= 1 && !watch_all;
		if targets.is_empty() && watched_parents.is_empty() && !watch_all {
			return Err((
				ErrorCode::NotAllowed,
				"No allowed conversations are available to watch",
			));
		}
	} else {
		watch_all = false;
		single_scope = channels.len() == 1;
		for raw in channels {
			let Some(channel_id) = parse_snowflake(raw) else {
				return Err((ErrorCode::InvalidRequest, "Invalid channel ID in wait"));
			};
			if !allowed.allows(state, channel_id) {
				return Err((
					ErrorCode::NotAllowed,
					"Conversation is not allowed for local tools",
				));
			}
			let Some(ch) = state.channel(channel_id) else {
				return Err((
					ErrorCode::NotAllowed,
					"Conversation is not allowed for local tools",
				));
			};
			let readable_text = ch.supports_text() && state.can_read_history(channel_id);
			let viewable_forum = ch.is_forum_like() && state.can_view(channel_id);
			if !readable_text && !viewable_forum {
				return Err((
					ErrorCode::NotAllowed,
					"Conversation is not allowed for local tools",
				));
			}
			if readable_text
				&& (targets.len() < MAX_WAIT_TARGETS || targets.contains_key(&channel_id))
			{
				targets.insert(channel_id, AllowPolicy::thread_parent(state, channel_id));
			}
			if ch.can_host_threads() {
				watched_parents.insert(channel_id);
				for t in &state.channels {
					if t.is_thread()
						&& t.parent_id == Some(channel_id)
						&& t.guild == ch.guild
						&& state.can_read_history(t.id)
						&& (targets.len() < MAX_WAIT_TARGETS || targets.contains_key(&t.id))
					{
						targets.insert(t.id, Some(channel_id));
					}
				}
			}
		}
		if targets.is_empty() && watched_parents.is_empty() {
			return Err((
				ErrorCode::NotAllowed,
				"No allowed conversations are available to watch",
			));
		}
	}
	Ok(WaitScope {
		targets,
		watched_parents,
		watch_all,
		single_scope,
	})
}

fn handle_wait(
	state: &State,
	allowed: &AllowPolicy,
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
	let WaitScope {
		targets,
		watched_parents,
		watch_all,
		single_scope,
	} = match resolve_wait_targets(state, allowed, &params.channels) {
		Ok(scope) => scope,
		Err((code, message)) => return WaitDispatch::Immediate(Response::err(code, message)),
	};

	let mut catch_up_passive = Vec::new();
	if let Some(after_id) = after
		&& !params.mentions_only
	{
		for &channel_id in targets.keys() {
			if let Some(last) = state.channel(channel_id).and_then(|c| c.last_message)
				&& last > after_id
			{
				catch_up_passive.push((channel_id, last));
			}
		}
		catch_up_passive.sort_unstable_by_key(|&(ch, last)| (last, ch));
		catch_up_passive.truncate(MAX_WAIT_EVENTS);
	}

	WaitDispatch::Stream {
		account_id,
		generation: state.generation,
		targets,
		watched_parents,
		watch_all,
		single_scope,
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

fn handle_download_attachment(
	state: &State,
	allowed: &AllowPolicy,
	api: Option<Arc<DiscordApi>>,
	params: &DownloadAttachmentParams,
) -> DownloadDispatch {
	if state.auth != AuthState::Authenticated {
		return DownloadDispatch::Immediate(Response::err(
			ErrorCode::NotAuthenticated,
			"Sign in to Serein first",
		));
	}
	let Some(api) = api else {
		return DownloadDispatch::Immediate(Response::err(
			ErrorCode::NotConnected,
			"Serein is not connected to Discord",
		));
	};
	let (Some(channel_id), Some(message_id), Some(attachment_id)) = (
		parse_snowflake(&params.channel),
		parse_snowflake(&params.message_id),
		parse_snowflake(&params.attachment_id),
	) else {
		return DownloadDispatch::Immediate(Response::err(
			ErrorCode::InvalidRequest,
			"Invalid channel, message, or attachment ID",
		));
	};
	if !allowed.allows(state, channel_id) {
		return DownloadDispatch::Immediate(Response::err(
			ErrorCode::NotAllowed,
			"Conversation is not allowed for local tools",
		));
	}
	if !state
		.channel(channel_id)
		.is_some_and(model::Channel::supports_text)
	{
		return DownloadDispatch::Immediate(Response::err(
			ErrorCode::Forbidden,
			"This conversation does not support direct messages; read its threads instead",
		));
	}
	if !state.can_read_history(channel_id) {
		return DownloadDispatch::Immediate(Response::err(
			ErrorCode::NotAllowed,
			"Conversation is not allowed for local tools",
		));
	}
	let Some(account_id) = state.user.as_ref().map(|user| user.id) else {
		return DownloadDispatch::Immediate(Response::err(
			ErrorCode::NotAuthenticated,
			"Sign in to Serein first",
		));
	};
	let parent = AllowPolicy::thread_parent(state, channel_id);
	let max_bytes = params
		.max_bytes
		.unwrap_or(MAX_AGENT_ATTACHMENT_BYTES)
		.min(MAX_AGENT_ATTACHMENT_BYTES);
	let cached = state
		.message(message_id)
		.filter(|message| message.channel == channel_id)
		.and_then(|message| {
			message
				.attachments
				.iter()
				.find(|attachment| attachment.id == attachment_id)
				.cloned()
		});
	if let Some(ref attachment) = cached
		&& let Err((code, message)) = validate_download_preflight(attachment, max_bytes)
	{
		return DownloadDispatch::Immediate(Response::err(code, message));
	}
	DownloadDispatch::Stream {
		account_id,
		generation: state.generation,
		channel: channel_id,
		parent,
		message_id,
		attachment_id,
		max_bytes,
		cached,
		api,
	}
}

fn validate_download_preflight(
	attachment: &model::Attachment,
	max_bytes: u64,
) -> Result<url::Url, (ErrorCode, &'static str)> {
	if attachment.size == 0 {
		return Err((ErrorCode::NotFound, "Attachment is empty"));
	}
	if attachment.size > max_bytes {
		return Err((ErrorCode::TooLarge, "Attachment exceeds allowed size limit"));
	}
	crate::downloads::original_url(attachment).ok_or((
		ErrorCode::Forbidden,
		"Attachment URL is not an allowed Discord CDN object",
	))
}

async fn fetch_attachment_from_api(
	api: &DiscordApi,
	channel: Id,
	message_id: Id,
	attachment_id: Id,
) -> Result<model::Attachment, (ErrorCode, &'static str)> {
	match api.fetch_channel_message(channel, message_id).await {
		Ok(Some(message)) => message
			.attachments
			.into_iter()
			.find(|attachment| attachment.id == attachment_id)
			.ok_or((ErrorCode::NotFound, "Attachment not found on message")),
		Ok(None) => Err((ErrorCode::NotFound, "Message not found")),
		Err(Failure::RateLimited | Failure::Capacity) => Err((
			ErrorCode::RateLimited,
			"Discord rate limit or spare REST capacity reached",
		)),
		Err(Failure::Forbidden) => Err((ErrorCode::Forbidden, "Cannot read this conversation")),
		Err(Failure::Network) => {
			Err((ErrorCode::NotConnected, "Network request to Discord failed"))
		}
		Err(_) => Err((ErrorCode::Internal, "Failed to fetch attachment metadata")),
	}
}

async fn wait_session_revoked(
	session_rx: &mut watch::Receiver<SessionSnapshot>,
	generation: u64,
	account_id: Id,
	channel: Id,
	parent: Option<Id>,
) {
	loop {
		if !session_rx
			.borrow()
			.allows(generation, account_id, channel, parent)
		{
			return;
		}
		if session_rx.changed().await.is_err() {
			return;
		}
	}
}

#[allow(clippy::too_many_arguments)]
async fn stream_attachment_download<R, W>(
	reader: &mut R,
	writer: &mut W,
	session_rx: &mut watch::Receiver<SessionSnapshot>,
	account_id: Id,
	generation: u64,
	channel: Id,
	parent: Option<Id>,
	message_id: Id,
	attachment_id: Id,
	max_bytes: u64,
	cached: Option<model::Attachment>,
	api: Arc<DiscordApi>,
) where
	R: AsyncReadExt + Unpin,
	W: AsyncWrite + Unpin,
{
	if !session_rx
		.borrow()
		.allows(generation, account_id, channel, parent)
	{
		let _ = write_frame(
			writer,
			&Response::err(
				ErrorCode::AccountChanged,
				"Session or allowlist changed before download",
			),
			MAX_RESPONSE_BYTES,
		)
		.await;
		return;
	}

	let (mut attachment, mut from_cache) = match cached {
		Some(att) => (att, true),
		None => {
			let fetched = tokio::select! {
				res = fetch_attachment_from_api(&api, channel, message_id, attachment_id) => res,
				_ = read_peer_eof(reader) => return,
				_ = wait_session_revoked(session_rx, generation, account_id, channel, parent) => {
					let _ = write_frame(
						writer,
						&Response::err(
							ErrorCode::AccountChanged,
							"Session or allowlist changed while resolving attachment",
						),
						MAX_RESPONSE_BYTES,
					)
					.await;
					return;
				}
			};
			match fetched {
				Ok(att) => (att, false),
				Err((code, message)) => {
					let _ = write_frame(writer, &Response::err(code, message), MAX_RESPONSE_BYTES)
						.await;
					return;
				}
			}
		}
	};

	let client = match client_core::fingerprint::client_builder()
		.redirect(wreq::redirect::Policy::none())
		.connect_timeout(Duration::from_secs(15))
		.read_timeout(DOWNLOAD_IDLE_TIMEOUT)
		.timeout(Duration::from_secs(160))
		.build()
	{
		Ok(client) => client,
		Err(_) => {
			let _ = write_frame(
				writer,
				&Response::err(
					ErrorCode::Internal,
					"Attachment download client unavailable",
				),
				MAX_RESPONSE_BYTES,
			)
			.await;
			return;
		}
	};

	let (response, expected, meta) = loop {
		if !session_rx
			.borrow()
			.allows(generation, account_id, channel, parent)
		{
			let _ = write_frame(
				writer,
				&Response::err(
					ErrorCode::AccountChanged,
					"Session or allowlist changed before download",
				),
				MAX_RESPONSE_BYTES,
			)
			.await;
			return;
		}
		let url = match validate_download_preflight(&attachment, max_bytes) {
			Ok(url) => url,
			Err((code, message)) => {
				let _ =
					write_frame(writer, &Response::err(code, message), MAX_RESPONSE_BYTES).await;
				return;
			}
		};
		let req = client_core::fingerprint::discord_request(client.get(url.as_str()), url.as_str())
			.header(wreq::header::ACCEPT_ENCODING, "identity");
		let sent = tokio::select! {
			res = req.send() => res,
			_ = read_peer_eof(reader) => return,
			_ = wait_session_revoked(session_rx, generation, account_id, channel, parent) => {
				let _ = write_frame(
					writer,
					&Response::err(
						ErrorCode::AccountChanged,
						"Session or allowlist changed during download",
					),
					MAX_RESPONSE_BYTES,
				)
				.await;
				return;
			}
		};
		let response = match sent {
			Ok(resp) => resp,
			Err(_) => {
				let _ = write_frame(
					writer,
					&Response::err(ErrorCode::NotConnected, "Attachment download failed"),
					MAX_RESPONSE_BYTES,
				)
				.await;
				return;
			}
		};
		let status = response.status();
		if from_cache
			&& matches!(
				status,
				wreq::StatusCode::FORBIDDEN | wreq::StatusCode::NOT_FOUND | wreq::StatusCode::GONE
			) {
			drop(response);
			let refreshed = tokio::select! {
				res = fetch_attachment_from_api(&api, channel, message_id, attachment_id) => res,
				_ = read_peer_eof(reader) => return,
				_ = wait_session_revoked(session_rx, generation, account_id, channel, parent) => {
					let _ = write_frame(
						writer,
						&Response::err(
							ErrorCode::AccountChanged,
							"Session or allowlist changed while refreshing attachment",
						),
						MAX_RESPONSE_BYTES,
					)
					.await;
					return;
				}
			};
			match refreshed {
				Ok(att) => {
					attachment = att;
					from_cache = false;
					continue;
				}
				Err((code, message)) => {
					let _ = write_frame(writer, &Response::err(code, message), MAX_RESPONSE_BYTES)
						.await;
					return;
				}
			}
		}
		if status != wreq::StatusCode::OK {
			let (code, message) = match status {
				wreq::StatusCode::NOT_FOUND | wreq::StatusCode::GONE => {
					(ErrorCode::NotFound, "Attachment unavailable on Discord CDN")
				}
				wreq::StatusCode::FORBIDDEN => (
					ErrorCode::Forbidden,
					"Attachment URL rejected by Discord CDN",
				),
				_ => (ErrorCode::Internal, "Attachment download failed"),
			};
			let _ = write_frame(writer, &Response::err(code, message), MAX_RESPONSE_BYTES).await;
			return;
		}
		if response
			.headers()
			.get(wreq::header::CONTENT_ENCODING)
			.is_some_and(|encoding| encoding != "identity")
		{
			let _ = write_frame(
				writer,
				&Response::err(ErrorCode::Forbidden, "Unexpected attachment encoding"),
				MAX_RESPONSE_BYTES,
			)
			.await;
			return;
		}
		let expected = response.content_length().unwrap_or(attachment.size);
		if expected == 0 {
			let _ = write_frame(
				writer,
				&Response::err(ErrorCode::NotFound, "Attachment is empty"),
				MAX_RESPONSE_BYTES,
			)
			.await;
			return;
		}
		if expected > max_bytes {
			let _ = write_frame(
				writer,
				&Response::err(ErrorCode::TooLarge, "Attachment exceeds allowed size limit"),
				MAX_RESPONSE_BYTES,
			)
			.await;
			return;
		}
		if !session_rx
			.borrow()
			.allows(generation, account_id, channel, parent)
		{
			let _ = write_frame(
				writer,
				&Response::err(
					ErrorCode::AccountChanged,
					"Session or allowlist changed before streaming attachment",
				),
				MAX_RESPONSE_BYTES,
			)
			.await;
			return;
		}
		break (response, expected, AttachmentItem::from_model(&attachment));
	};

	let header = Response::ok(ResponseData::DownloadAttachment(DownloadAttachmentResult {
		account_id: account_id.to_string(),
		channel_id: channel.to_string(),
		message_id: message_id.to_string(),
		attachment_id: attachment_id.to_string(),
		filename: meta.filename,
		content_type: meta.content_type,
		size: expected,
		width: meta.width,
		height: meta.height,
		is_image: meta.is_image,
		is_video: meta.is_video,
		is_audio: meta.is_audio,
		spoiler: meta.spoiler,
		saved_path: None,
	}));
	if write_frame(writer, &header, MAX_RESPONSE_BYTES)
		.await
		.is_err()
	{
		return;
	}

	let mut received = 0u64;
	let mut body = std::pin::pin!(response.bytes_stream());
	loop {
		let next = tokio::select! {
			biased;
			_ = read_peer_eof(reader) => return,
			_ = wait_session_revoked(session_rx, generation, account_id, channel, parent) => return,
			_ = tokio::time::sleep(DOWNLOAD_IDLE_TIMEOUT) => return,
			chunk = futures_util::StreamExt::next(&mut body) => chunk,
		};
		match next {
			Some(Ok(bytes)) => {
				if bytes.is_empty() {
					continue;
				}
				let Some(next_total) = received.checked_add(bytes.len() as u64) else {
					return;
				};
				if next_total > expected || next_total > max_bytes {
					return;
				}
				for slice in bytes.chunks(MAX_ATTACHMENT_CHUNK_BYTES) {
					if write_binary_chunk(writer, slice).await.is_err() {
						return;
					}
				}
				received = next_total;
			}
			Some(Err(_)) => return,
			None => break,
		}
	}

	// Only emit EOF when exact byte count matches; partial transfers drop without EOF so
	// the CLI discards its temporary file.
	if received == expected {
		let _ = write_binary_eof(writer).await;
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
	let download_permits = Arc::new(Semaphore::new(MAX_AGENT_DOWNLOADS));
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
			let download_permits = download_permits.clone();
			tokio::spawn(async move {
				let _permit = permit;
				handle_client(stream, req_tx, session_rx, wake, download_permits).await;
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
	mut session_rx: watch::Receiver<SessionSnapshot>,
	wake: egui::Context,
	download_permits: Arc<Semaphore>,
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

	if let Method::DownloadAttachment(params) = request.method {
		let Ok(_download_permit) = download_permits.try_acquire_owned() else {
			let _ = write_frame(
				&mut writer,
				&Response::err(ErrorCode::Busy, "Too many attachment downloads in progress"),
				MAX_RESPONSE_BYTES,
			)
			.await;
			return;
		};
		let (tx, rx) = oneshot::channel();
		if req_tx
			.try_send(UiRequest::DownloadAttachment { params, reply: tx })
			.is_err()
		{
			let _ = write_frame(
				&mut writer,
				&Response::err(ErrorCode::Busy, "Serein IPC queue is full"),
				MAX_RESPONSE_BYTES,
			)
			.await;
			return;
		}
		wake.request_repaint();
		match tokio::time::timeout(Duration::from_secs(5), rx).await {
			Ok(Ok(DownloadDispatch::Immediate(resp))) => {
				let _ = write_frame(&mut writer, &resp, MAX_RESPONSE_BYTES).await;
			}
			Ok(Ok(DownloadDispatch::Stream {
				account_id,
				generation,
				channel,
				parent,
				message_id,
				attachment_id,
				max_bytes,
				cached,
				api,
			})) => {
				stream_attachment_download(
					&mut reader,
					&mut writer,
					&mut session_rx,
					account_id,
					generation,
					channel,
					parent,
					message_id,
					attachment_id,
					max_bytes,
					cached,
					api,
				)
				.await;
			}
			Ok(Err(_)) => {
				let _ = write_frame(
					&mut writer,
					&Response::err(ErrorCode::Cancelled, "Request cancelled"),
					MAX_RESPONSE_BYTES,
				)
				.await;
			}
			Err(_) => {
				let _ = write_frame(
					&mut writer,
					&Response::err(ErrorCode::Timeout, "Timed out waiting for Serein UI"),
					MAX_RESPONSE_BYTES,
				)
				.await;
			}
		}
		return;
	}

	let response = match request.method {
		Method::DownloadAttachment(_) => unreachable!(),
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
						parent,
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
								if !session_rx
									.borrow()
									.allows(generation, account_id, channel, parent)
								{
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
						watched_parents,
						watch_all,
						single_scope,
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
								watched_parents,
								watch_all,
								single_scope,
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
	mut targets: BTreeMap<Id, Option<Id>>,
	watched_parents: BTreeSet<Id>,
	watch_all: bool,
	single_scope: bool,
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
			single_scope,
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
				if (watch_all && !snapshot.allow_all)
					|| targets
						.iter()
						.any(|(&ch, &parent)| !snapshot.allows(generation, account_id, ch, parent))
					|| watched_parents
						.iter()
						.any(|&parent| !snapshot.allows(generation, account_id, parent, None))
				{
					return Response::err(ErrorCode::NotAllowed, "Allowlist changed while waiting");
				}
			}
			incoming = events.recv() => {
				match incoming {
					Ok(AgentLiveEvent::SessionEnded) => {
						return Response::err(ErrorCode::NotConnected, "Discord session ended");
					}
					Ok(AgentLiveEvent::ChannelsDiscovered(items)) => {
						let snapshot = session_rx.borrow().clone();
						if !snapshot.enabled {
							return Response::err(ErrorCode::Disabled, "Local agent control was disabled");
						}
						if snapshot.generation != generation || snapshot.account_id != Some(account_id) {
							return Response::err(ErrorCode::AccountChanged, "Signed-in account changed");
						}
						for item in items.iter() {
							let matches_scope = match item.parent_id {
								Some(parent) => watch_all || watched_parents.contains(&parent),
								None => watch_all && item.is_dm,
							};
							if matches_scope
								&& snapshot.allows(generation, account_id, item.id, item.parent_id)
								&& (targets.len() < MAX_WAIT_TARGETS
									|| targets.contains_key(&item.id))
							{
								targets.insert(item.id, item.parent_id);
							}
						}
					}
					Ok(AgentLiveEvent::Message(message)) => {
						let parent = if let Some(&parent) = targets.get(&message.channel) {
							parent
						} else if watch_all {
							None
						} else {
							continue;
						};
						if after.is_some_and(|cursor| message.id <= cursor) {
							continue;
						}
						if mentions_only
							&& !message.mention_everyone
							&& !message.mentions.iter().any(|user| user.id == account_id)
						{
							continue;
						}
						if !session_rx.borrow().allows(generation, account_id, message.channel, parent) {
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
						let mut matching: Vec<(Id, Id)> = pairs
							.iter()
							.copied()
							.filter(|(ch, last)| {
								targets.contains_key(ch) && after.is_none_or(|cursor| *last > cursor)
							})
							.collect();
						if !matching.is_empty() {
							matching.sort_unstable_by_key(|&(ch, last)| (last, ch));
							matching.truncate(MAX_WAIT_EVENTS);
							return resolve_passive_updates(
								account_id,
								generation,
								&targets,
								single_scope,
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

#[allow(clippy::too_many_arguments)]
async fn resolve_passive_updates(
	account_id: Id,
	generation: u64,
	targets: &BTreeMap<Id, Option<Id>>,
	single_scope: bool,
	after: Option<Id>,
	updates: &[(Id, Id)],
	api: Option<&Arc<DiscordApi>>,
	session_rx: &watch::Receiver<SessionSnapshot>,
) -> Response {
	let budget = MAX_RESPONSE_BYTES.saturating_sub(RESPONSE_BUDGET_SLACK);
	if updates.len() == 1
		&& single_scope
		&& let Some(api) = api
	{
		let (channel, last) = updates[0];
		let parent = targets.get(&channel).copied().flatten();
		if !session_rx
			.borrow()
			.allows(generation, account_id, channel, parent)
		{
			return Response::err(ErrorCode::NotAllowed, "Allowlist changed while waiting");
		}
		if let Ok(mut messages) = api.fetch_channel_messages(channel, None, after, 20).await {
			if !session_rx
				.borrow()
				.allows(generation, account_id, channel, parent)
			{
				return Response::err(ErrorCode::NotAllowed, "Allowlist changed while waiting");
			}
			messages.sort_by_key(|m| m.id);
			let mut events = Vec::new();
			let mut used = 0usize;
			for m in messages
				.into_iter()
				.filter(|m| after.is_none_or(|cursor| m.id > cursor))
			{
				let event = WaitEvent {
					channel_id: m.channel.to_string(),
					message_id: m.id.to_string(),
					kind: WaitEventKind::Message,
					message: Some(MessageItem::from_model(&m)),
				};
				let cost = serde_json::to_vec(&event).map_or(usize::MAX, |b| b.len() + 1);
				if used.saturating_add(cost) > budget {
					break;
				}
				used += cost;
				events.push(event);
			}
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

	let mut ordered = updates.to_vec();
	ordered.sort_unstable_by_key(|&(ch, last)| (last, ch));
	let mut cursor: Option<Id> = after;
	let mut wait_events = Vec::with_capacity(ordered.len().min(MAX_WAIT_EVENTS));
	let mut used = 0usize;
	for (channel, last) in ordered {
		if wait_events.len() >= MAX_WAIT_EVENTS {
			break;
		}
		let parent = targets.get(&channel).copied().flatten();
		if !session_rx
			.borrow()
			.allows(generation, account_id, channel, parent)
		{
			continue;
		}
		let event = WaitEvent {
			channel_id: channel.to_string(),
			message_id: last.to_string(),
			kind: WaitEventKind::PassiveUpdate,
			message: None,
		};
		let cost = serde_json::to_vec(&event).map_or(usize::MAX, |b| b.len() + 1);
		if used.saturating_add(cost) > budget {
			break;
		}
		used += cost;
		cursor = Some(cursor.map_or(last, |cur| cur.max(last)));
		wait_events.push(event);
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

	fn policy(ids: impl IntoIterator<Item = Id>) -> AllowPolicy {
		AllowPolicy {
			allow_all: false,
			allowed_channels: ids.into_iter().collect(),
		}
	}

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
			.find(|c| {
				c.supports_text()
					&& c.id != allowed_id
					&& !(c.is_thread() && c.parent_id == Some(allowed_id))
			})
			.unwrap()
			.id;

		let allowed = policy([allowed_id]);

		let resp = handle_channels(&state, &allowed, &ChannelsParams::default());
		let Some(ResponseData::Channels(list)) = resp.result else {
			panic!("expected channels result");
		};
		let allowed_str = allowed_id.to_string();
		assert!(list.channels.iter().any(|c| c.id == allowed_str));
		assert!(
			list.channels.iter().all(
				|c| c.id == allowed_str || c.parent_id.as_deref() == Some(allowed_str.as_str())
			)
		);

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
		let allowed = BTreeSet::from([Id(5)]);
		let targets = BTreeMap::from([(Id(5), None)]);
		let (session_tx, session_rx) = watch::channel(SessionSnapshot {
			enabled: true,
			generation: 1,
			account_id: Some(Id(10)),
			allow_all: false,
			allowed_channels: Arc::new(allowed),
		});
		let (_events_tx, events_rx) = broadcast::channel(8);

		let wait_task = tokio::spawn(run_wait_stream(
			Id(10),
			1,
			targets,
			BTreeSet::new(),
			false,
			true,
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
	fn direct_send_skips_staging_except_mass_mentions() {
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
		let tray = tray_window::State::default();
		let mut controller = Controller::new(Err(std::io::Error::other("unused")));
		controller.enabled = true;
		controller.auto_send = true;
		let allowed = policy([channel_id]);
		let mut alerts = Vec::new();

		let (tx1, _rx1) = oneshot::channel();
		let cmd = controller.handle_ui_request(
			UiRequest::Send {
				params: SendParams {
					channel: channel_id.to_string(),
					text: "hello <@42> **markdown**".into(),
					reply_to: None,
					timeout_ms: Some(agent_ipc::DEFAULT_SEND_TIMEOUT_MS),
				},
				reply: tx1,
			},
			Instant::now(),
			&ctx,
			&mut state,
			&mut messaging,
			None,
			&tray,
			&allowed,
			&mut alerts,
		);
		assert!(matches!(cmd, Some(Command::Send { channel, .. }) if channel == channel_id));
		assert!(messaging.agent_staged_drafts.is_empty());
		assert!(alerts.is_empty());
		assert_eq!(controller.in_flight_sends.len(), 1);

		for mass in ["ping @everyone", "heads up @here"] {
			let (tx, mut rx) = oneshot::channel();
			let cmd = controller.handle_ui_request(
				UiRequest::Send {
					params: SendParams {
						channel: channel_id.to_string(),
						text: mass.into(),
						reply_to: None,
						timeout_ms: Some(agent_ipc::DEFAULT_SEND_TIMEOUT_MS),
					},
					reply: tx,
				},
				Instant::now(),
				&ctx,
				&mut state,
				&mut messaging,
				None,
				&tray,
				&allowed,
				&mut alerts,
			);
			assert!(cmd.is_none());
			let ResponseData::Send(res) = rx.try_recv().unwrap().result.unwrap() else {
				panic!("expected send result");
			};
			assert_eq!(res.status, SendStatus::Staged);
			assert!(!res.retry_safe);
			assert!(matches!(
				messaging.agent_staged_drafts.last().map(|d| &d.kind),
				Some(ui::agent_control::AgentDraftKind::Send {
					mass_mention: true,
					..
				})
			));
			messaging.agent_staged_drafts.clear();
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
		let tray = tray_window::State::default();
		let mut controller = Controller::new(Err(std::io::Error::other("unused")));
		controller.enabled = true;
		let allowed = policy([parent_id]);
		let mut alerts = Vec::new();
		let params = CreateThreadParams {
			channel: parent_id.to_string(),
			name: "Agent discussion".into(),
			message: None,
			private: false,
			timeout_ms: Some(agent_ipc::DEFAULT_SEND_TIMEOUT_MS),
		};

		// auto_send = false stages the thread draft and returns immediately.
		let (tx1, mut rx1) = oneshot::channel();
		controller.handle_create_thread_request(
			params.clone(),
			tx1,
			&ctx,
			&state,
			&mut messaging,
			Some(api.clone()),
			&tray,
			&allowed,
			&mut alerts,
		);
		let CreateThreadDispatch::Immediate(resp1) = rx1.try_recv().unwrap() else {
			panic!("expected immediate staged response");
		};
		let ResponseData::CreateThread(staged) = resp1.result.unwrap() else {
			panic!("expected create thread result");
		};
		assert_eq!(staged.status, CreateThreadStatus::Staged);
		assert!(!staged.retry_safe);
		assert!(matches!(
			messaging.agent_staged_drafts.first().map(|d| &d.kind),
			Some(ui::agent_control::AgentDraftKind::CreateThread { private: false, .. })
		));
		messaging.agent_staged_drafts.clear();

		// auto_send = true skips staging and executes immediately.
		controller.auto_send = true;
		let (tx2, mut rx2) = oneshot::channel();
		controller.handle_create_thread_request(
			params,
			tx2,
			&ctx,
			&state,
			&mut messaging,
			Some(api),
			&tray,
			&allowed,
			&mut alerts,
		);
		assert!(messaging.agent_staged_drafts.is_empty());
		assert!(matches!(
			rx2.try_recv().unwrap(),
			CreateThreadDispatch::Execute { channel, .. } if channel == parent_id
		));

		// RegisterCreatedThread inherits access from parent even when allowlist is full (128)
		// without adding thread.id to allowed_channels.
		messaging.agent_control_preferences.clear();
		let mut full_ids = vec![parent_id];
		for idx in 1..model::AgentControlPreferences::MAX_ALLOWED_CHANNELS as u64 {
			if Id(idx) != parent_id {
				full_ids.push(Id(idx));
			}
		}
		let full_policy = policy(full_ids);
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
			&tray,
			&full_policy,
			&mut alerts,
		);
		assert!(reg_rx.try_recv().unwrap());
		assert!(state.channel(Id(900_001)).is_some());
		assert!(!full_policy.allowed_channels.contains(&Id(900_001)));
		assert!(!messaging.agent_control_preferences_changed);
		assert!(full_policy.allows(&state, Id(900_001)));

		// When parent is not allowed, registration succeeds with allowed = false.
		let empty_policy = policy([]);
		let mut thread2 = parent;
		thread2.id = Id(900_002);
		thread2.parent_id = Some(parent_id);
		thread2.kind = 11;
		thread2.name = "Unlisted parent thread".into();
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
			&tray,
			&empty_policy,
			&mut alerts,
		);
		assert!(!reg_rx2.try_recv().unwrap());
		assert!(state.channel(Id(900_002)).is_some());
		assert!(!empty_policy.allows(&state, Id(900_002)));
	}

	#[test]
	fn forward_enforces_both_allowlists_staging_and_completion() {
		let rt = tokio::runtime::Builder::new_current_thread()
			.build()
			.unwrap();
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
		let tray = tray_window::State::default();
		let mut controller = Controller::new(Err(std::io::Error::other("unused")));
		controller.enabled = true;
		let mut alerts = Vec::new();

		let make_req = |reply| UiRequest::Forward {
			params: ForwardParams {
				from_channel: from_channel.to_string(),
				message_id: source_message.to_string(),
				to_channel: to_channel.to_string(),
				timeout_ms: Some(agent_ipc::DEFAULT_SEND_TIMEOUT_MS),
			},
			reply,
		};

		// Only source or only destination allowed must fail with NotAllowed.
		for partial in [policy([from_channel]), policy([to_channel])] {
			let (tx, mut rx) = oneshot::channel();
			let cmd = controller.handle_ui_request(
				make_req(tx),
				Instant::now(),
				&ctx,
				&mut state,
				&mut messaging,
				None,
				&tray,
				&partial,
				&mut alerts,
			);
			assert!(cmd.is_none());
			assert_eq!(
				rx.try_recv().unwrap().error.unwrap().code,
				ErrorCode::NotAllowed
			);
		}

		// Both allowed with auto_send = false stages Forward immediately; revoking source prunes it.
		let both = policy([from_channel, to_channel]);
		let (tx1, mut rx1) = oneshot::channel();
		let cmd = controller.handle_ui_request(
			make_req(tx1),
			Instant::now(),
			&ctx,
			&mut state,
			&mut messaging,
			None,
			&tray,
			&both,
			&mut alerts,
		);
		assert!(cmd.is_none());
		let ResponseData::Forward(staged) = rx1.try_recv().unwrap().result.unwrap() else {
			panic!("expected forward result");
		};
		assert_eq!(staged.status, SendStatus::Staged);
		assert!(!staged.retry_safe);
		assert!(matches!(
			messaging.agent_staged_drafts.first().map(|d| &d.kind),
			Some(ui::agent_control::AgentDraftKind::Forward {
				source_channel,
				message_id,
				..
			}) if *source_channel == from_channel && *message_id == source_message
		));
		let only_dest = policy([to_channel]);
		controller.step_staged_drafts(
			rt.handle(),
			&ctx,
			&mut state,
			&mut messaging,
			None,
			&only_dest,
		);
		assert!(messaging.agent_staged_drafts.is_empty());

		// Dismiss removes a staged forward draft cleanly.
		let (tx2, _rx2) = oneshot::channel();
		controller.handle_ui_request(
			make_req(tx2),
			Instant::now(),
			&ctx,
			&mut state,
			&mut messaging,
			None,
			&tray,
			&both,
			&mut alerts,
		);
		let draft_id = messaging.agent_staged_drafts[0].id;
		messaging.agent_draft_action = Some(ui::agent_control::AgentDraftAction::Dismiss(draft_id));
		controller.step_staged_drafts(rt.handle(), &ctx, &mut state, &mut messaging, None, &both);
		assert!(messaging.agent_staged_drafts.is_empty());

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
			&tray,
			&both,
			&mut alerts,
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
		assert!(messaging.agent_staged_drafts.is_empty());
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

	#[test]
	fn staged_drafts_preserve_user_draft_enforce_bounds_prune_and_sanitize_alerts() {
		let rt = tokio::runtime::Builder::new_current_thread()
			.build()
			.unwrap();
		let mut state = test_support::demo_state();
		state.auth = AuthState::Authenticated;
		state.demo = true;
		let channel_id = state
			.channels
			.iter()
			.find(|c| c.supports_text() && state.can_send_to(c.id))
			.unwrap()
			.id;
		state.selected = Some(channel_id);
		state.drafts.insert(channel_id, "My personal draft".into());
		state.reply = Some(Reply::to(Id(42)));

		let ctx = egui::Context::default();
		let mut messaging = ui::MessagingUi::default();
		let tray = tray_window::State::default();
		let mut controller = Controller::new(Err(std::io::Error::other("unused")));
		controller.enabled = true;
		let allowed = policy([channel_id]);
		let mut alerts = Vec::new();

		// Unfocused window generates a bounded OS draft alert and leaves user draft/reply intact.
		let (tx1, mut rx1) = oneshot::channel();
		controller.handle_ui_request(
			UiRequest::Send {
				params: SendParams {
					channel: channel_id.to_string(),
					text: "Initial agent text".into(),
					reply_to: Some("77".into()),
					timeout_ms: None,
				},
				reply: tx1,
			},
			Instant::now(),
			&ctx,
			&mut state,
			&mut messaging,
			None,
			&tray,
			&allowed,
			&mut alerts,
		);
		let ResponseData::Send(staged) = rx1.try_recv().unwrap().result.unwrap() else {
			panic!("expected send result");
		};
		assert_eq!(staged.status, SendStatus::Staged);
		assert!(!staged.retry_safe);
		assert_eq!(alerts.len(), 1);
		assert_eq!(
			state.drafts.get(&channel_id).map(String::as_str),
			Some("My personal draft")
		);
		assert_eq!(state.reply.map(Reply::target), Some(Id(42)));

		// Edit staged draft in place and send; user's personal draft and reply remain untouched.
		let draft_id = messaging.agent_staged_drafts[0].id;
		if let ui::agent_control::AgentDraftKind::Send { text, .. } =
			&mut messaging.agent_staged_drafts[0].kind
		{
			*text = "Edited by owner".into();
		}
		messaging.agent_draft_action = Some(ui::agent_control::AgentDraftAction::Send(draft_id));
		let cmd = controller.step_staged_drafts(
			rt.handle(),
			&ctx,
			&mut state,
			&mut messaging,
			None,
			&allowed,
		);
		assert!(matches!(
			cmd,
			Some(Command::Send {
				channel,
				content,
				reply: Some(reply),
				..
			}) if channel == channel_id && content == "Edited by owner" && reply.target() == Id(77)
		));
		assert!(messaging.agent_staged_drafts.is_empty());
		assert_eq!(
			state.drafts.get(&channel_id).map(String::as_str),
			Some("My personal draft")
		);
		assert_eq!(state.reply.map(Reply::target), Some(Id(42)));

		// Alert is suppressed when destination channel is visibly focused on screen.
		alerts.clear();
		let mut focused_input = egui::RawInput {
			focused: true,
			..Default::default()
		};
		let mut output = ctx.run_ui(focused_input.take(), |_| {});
		output.textures_delta.clear();
		let (tx_vis, _rx_vis) = oneshot::channel();
		controller.handle_ui_request(
			UiRequest::Send {
				params: SendParams {
					channel: channel_id.to_string(),
					text: "Visible channel draft".into(),
					reply_to: None,
					timeout_ms: None,
				},
				reply: tx_vis,
			},
			Instant::now(),
			&ctx,
			&mut state,
			&mut messaging,
			None,
			&tray,
			&allowed,
			&mut alerts,
		);
		assert!(alerts.is_empty());

		// Enforce MAX_STAGED_DRAFTS bound with ErrorCode::Busy.
		for idx in 1..ui::agent_control::MAX_STAGED_DRAFTS {
			let (tx, _rx) = oneshot::channel();
			controller.handle_ui_request(
				UiRequest::Send {
					params: SendParams {
						channel: channel_id.to_string(),
						text: format!("Draft {idx}"),
						reply_to: None,
						timeout_ms: None,
					},
					reply: tx,
				},
				Instant::now(),
				&ctx,
				&mut state,
				&mut messaging,
				None,
				&tray,
				&allowed,
				&mut alerts,
			);
		}
		assert_eq!(
			messaging.agent_staged_drafts.len(),
			ui::agent_control::MAX_STAGED_DRAFTS
		);
		let (tx_full, mut rx_full) = oneshot::channel();
		controller.handle_ui_request(
			UiRequest::Send {
				params: SendParams {
					channel: channel_id.to_string(),
					text: "Overflow draft".into(),
					reply_to: None,
					timeout_ms: None,
				},
				reply: tx_full,
			},
			Instant::now(),
			&ctx,
			&mut state,
			&mut messaging,
			None,
			&tray,
			&allowed,
			&mut alerts,
		);
		assert_eq!(
			rx_full.try_recv().unwrap().error.unwrap().code,
			ErrorCode::Busy
		);

		// Pruning on generation change and connection stop.
		state.generation += 1;
		controller.step_staged_drafts(
			rt.handle(),
			&ctx,
			&mut state,
			&mut messaging,
			None,
			&allowed,
		);
		assert!(messaging.agent_staged_drafts.is_empty());

		// Multibyte + newline + control-char alert stays strictly within platform byte limits.
		let oversized = ui::agent_control::AgentStagedDraft {
			id: 99,
			generation: state.generation,
			account: state.user.as_ref().unwrap().id,
			channel: channel_id,
			destination_label: "频道\n\t".repeat(40),
			can_execute: true,
			kind: ui::agent_control::AgentDraftKind::Send {
				text: "Tiếng Việt\n\r\x07\t".repeat(60),
				reply_to: None,
				mass_mention: true,
			},
		};
		let alert = build_staged_alert(&oversized);
		assert!(alert.title.len() <= ALERT_TITLE_BYTES);
		assert!(alert.body.len() <= ALERT_BODY_BYTES);
		assert!(!alert.title.chars().any(char::is_control));
		assert!(!alert.body.chars().any(char::is_control));
		assert!(alert.body.starts_with("[@everyone/@here] "));
		assert!(alert.body.ends_with('…'));

		// Disabled controller clears remaining drafts.
		messaging.agent_staged_drafts.push(oversized);
		controller.on_connection_stopped(&mut messaging);
		assert!(messaging.agent_staged_drafts.is_empty());
	}

	#[test]
	fn download_attachment_enforces_allowlist_size_and_url_bounds() {
		let mut state = test_support::demo_state();
		state.auth = AuthState::Authenticated;
		state.demo = true;
		let channel_id = state
			.channels
			.iter()
			.find(|c| c.supports_text() && state.can_read_history(c.id))
			.unwrap()
			.id;
		state.selected = Some(channel_id);
		let message_id = Id(901_001);
		let attachment_id = Id(902_002);
		let api = Arc::new(
			DiscordApi::new(Arc::new(
				client_core::auth::SessionSecret::from_owner_input("SYNTHETIC_AGENT_TOKEN".into())
					.unwrap(),
			))
			.unwrap(),
		);
		let make_attachment = |size: u64, url: &str| model::Attachment {
			id: attachment_id,
			filename: "preview.png".into(),
			description: None,
			content_type: Some("image/png".into()),
			size,
			media: model::EmbedMedia {
				url: Some(url.into()),
				proxy_url: None,
				width: 64,
				height: 64,
				..Default::default()
			},
			spoiler: false,
			duration_ms: None,
			waveform: Vec::new(),
		};
		let valid_url = format!(
			"https://cdn.discordapp.com/attachments/{}/{}/preview.png?ex=1&is=2&hm=3",
			channel_id.0, attachment_id.0
		);
		let params = DownloadAttachmentParams {
			channel: channel_id.to_string(),
			message_id: message_id.to_string(),
			attachment_id: attachment_id.to_string(),
			max_bytes: Some(1024),
		};

		// Missing connection/api must return NotConnected.
		let DownloadDispatch::Immediate(not_conn) =
			handle_download_attachment(&state, &policy([channel_id]), None, &params)
		else {
			panic!("expected Immediate NotConnected");
		};
		assert_eq!(not_conn.error.unwrap().code, ErrorCode::NotConnected);

		// Excluded channel must return NotAllowed.
		let DownloadDispatch::Immediate(denied) =
			handle_download_attachment(&state, &policy([]), Some(api.clone()), &params)
		else {
			panic!("expected Immediate NotAllowed");
		};
		assert_eq!(denied.error.unwrap().code, ErrorCode::NotAllowed);

		// Cached attachment exceeding max_bytes must return TooLarge.
		let too_big_id = Id(901_001);
		let mut too_big = sample_message(too_big_id.0, channel_id.0, 10, None);
		too_big.attachments = vec![make_attachment(2048, &valid_url)];
		let _ = state.timeline.insert(too_big, true, false);
		let too_big_params = DownloadAttachmentParams {
			message_id: too_big_id.to_string(),
			..params.clone()
		};
		let DownloadDispatch::Immediate(too_large) = handle_download_attachment(
			&state,
			&policy([channel_id]),
			Some(api.clone()),
			&too_big_params,
		) else {
			panic!("expected Immediate TooLarge");
		};
		assert_eq!(too_large.error.unwrap().code, ErrorCode::TooLarge);

		// Cached attachment with a non-CDN URL must return Forbidden.
		let bad_url_id = Id(901_002);
		let mut bad_url_msg = sample_message(bad_url_id.0, channel_id.0, 10, None);
		bad_url_msg.attachments = vec![make_attachment(512, "https://evil.example/payload.png")];
		let _ = state.timeline.insert(bad_url_msg, true, false);
		let bad_url_params = DownloadAttachmentParams {
			message_id: bad_url_id.to_string(),
			..params.clone()
		};
		let DownloadDispatch::Immediate(forbidden) = handle_download_attachment(
			&state,
			&policy([channel_id]),
			Some(api.clone()),
			&bad_url_params,
		) else {
			panic!("expected Immediate Forbidden");
		};
		assert_eq!(forbidden.error.unwrap().code, ErrorCode::Forbidden);

		// Valid cached attachment dispatches a Stream with bounded max_bytes.
		let good_id = Id(901_003);
		let mut good_msg = sample_message(good_id.0, channel_id.0, 10, None);
		good_msg.attachments = vec![make_attachment(512, &valid_url)];
		let _ = state.timeline.insert(good_msg, true, false);
		let good_params = DownloadAttachmentParams {
			message_id: good_id.to_string(),
			..params
		};
		let DownloadDispatch::Stream {
			channel,
			message_id: mid,
			attachment_id: aid,
			max_bytes,
			cached,
			..
		} = handle_download_attachment(&state, &policy([channel_id]), Some(api), &good_params)
		else {
			panic!("expected Stream dispatch");
		};
		assert_eq!(
			(channel, mid, aid, max_bytes),
			(channel_id, good_id, attachment_id, 1024)
		);
		assert!(cached.is_some());
	}

	#[tokio::test]
	async fn parent_channel_allows_threads_allow_all_and_wait_discovers_new_threads() {
		let mut state = test_support::demo_state();
		state.auth = AuthState::Authenticated;
		state.demo = true;
		let parent_text = state
			.channels
			.iter()
			.find(|c| c.guild.is_some() && c.kind == 0 && state.can_read_history(c.id))
			.expect("demo guild text channel")
			.clone();
		let parent_id = parent_text.id;
		let guild_id = parent_text.guild.unwrap();
		let base_guild = state
			.guilds
			.iter()
			.find(|g| g.id == guild_id)
			.unwrap()
			.clone();

		let forum_id = Id(910_001);
		let mut forum = parent_text.clone();
		forum.id = forum_id;
		forum.kind = 15;
		forum.name = "agent-forum".into();
		forum.parent_id = None;

		let text_thread_id = Id(910_002);
		let mut text_thread = parent_text.clone();
		text_thread.id = text_thread_id;
		text_thread.kind = 11;
		text_thread.name = "text-child".into();
		text_thread.parent_id = Some(parent_id);

		let forum_thread_id = Id(910_003);
		let mut forum_thread = parent_text.clone();
		forum_thread.id = forum_thread_id;
		forum_thread.kind = 11;
		forum_thread.name = "forum-child".into();
		forum_thread.parent_id = Some(forum_id);

		let category_id = Id(910_004);
		let mut category = parent_text.clone();
		category.id = category_id;
		category.kind = 4;
		category.name = "cat".into();
		category.parent_id = None;

		let category_child_id = Id(910_005);
		let mut category_child = parent_text.clone();
		category_child.id = category_child_id;
		category_child.kind = 0;
		category_child.name = "sibling-in-cat".into();
		category_child.parent_id = Some(category_id);

		state
			.channels
			.extend([forum, text_thread, forum_thread, category, category_child]);
		let base_channel_perm = state
			.permissions
			.channels
			.get(&parent_id)
			.cloned()
			.unwrap_or(model::permissions::Channel {
				id: parent_id,
				guild: guild_id,
				overwrites: Some(Vec::new()),
			});
		for ch_id in [forum_id, category_child_id] {
			let mut perm = base_channel_perm.clone();
			perm.id = ch_id;
			state.permissions.channels.insert(ch_id, perm);
		}
		assert!(state.can_view(forum_id));
		assert!(state.can_read_history(forum_thread_id));
		assert!(state.can_view(category_child_id));

		let api = Arc::new(
			DiscordApi::new(Arc::new(
				client_core::auth::SessionSecret::from_owner_input("SYNTHETIC_AGENT_TOKEN".into())
					.unwrap(),
			))
			.unwrap(),
		);
		let parent_policy = policy([parent_id, forum_id, category_id]);

		// handle_channels exposes parent text channel + both threads, never forum container or category child.
		let resp = handle_channels(&state, &parent_policy, &ChannelsParams::default());
		let Some(ResponseData::Channels(list)) = resp.result else {
			panic!("expected channels result");
		};
		let ids: BTreeSet<String> = list.channels.into_iter().map(|c| c.id).collect();
		assert!(ids.contains(&parent_id.to_string()));
		assert!(ids.contains(&text_thread_id.to_string()));
		assert!(ids.contains(&forum_thread_id.to_string()));
		assert!(!ids.contains(&forum_id.to_string()));
		assert!(!ids.contains(&category_child_id.to_string()));

		// Messages and attachment downloads allow inherited threads, reject forum container as Forbidden,
		// and reject non-thread category children as NotAllowed.
		let msgs_forum = handle_messages(
			&state,
			&parent_policy,
			None,
			&MessagesParams {
				channel: forum_id.to_string(),
				after: None,
				before: None,
				limit: None,
			},
		);
		let MessagesDispatch::Immediate(forum_err) = msgs_forum else {
			panic!("expected Immediate Forbidden for forum container");
		};
		assert_eq!(forum_err.error.unwrap().code, ErrorCode::Forbidden);

		let msgs_cat_child = handle_messages(
			&state,
			&parent_policy,
			None,
			&MessagesParams {
				channel: category_child_id.to_string(),
				after: None,
				before: None,
				limit: None,
			},
		);
		let MessagesDispatch::Immediate(cat_err) = msgs_cat_child else {
			panic!("expected Immediate NotAllowed for category child");
		};
		assert_eq!(cat_err.error.unwrap().code, ErrorCode::NotAllowed);

		let msgs_thread = handle_messages(
			&state,
			&parent_policy,
			None,
			&MessagesParams {
				channel: forum_thread_id.to_string(),
				after: None,
				before: None,
				limit: None,
			},
		);
		let MessagesDispatch::Immediate(thread_res) = msgs_thread else {
			panic!("expected Immediate NotConnected for unopened demo thread");
		};
		assert_eq!(thread_res.error.unwrap().code, ErrorCode::NotConnected);

		let dl_forum = handle_download_attachment(
			&state,
			&parent_policy,
			Some(api.clone()),
			&DownloadAttachmentParams {
				channel: forum_id.to_string(),
				message_id: "1".into(),
				attachment_id: "2".into(),
				max_bytes: Some(1024),
			},
		);
		let DownloadDispatch::Immediate(dl_forum_err) = dl_forum else {
			panic!("expected Immediate Forbidden for forum attachment download");
		};
		assert_eq!(dl_forum_err.error.unwrap().code, ErrorCode::Forbidden);

		let dl_cat_child = handle_download_attachment(
			&state,
			&parent_policy,
			Some(api.clone()),
			&DownloadAttachmentParams {
				channel: category_child_id.to_string(),
				message_id: "1".into(),
				attachment_id: "2".into(),
				max_bytes: Some(1024),
			},
		);
		let DownloadDispatch::Immediate(dl_cat_err) = dl_cat_child else {
			panic!("expected Immediate NotAllowed for category child attachment download");
		};
		assert_eq!(dl_cat_err.error.unwrap().code, ErrorCode::NotAllowed);

		// Wait scope on a forum container expands to watch the forum and its threads.
		let forum_scope = resolve_wait_targets(&state, &parent_policy, &[forum_id.to_string()])
			.expect("forum wait scope should succeed");
		assert!(forum_scope.watched_parents.contains(&forum_id));
		assert_eq!(
			forum_scope.targets.get(&forum_thread_id),
			Some(&Some(forum_id))
		);
		assert!(!forum_scope.targets.contains_key(&forum_id));

		// allow_all Status reports allow_all: true and effective accessible conversation count.
		let ctx = egui::Context::default();
		let mut messaging = ui::MessagingUi::default();
		let tray = tray_window::State::default();
		let mut controller = Controller::new(Err(std::io::Error::other("unused")));
		controller.enabled = true;
		let allow_all_policy = AllowPolicy {
			allow_all: true,
			allowed_channels: BTreeSet::new(),
		};
		let mut alerts = Vec::new();
		let (status_tx, mut status_rx) = oneshot::channel();
		controller.handle_ui_request(
			UiRequest::Status { reply: status_tx },
			Instant::now(),
			&ctx,
			&mut state,
			&mut messaging,
			None,
			&tray,
			&allow_all_policy,
			&mut alerts,
		);
		let ResponseData::Status(status) = status_rx.try_recv().unwrap().result.unwrap() else {
			panic!("expected Status result");
		};
		assert!(status.allow_all);
		assert!(status.allowed_channel_count > 0);

		// compute_watched_guilds covers configured guild, clears when disabled, and caps at MAX_WATCHED_GUILDS.
		assert_eq!(
			compute_watched_guilds(true, &state, &policy([parent_id])),
			BTreeSet::from([guild_id])
		);
		assert!(compute_watched_guilds(false, &state, &allow_all_policy).is_empty());
		let base_guild_perm = state.permissions.guilds.get(&guild_id).cloned().unwrap();
		for idx in 0..(discord_gateway::MAX_WATCHED_GUILDS as u64 + 6) {
			let gid = Id(920_000 + idx);
			let ch_id = Id(930_000 + idx);
			let mut g = base_guild.clone();
			g.id = gid;
			g.name = format!("G{idx}");
			state.guilds.push(g);
			let mut g_perm = base_guild_perm.clone();
			g_perm.id = gid;
			g_perm.owner = state.user.as_ref().map(|u| u.id);
			state.permissions.guilds.insert(gid, g_perm);
			let mut ch = parent_text.clone();
			ch.id = ch_id;
			ch.guild = Some(gid);
			ch.name = format!("ch-{idx}");
			ch.parent_id = None;
			state.channels.push(ch);
			state.permissions.channels.insert(
				ch_id,
				model::permissions::Channel {
					id: ch_id,
					guild: gid,
					overwrites: Some(Vec::new()),
				},
			);
		}
		assert_eq!(
			compute_watched_guilds(true, &state, &allow_all_policy).len(),
			discord_gateway::MAX_WATCHED_GUILDS
		);

		// run_wait_stream dynamically discovers a new thread under a watched parent and delivers its message.
		let account_id = state.user.as_ref().unwrap().id;
		let new_thread_id = Id(940_001);
		let (session_tx, session_rx) = watch::channel(SessionSnapshot {
			enabled: true,
			generation: 1,
			account_id: Some(account_id),
			allow_all: false,
			allowed_channels: Arc::new(BTreeSet::from([parent_id])),
		});
		let (events_tx, events_rx) = broadcast::channel(8);
		let wait_discover = tokio::spawn(run_wait_stream(
			account_id,
			1,
			BTreeMap::new(),
			BTreeSet::from([parent_id]),
			false,
			false,
			None,
			false,
			Duration::from_secs(5),
			Vec::new(),
			None,
			events_rx,
			session_rx,
		));
		tokio::task::yield_now().await;
		let _ = events_tx.send(AgentLiveEvent::ChannelsDiscovered(Arc::from([
			crate::connection::DiscoveredChannel {
				id: new_thread_id,
				parent_id: Some(parent_id),
				is_dm: false,
			},
		])));
		tokio::task::yield_now().await;
		let _ = events_tx.send(AgentLiveEvent::Message(Arc::new(sample_message(
			950_001,
			new_thread_id.0,
			account_id.0,
			None,
		))));
		let discovered = wait_discover.await.unwrap();
		let Some(ResponseData::Wait(wait_res)) = discovered.result else {
			panic!("expected Wait result from discovered thread, got {discovered:?}");
		};
		assert!(!wait_res.timed_out);
		assert_eq!(wait_res.events.len(), 1);
		assert_eq!(wait_res.events[0].channel_id, new_thread_id.to_string());
		assert_eq!(wait_res.events[0].kind, WaitEventKind::Message);

		// Revoking the watched parent cancels run_wait_stream with NotAllowed.
		let wait_parent_revoke = tokio::spawn(run_wait_stream(
			account_id,
			1,
			BTreeMap::new(),
			BTreeSet::from([parent_id]),
			false,
			false,
			None,
			false,
			Duration::from_secs(5),
			Vec::new(),
			None,
			events_tx.subscribe(),
			session_tx.subscribe(),
		));
		tokio::task::yield_now().await;
		session_tx.send_modify(|s| s.allowed_channels = Arc::new(BTreeSet::new()));
		assert_eq!(
			wait_parent_revoke.await.unwrap().error.unwrap().code,
			ErrorCode::NotAllowed
		);

		// Disabling allow_all cancels a watch_all wait with NotAllowed.
		session_tx.send_modify(|s| s.allow_all = true);
		let wait_all_revoke = tokio::spawn(run_wait_stream(
			account_id,
			1,
			BTreeMap::new(),
			BTreeSet::new(),
			true,
			false,
			None,
			false,
			Duration::from_secs(5),
			Vec::new(),
			None,
			events_tx.subscribe(),
			session_tx.subscribe(),
		));
		tokio::task::yield_now().await;
		session_tx.send_modify(|s| s.allow_all = false);
		assert_eq!(
			wait_all_revoke.await.unwrap().error.unwrap().code,
			ErrorCode::NotAllowed
		);
	}
}
