//! Explicit forwards reuse the bounded send lifecycle without touching composer drafts.
use crate::{Command, Pending, State, auth::AuthState};
use model::{Delivery, Id};

impl State {
	pub fn can_forward(&self, message: Id) -> bool {
		self.auth == AuthState::Authenticated
			&& self.gateway_connected
			&& self.message(message).is_some_and(|m| {
				self.showing(m.channel)
					&& self.can_read_history(m.channel)
					&& matches!(m.kind, 0 | 19 | 20 | 23)
					&& !m.ephemeral
					&& !m.unsupported
					&& !m.extra_content.poll
			})
	}

	pub fn prepare_forward(&mut self, message: Id, targets: &[Id], note: &str) -> Vec<Command> {
		let count = targets.len() * if note.trim().is_empty() { 1 } else { 2 };
		if !self.can_forward(message)
			|| targets.is_empty()
			|| targets.len() > 5
			|| targets
				.iter()
				.enumerate()
				.any(|(i, id)| !self.can_compose(*id) || targets[..i].contains(id))
			|| !model::message_options::valid(note, self.content_limit(), note.trim().is_empty())
			|| self.pending.len() + count > 64
			|| self.draft_bytes() + count * (note.len() + 128 + size_of::<Pending>())
				> crate::MAX_DRAFT_BYTES
		{
			self.status = "Forward unavailable: check destinations, connection and message limits";
			return Vec::new();
		}
		let source = self
			.message(message)
			.expect("checked by can_forward")
			.channel;
		let guild = self.channel(source).and_then(|c| c.guild);
		let mut commands = Vec::with_capacity(count);
		for &channel in targets {
			for content in
				std::iter::once(None).chain((!note.trim().is_empty()).then_some(Some(note)))
			{
				self.send_sequence += 1;
				let epoch = std::time::SystemTime::now()
					.duration_since(std::time::UNIX_EPOCH)
					.unwrap_or_default()
					.as_millis();
				let nonce = crate::fingerprint::nonce(epoch, self.send_sequence);
				self.pending.push(Pending {
					sticker: None,
					channel,
					content: content.unwrap_or("Forwarded message").into(),
					draft_content: None,
					attachments: Vec::new(),
					nonce: nonce.clone(),
					delivery: Delivery::Sending,
					confirmed: None,
					reply: None,
					reason: None,
				});
				commands.push(if let Some(content) = content {
					Command::Send {
						sticker: None,
						channel,
						content: content.into(),
						nonce,
						reply: None,
					}
				} else {
					Command::Forward {
						source,
						message,
						guild,
						channel,
						nonce,
					}
				});
			}
		}
		commands
	}

	/// Validate an external forward request without mutating `self.status` or UI state.
	/// For unopened source channels where `message` is not resident locally, Discord stays
	/// authoritative over message existence and forwardability.
	pub fn validate_external_forward(
		&self,
		source: Id,
		message: Id,
		target: Id,
	) -> Result<Option<Id>, &'static str> {
		if self.auth != AuthState::Authenticated || !(self.gateway_connected || self.demo) {
			return Err("Forwarding is unavailable with the current connection");
		}
		if source.0 == 0 || message.0 == 0 || target.0 == 0 {
			return Err("Invalid channel or message ID");
		}
		let Some(source_channel) = self.channel(source) else {
			return Err("Source conversation not found");
		};
		if !self.can_read_history(source) {
			return Err("Cannot read the source conversation");
		}
		if let Some(loaded) = self.message(message)
			&& (loaded.channel != source
				|| !matches!(loaded.kind, 0 | 19 | 20 | 23)
				|| loaded.ephemeral
				|| loaded.unsupported
				|| loaded.extra_content.poll)
		{
			return Err("This message cannot be forwarded");
		}
		if !self.can_send_to(target) {
			return Err("Sending is unavailable in the destination conversation");
		}
		if self
			.slowmode_remaining(target, std::time::Instant::now())
			.is_some()
		{
			return Err("Slowmode is on; wait before forwarding");
		}
		if self.pending.len() + 1 > 64
			|| self.draft_bytes() + 128 + size_of::<Pending>() > crate::MAX_DRAFT_BYTES
		{
			return Err("Forward queue is full");
		}
		Ok(source_channel.guild)
	}

	/// Queue an external forward without disturbing `self.status`, drafts, replies, or `search_target`.
	pub fn prepare_external_forward(
		&mut self,
		source: Id,
		message: Id,
		target: Id,
	) -> Option<Command> {
		let guild = self
			.validate_external_forward(source, message, target)
			.ok()?;
		self.send_sequence += 1;
		let epoch = std::time::SystemTime::now()
			.duration_since(std::time::UNIX_EPOCH)
			.unwrap_or_default()
			.as_millis();
		let nonce = crate::fingerprint::nonce(epoch, self.send_sequence);
		self.pending.push(Pending {
			sticker: None,
			channel: target,
			content: "Forwarded message".into(),
			draft_content: None,
			attachments: Vec::new(),
			nonce: nonce.clone(),
			delivery: Delivery::Sending,
			confirmed: None,
			reply: None,
			reason: None,
		});
		Some(Command::Forward {
			source,
			message,
			guild,
			channel: target,
			nonce,
		})
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use model::{Channel, User};

	#[test]
	fn external_forward_validates_bounds_and_preserves_ui_state() {
		let dm = |id| Channel {
			user_limit: None,
			bitrate: None,
			topic: None,
			slowmode: 0,
			id: Id(id),
			guild: None,
			parent_id: None,
			kind: 1,
			name: format!("DM {id}"),
			position: 0,
			recipients: vec![],
			last_message: None,
			icon: None,
			member_list_id: None,
			tags: None,
			message_count: None,
			owner: None,
		};
		let mut state = State {
			auth: AuthState::Authenticated,
			gateway_connected: true,
			user: Some(User {
				username: None,
				primary_guild: None,
				cosmetics: None,
				id: Id(2),
				name: "Owner".into(),
				avatar: None,
				webhook: false,
				kind: Default::default(),
				discriminator: 0,
			}),
			channels: vec![dm(10), dm(20)],
			selected: Some(Id(10)),
			status: "Keep me",
			..Default::default()
		};
		state.drafts.insert(Id(10), "my draft".into());
		state.reply = Some(crate::Reply::to(Id(50)));
		state.search_target = Some(Id(77));

		// Missing source or zero ID fails without mutating status.
		assert!(
			state
				.validate_external_forward(Id(0), Id(1), Id(20))
				.is_err()
		);
		assert!(
			state
				.validate_external_forward(Id(999), Id(1), Id(20))
				.is_err()
		);
		assert_eq!(state.status, "Keep me");

		// Loaded ephemeral message is rejected.
		let mut ephemeral = crate::tests::message(42);
		ephemeral.channel = Id(10);
		ephemeral.ephemeral = true;
		state.timeline.insert(ephemeral, false, false).unwrap();
		assert!(
			state
				.validate_external_forward(Id(10), Id(42), Id(20))
				.is_err()
		);
		assert_eq!(state.status, "Keep me");

		// Unloaded message ID in a readable source channel prepares Command::Forward cleanly.
		let cmd = state
			.prepare_external_forward(Id(10), Id(555), Id(20))
			.expect("forward command");
		assert!(matches!(
			cmd,
			Command::Forward {
				source: Id(10),
				message: Id(555),
				guild: None,
				channel: Id(20),
				..
			}
		));
		assert_eq!(
			state.drafts.get(&Id(10)).map(String::as_str),
			Some("my draft")
		);
		assert_eq!(state.reply.map(crate::Reply::target), Some(Id(50)));
		assert_eq!(state.search_target, Some(Id(77)));
		assert_eq!(state.status, "Keep me");
	}
}
