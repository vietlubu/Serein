//! Bounded, session-only composer and visible-author member lookups.
use crate::{Command, State, auth::Failure};
use model::{Id, Member};

pub const LIMIT: usize = 100;
pub const MAX_BYTES: usize = 128 * 1024;
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
	pub guild: Id,
	pub channel: Id,
	pub query: String,
	pub users: Vec<Id>,
	pub nonce: u64,
	pub slot: usize,
}
impl Request {
	pub fn valid(&self) -> bool {
		self.guild.0 != 0
			&& self.channel.0 != 0
			&& match self.slot {
				0 => {
					self.users.is_empty()
						&& !self.query.is_empty()
						&& self.query.len() <= 256
						&& self.query.chars().count() <= 64
						&& !self.query.chars().any(char::is_control)
				}
				1 => {
					self.query.is_empty()
						&& !self.users.is_empty()
						&& self.users.len() <= LIMIT
						&& self.users.iter().all(|id| id.0 != 0)
						&& self.users.windows(2).all(|ids| ids[0] < ids[1])
				}
				_ => false,
			}
	}
}
#[derive(Default)]
pub struct View {
	pub request: Option<Request>,
	pub rows: Vec<Member>,
	pub finished: bool,
	pub error: Option<&'static str>,
}
impl State {
	/// Conversations whose composers may search members: the open channel and the peeked thread.
	fn composes_in(&self, channel: Id) -> bool {
		self.selected == Some(channel)
			|| self
				.thread_pane()
				.is_some_and(|pane| pane.thread == channel)
	}
	/// Limit forward-note lookups to the active source and its chosen writable destination.
	pub fn set_forward_mention_target(&mut self, message: Id, target: Option<Id>) {
		let next = target
			.filter(|target| self.can_forward(message) && self.can_compose(*target))
			.map(|target| (self.generation, message, target));
		if self.forward_mention_target != next {
			if let Some((_, _, old)) = self.forward_mention_target
				&& self.member_search[0]
					.request
					.as_ref()
					.is_some_and(|r| r.channel == old)
			{
				self.member_search[0] = View::default();
			}
			self.forward_mention_target = next;
		}
	}

	fn searches_in(&self, channel: Id, slot: usize) -> bool {
		self.composes_in(channel)
			|| slot == 0
				&& self
					.forward_mention_target
					.is_some_and(|(generation, message, target)| {
						generation == self.generation
							&& target == channel
							&& self.can_forward(message)
							&& self.can_compose(channel)
					})
	}

	pub fn search_members(&mut self, channel: Id, query: &str, slot: usize) -> Option<Command> {
		let guild = self.channel(channel)?.guild?;
		if slot != 0
			|| !self.gateway_connected
			|| !self.can_view(channel)
			|| !self.searches_in(channel, slot)
		{
			return None;
		}
		self.member_search_nonce = self.member_search_nonce.wrapping_add(1);
		let request = Request {
			guild,
			channel,
			query: query.to_owned(),
			users: vec![],
			nonce: self.member_search_nonce,
			slot,
		};
		if !request.valid() {
			return None;
		}
		self.member_search[slot] = View {
			request: Some(request.clone()),
			..Default::default()
		};
		Some(Command::MemberSearch(request))
	}
	pub fn request_author_members(&mut self, users: &[Id]) -> Option<Command> {
		let channel = self.selected?;
		let guild = self.channel(channel)?.guild?;
		if self.demo || !self.gateway_connected || !self.can_view(channel) {
			return None;
		}
		// The peek and its parent share a guild. Use one request so neither view replaces
		// the other's results. At most 50 distinct authors come from the peek.
		let pane = self.thread_pane().filter(|pane| {
			self.channel(pane.thread).is_some_and(|thread| {
				thread.parent_id == Some(channel) && thread.guild == Some(guild)
			}) && self.can_read_history(pane.thread)
		});
		let thread_authors = pane.iter().flat_map(|pane| {
			pane.messages
				.iter()
				.rev()
				.filter(|message| message.kind != 21 && !message.author.webhook)
				.map(|message| message.author.id)
		});
		let mut seen = std::collections::BTreeSet::new();
		let mut users: Vec<_> = thread_authors
			.chain(users.iter().copied())
			.filter(|id| id.0 != 0 && seen.insert(*id))
			.take(LIMIT)
			.collect();
		users.sort_unstable();
		let view = &self.member_search[1];
		if users.is_empty()
			|| view.request.as_ref().is_some_and(|request| {
				request.channel == channel
					&& request.guild == guild
					&& (!view.finished || users.iter().all(|user| request.users.contains(user)))
			}) {
			return None;
		}
		self.member_search_nonce = self.member_search_nonce.wrapping_add(1);
		let request = Request {
			guild,
			channel,
			query: String::new(),
			users,
			nonce: self.member_search_nonce,
			slot: 1,
		};
		let rows = if view
			.request
			.as_ref()
			.is_some_and(|old| old.channel == channel && old.guild == guild)
		{
			std::mem::take(&mut self.member_search[1].rows)
		} else {
			vec![]
		};
		self.member_search[1] = View {
			rows,
			request: Some(request.clone()),
			..Default::default()
		};
		Some(Command::MemberSearch(request))
	}
	pub(crate) fn searched_members(
		&mut self,
		request: Request,
		result: Result<Vec<Member>, Failure>,
	) {
		if !request.valid()
			|| !self.searches_in(request.channel, request.slot)
			|| !self.gateway_connected
			|| !self.can_view(request.channel)
			|| self.channel(request.channel).and_then(|c| c.guild) != Some(request.guild)
			|| self.member_search[request.slot].request.as_ref() != Some(&request)
		{
			return;
		}
		self.member_search[request.slot].finished = true;
		match result {
			Ok(rows)
				if rows.len() <= LIMIT
					&& rows.iter().all(Member::valid)
					&& (request.users.is_empty()
						|| rows
							.iter()
							.all(|member| request.users.contains(&member.user.id)))
					&& rows.iter().map(Member::bytes).sum::<usize>() <= MAX_BYTES =>
			{
				if request.slot == 1 {
					// Only a lookup issued after the unconfirmed write may reconcile it;
					// an older in-flight result can predate the save.
					let fresh = request.nonce > self.nickname_reconcile_after;
					for member in &rows {
						if fresh {
							// A fresh author lookup reconciles an unconfirmed write for that member,
							// so nickname-only moderators (who cannot load the settings page) can
							// edit again after checking the current nickname.
							self.server_admin
								.reconcile_nickname(request.guild, member.user.id);
						}
						self.timeline.apply_author_membership(
							member.user.id,
							&member.roles,
							member.nick.as_deref(),
						);
					}
				}
				self.member_search[request.slot].rows = rows;
			}
			Ok(_) => {
				self.member_search[request.slot].error =
					Some("Member search exceeded its safety limit");
			}
			Err(error) => self.member_search[request.slot].error = Some(error.label()),
		}
	}
}
