//! `/export`: bounded, multi-page history read handed to the desktop host for saving as a log file.
use crate::{Command, State, auth::AuthState, auth::Failure};
use model::{Id, Message};

pub const DEFAULT_COUNT: u16 = 200;
pub const MAX_COUNT: u16 = 2_000;
pub const MAX_ALL_MESSAGES: usize = 5_000;
pub const PAGE_LIMIT: u8 = 100;
pub const MAX_PAGES: usize = 100;
/// Single-page budget; stays well under `MAX_EVENT_BYTES` (4 MiB), which would stop the connection.
pub const MAX_PAGE_BYTES: usize = 2 << 20;
pub const MAX_TOTAL_BYTES: usize = 16 << 20;
pub const MAX_OUTPUT_BYTES: usize = 16 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
	Count(u16),
	All,
}

impl Scope {
	pub fn max_messages(self) -> usize {
		match self {
			Self::Count(count) => usize::from(count.clamp(1, MAX_COUNT)),
			Self::All => MAX_ALL_MESSAGES,
		}
	}
}

/// One bounded REST page, newest first, as Discord returns messages.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Page {
	pub messages: Vec<Message>,
	/// True when the transport cut the page short to stay under `MAX_PAGE_BYTES`.
	pub truncated: bool,
}

/// Loaded history ready for formatting and saving; newest first.
pub struct Loaded {
	pub channel: Id,
	pub job: u64,
	pub messages: Vec<Message>,
	pub reached_start: bool,
	pub truncated: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
	Empty,
	Failed(&'static str),
}

struct Pending {
	channel: Id,
	job: u64,
	page_request: u64,
	scope: Scope,
	target: usize,
	pages: usize,
	bytes: usize,
	before: Option<Id>,
	reading: bool,
	last_limit: u8,
	truncated: bool,
}

#[derive(Default)]
pub struct Export {
	sequence: u64,
	pending: Option<Pending>,
	messages: Vec<Message>,
	next_command: Option<Command>,
	ready: Option<Loaded>,
	outcome: Option<Outcome>,
}

impl State {
	/// Starts one bounded export of `channel`; only one export may run or wait on the save dialog.
	pub fn request_export(&mut self, channel: Id, scope: Scope) -> Result<Command, &'static str> {
		if self.export.pending.is_some() {
			return Err("export-error-already-running");
		}
		if self
			.channel(channel)
			.is_some_and(|c| matches!(c.kind, 15 | 16))
		{
			return Err("export-error-forum");
		}
		if !self.can_read_history(channel) {
			return Err("export-error-no-history");
		}
		if !(self.demo || (self.auth == AuthState::Authenticated && self.gateway_connected)) {
			return Err("export-error-disconnected");
		}
		let request = self.export.sequence.wrapping_add(1);
		self.export.sequence = request;
		let target = scope.max_messages();
		let limit = target.min(usize::from(PAGE_LIMIT)) as u8;
		self.export.pending = Some(Pending {
			channel,
			job: request,
			page_request: request,
			scope,
			target,
			pages: 0,
			bytes: 0,
			before: None,
			reading: true,
			last_limit: limit,
			truncated: false,
		});
		self.export.messages.clear();
		self.export.next_command = None;
		self.export.ready = None;
		self.export.outcome = None;
		self.status = "export-running";
		self.revision += 1;
		Ok(Command::ExportHistory {
			channel,
			before: None,
			limit,
			request,
		})
	}

	pub(crate) fn apply_export_history(
		&mut self,
		channel: Id,
		request: u64,
		result: Result<Page, Failure>,
	) {
		let matches = self
			.export
			.pending
			.as_ref()
			.is_some_and(|p| p.channel == channel && p.page_request == request && p.reading);
		if !matches {
			return;
		}
		let mut pending = self.export.pending.take().expect("checked pending");
		pending.reading = false;

		let page = match result {
			Ok(page) => page,
			Err(_) => {
				self.fail_export("export-error-load");
				return;
			}
		};
		if !self.can_read_history(channel) {
			self.fail_export("export-error-no-history");
			return;
		}
		if page.messages.len() > usize::from(pending.last_limit) {
			self.fail_export("export-error-invalid-page");
			return;
		}
		let mut cursor = pending.before;
		for message in &page.messages {
			if message.id.0 == 0
				|| message.channel != channel
				|| cursor.is_some_and(|before| message.id >= before)
			{
				self.fail_export("export-error-invalid-page");
				return;
			}
			cursor = Some(message.id);
		}

		let page_len = page.messages.len();
		let mut added = 0usize;
		let mut hit_budget = false;
		for message in page.messages {
			if self.export.messages.len() >= pending.target {
				break;
			}
			let entry_bytes = size_of::<Message>().saturating_add(message.bytes());
			if pending.bytes.saturating_add(entry_bytes) > MAX_TOTAL_BYTES {
				pending.truncated = true;
				hit_budget = true;
				break;
			}
			pending.bytes += entry_bytes;
			pending.before = Some(message.id);
			self.export.messages.push(message);
			added += 1;
		}
		if page.truncated && added == 0 {
			pending.truncated = true;
			hit_budget = true;
		}
		pending.pages += 1;

		let full_page = page_len == usize::from(pending.last_limit);
		let reached_start = !full_page && !page.truncated;
		let reached_target = self.export.messages.len() >= pending.target;
		let reached_page_cap = pending.pages >= MAX_PAGES && !reached_start;
		if (reached_target && pending.scope == Scope::All && (full_page || page.truncated))
			|| reached_page_cap
		{
			pending.truncated = true;
		}

		if reached_start || hit_budget || reached_target || reached_page_cap {
			if self.export.messages.is_empty() {
				self.export.outcome = Some(Outcome::Empty);
				self.status = "export-empty";
			} else {
				self.export.ready = Some(Loaded {
					channel,
					job: pending.job,
					messages: std::mem::take(&mut self.export.messages),
					reached_start,
					truncated: pending.truncated,
				});
				self.export.pending = Some(pending);
				self.status = "export-running";
			}
		} else if !(self.demo || (self.auth == AuthState::Authenticated && self.gateway_connected))
		{
			self.fail_export("export-error-disconnected");
			return;
		} else {
			let next_limit =
				(pending.target - self.export.messages.len()).min(usize::from(PAGE_LIMIT)) as u8;
			let next_request = self.export.sequence.wrapping_add(1);
			self.export.sequence = next_request;
			pending.page_request = next_request;
			pending.last_limit = next_limit;
			pending.reading = true;
			self.export.next_command = Some(Command::ExportHistory {
				channel,
				before: pending.before,
				limit: next_limit,
				request: next_request,
			});
			self.export.pending = Some(pending);
			self.status = "export-running";
		}
		self.revision += 1;
	}

	fn fail_export(&mut self, status: &'static str) {
		self.export.messages.clear();
		self.export.next_command = None;
		self.export.ready = None;
		self.export.outcome = Some(Outcome::Failed(status));
		self.status = status;
		self.revision += 1;
	}

	pub fn take_export_next(&mut self) -> Option<Command> {
		self.export.next_command.take()
	}

	pub fn take_export_ready(&mut self) -> Option<Loaded> {
		self.export.ready.take()
	}

	pub fn take_export_outcome(&mut self) -> Option<Outcome> {
		self.export.outcome.take()
	}

	/// Releases the single export slot once the save dialog completes or fails.
	pub fn finish_export(&mut self, channel: Id, job: u64, status: &'static str) {
		if self
			.export
			.pending
			.as_ref()
			.is_some_and(|p| p.channel == channel && p.job == job)
		{
			self.export.pending = None;
			self.export.messages.clear();
			self.export.next_command = None;
			self.export.ready = None;
			self.status = status;
			self.revision += 1;
		}
	}

	/// An export of `channel` is fetching history or waiting for the save dialog.
	pub fn export_running(&self, channel: Id) -> bool {
		self.export
			.pending
			.as_ref()
			.is_some_and(|p| p.channel == channel)
	}

	pub fn export_running_job(&self, channel: Id, job: u64) -> bool {
		self.export
			.pending
			.as_ref()
			.is_some_and(|p| p.channel == channel && p.job == job)
	}

	/// Frees a slot whose history read died with its connection; an already-loaded export waiting
	/// on the native save dialog keeps going until `finish_export`.
	pub(crate) fn cancel_export_read(&mut self) {
		if self.export.pending.as_ref().is_some_and(|p| p.reading) {
			self.export.pending = None;
			self.export.messages.clear();
			self.export.next_command = None;
			self.export.ready = None;
			self.export.outcome = Some(Outcome::Failed("export-error-disconnected"));
			self.status = "export-error-disconnected";
			self.revision += 1;
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use model::{Channel, Freshness, Guild};

	fn channel(id: u64, kind: u8) -> Channel {
		Channel {
			user_limit: None,
			bitrate: None,
			slowmode: 0,
			id: Id(id),
			guild: Some(Id(1)),
			owner: None,
			parent_id: None,
			kind,
			name: "Synthetic".into(),
			topic: None,
			position: 0,
			recipients: vec![],
			last_message: None,
			icon: None,
			member_list_id: None,
			tags: None,
			message_count: None,
		}
	}

	fn message(id: u64, channel: u64) -> Message {
		let mut message = crate::tests::message(id);
		message.channel = Id(channel);
		message
	}

	fn state() -> State {
		let mut state = State {
			auth: AuthState::Authenticated,
			gateway_connected: true,
			freshness: Freshness::Fresh,
			selected: Some(Id(10)),
			user: Some(crate::tests::message(1).author),
			guilds: vec![Guild {
				banner: None,
				premium_tier: None,
				premium_subscription_count: None,
				premium_progress_bar_enabled: None,
				default_message_notifications: None,
				stickers: None,
				emojis: None,
				id: Id(1),
				name: "Synthetic".into(),
				icon: None,
			}],
			channels: vec![channel(10, 0), channel(20, 15)],
			..State::default()
		};
		crate::tests::grant_permissions(&mut state);
		state
	}

	fn page(ids: impl Iterator<Item = u64>, channel: u64) -> Page {
		Page {
			messages: ids.map(|id| message(id, channel)).collect(),
			truncated: false,
		}
	}

	#[test]
	fn export_pages_validates_bounds_and_handles_disconnect_and_permissions() {
		let mut state = state();
		assert_eq!(
			state.request_export(Id(20), Scope::Count(10)).err(),
			Some("export-error-forum")
		);

		// Single slot lock, stale request ignored, foreign/non-decreasing page rejected.
		let Ok(Command::ExportHistory {
			channel: Id(10),
			before: None,
			limit: 100,
			request,
		}) = state.request_export(Id(10), Scope::Count(150))
		else {
			panic!("expected initial export page request");
		};
		assert_eq!(
			state.request_export(Id(10), Scope::Count(10)).err(),
			Some("export-error-already-running")
		);
		state.apply_export_history(Id(10), request + 1, Ok(page([500].into_iter(), 10)));
		assert!(state.export_running(Id(10)));
		assert!(state.take_export_ready().is_none());
		state.apply_export_history(Id(10), request, Ok(page([500].into_iter(), 99)));
		assert_eq!(
			state.take_export_outcome(),
			Some(Outcome::Failed("export-error-invalid-page"))
		);

		// Multi-page Count stops at requested count with cursor progression.
		let Ok(Command::ExportHistory { request, .. }) =
			state.request_export(Id(10), Scope::Count(120))
		else {
			panic!("expected export request");
		};
		state.apply_export_history(Id(10), request, Ok(page((201..=300).rev(), 10)));
		let Some(Command::ExportHistory {
			before: Some(Id(201)),
			limit: 20,
			request: second,
			..
		}) = state.take_export_next()
		else {
			panic!("expected second page request");
		};
		// Non-decreasing ID relative to cursor is rejected.
		state.apply_export_history(Id(10), second, Ok(page([201].into_iter(), 10)));
		assert_eq!(
			state.take_export_outcome(),
			Some(Outcome::Failed("export-error-invalid-page"))
		);

		// Exact multiple of 100 ends cleanly with reached_start on trailing empty page.
		let Ok(Command::ExportHistory { request, .. }) = state.request_export(Id(10), Scope::All)
		else {
			panic!("expected all-history export request");
		};
		state.apply_export_history(Id(10), request, Ok(page((1..=100).rev(), 10)));
		let Some(Command::ExportHistory {
			before: Some(Id(1)),
			limit: 100,
			request: trailing,
			..
		}) = state.take_export_next()
		else {
			panic!("expected trailing page check");
		};
		state.apply_export_history(Id(10), trailing, Ok(Page::default()));
		let loaded = state.take_export_ready().expect("loaded history");
		assert_eq!(loaded.messages.len(), 100);
		assert!(loaded.reached_start && !loaded.truncated);
		// Already-loaded export waiting on save dialog survives disconnect.
		state.apply(crate::Envelope {
			generation: state.generation,
			event: crate::Event::Disconnected,
		});
		assert!(state.export_running_job(Id(10), loaded.job));
		state.finish_export(Id(10), loaded.job, "");
		assert!(!state.export_running(Id(10)));
		state.gateway_connected = true;

		// Scope::All sets truncated when hitting MAX_ALL_MESSAGES.
		let Ok(Command::ExportHistory {
			mut request,
			mut limit,
			..
		}) = state.request_export(Id(10), Scope::All)
		else {
			panic!("expected all-history request");
		};
		let mut top = 6_000u64;
		let loaded = loop {
			let start = top - u64::from(limit) + 1;
			state.apply_export_history(Id(10), request, Ok(page((start..=top).rev(), 10)));
			top -= u64::from(limit);
			if let Some(loaded) = state.take_export_ready() {
				break loaded;
			}
			let Some(Command::ExportHistory {
				request: next_req,
				limit: next_limit,
				..
			}) = state.take_export_next()
			else {
				panic!("expected next page or loaded result");
			};
			request = next_req;
			limit = next_limit;
		};
		assert_eq!(loaded.messages.len(), MAX_ALL_MESSAGES);
		assert!(!loaded.reached_start && loaded.truncated);
		state.finish_export(Id(10), loaded.job, "");

		// MAX_TOTAL_BYTES truncates oversized reads cleanly.
		let Ok(Command::ExportHistory { mut request, .. }) =
			state.request_export(Id(10), Scope::All)
		else {
			panic!("expected byte-budget request");
		};
		let mut top = 2_000u64;
		let loaded = loop {
			let mut msgs = Vec::with_capacity(100);
			for id in (top - 99..=top).rev() {
				let mut m = message(id, 10);
				m.content = "x".repeat(16_000);
				msgs.push(m);
			}
			top -= 100;
			state.apply_export_history(
				Id(10),
				request,
				Ok(Page {
					messages: msgs,
					truncated: false,
				}),
			);
			if let Some(loaded) = state.take_export_ready() {
				break loaded;
			}
			let Some(Command::ExportHistory {
				request: next_req, ..
			}) = state.take_export_next()
			else {
				panic!("expected next page or byte-truncated result");
			};
			request = next_req;
		};
		assert!(loaded.truncated && !loaded.reached_start);
		assert!(loaded.messages.len() < MAX_ALL_MESSAGES);
		state.finish_export(Id(10), loaded.job, "");

		// Mid-export permission revocation drops buffered messages.
		let Ok(Command::ExportHistory { request, .. }) = state.request_export(Id(10), Scope::All)
		else {
			panic!("expected export request for permission test");
		};
		state.permissions = crate::permissions::Permissions::default();
		state.apply_export_history(Id(10), request, Ok(page([10].into_iter(), 10)));
		assert_eq!(
			state.take_export_outcome(),
			Some(Outcome::Failed("export-error-no-history"))
		);
		assert!(!state.export_running(Id(10)));

		// Disconnect cancels an in-flight history read.
		crate::tests::grant_permissions(&mut state);
		let Ok(Command::ExportHistory { .. }) = state.request_export(Id(10), Scope::Count(50))
		else {
			panic!("expected export request for disconnect test");
		};
		state.apply(crate::Envelope {
			generation: state.generation,
			event: crate::Event::Disconnected,
		});
		assert!(!state.export_running(Id(10)));
		assert_eq!(
			state.take_export_outcome(),
			Some(Outcome::Failed("export-error-disconnected"))
		);
	}
}
