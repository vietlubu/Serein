//! Local slash commands. Server application commands are resolved separately.
use client_core::{Command, MAX_DRAFT_BYTES, State};
use model::Id;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Builtin {
	Export,
	Gif,
	Me,
	Msg,
	Shrug,
	Spoiler,
	Sticker,
	Summary,
	Tableflip,
	Unflip,
}

impl Builtin {
	pub fn available(self, state: &State, channel: Id) -> bool {
		state.can_compose(channel)
	}
}

pub(super) struct Descriptor {
	pub command: Builtin,
	pub name: &'static str,
	pub description: &'static str,
	pub usage: &'static str,
}

pub(super) const ALL: &[Descriptor] = &[
	Descriptor {
		command: Builtin::Export,
		name: "export",
		description: "slash-builtin-export",
		usage: "/export [count|all]",
	},
	Descriptor {
		command: Builtin::Gif,
		name: "gif",
		description: "slash-builtin-gif",
		usage: "/gif [search]",
	},
	Descriptor {
		command: Builtin::Me,
		name: "me",
		description: "slash-builtin-me",
		usage: "/me text",
	},
	Descriptor {
		command: Builtin::Msg,
		name: "msg",
		description: "slash-builtin-msg",
		usage: "/msg @user [message]",
	},
	Descriptor {
		command: Builtin::Shrug,
		name: "shrug",
		description: "slash-builtin-shrug",
		usage: "/shrug [text]",
	},
	Descriptor {
		command: Builtin::Spoiler,
		name: "spoiler",
		description: "slash-builtin-spoiler",
		usage: "/spoiler text",
	},
	Descriptor {
		command: Builtin::Sticker,
		name: "sticker",
		description: "slash-builtin-sticker",
		usage: "/sticker [search]",
	},
	Descriptor {
		command: Builtin::Summary,
		name: "summary",
		description: "Privately summarize recent messages.",
		usage: "/summary [count] [instruction]",
	},
	Descriptor {
		command: Builtin::Tableflip,
		name: "tableflip",
		description: "slash-builtin-tableflip",
		usage: "/tableflip [text]",
	},
	Descriptor {
		command: Builtin::Unflip,
		name: "unflip",
		description: "slash-builtin-unflip",
		usage: "/unflip [text]",
	},
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Invocation<'a> {
	pub command: Builtin,
	pub arguments: &'a str,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Action<'a> {
	Text(String),
	Gifs(&'a str),
	Stickers(&'a str),
	Message { recipient: &'a str, text: &'a str },
	Summary { count: u16, instruction: &'a str },
	Export(client_core::export::Scope),
}

/// Completion is only active for the leading command token, never inline text.
pub(super) fn query(draft: &str) -> Option<&str> {
	let query = draft.strip_prefix('/')?;
	(!query.chars().any(char::is_whitespace)).then_some(query)
}

/// Unknown commands remain available for server application-command lookup.
pub(super) fn parse(draft: &str) -> Option<Invocation<'_>> {
	let (name, arguments) = split_word(draft.strip_prefix('/')?);
	let command = ALL.iter().find(|entry| entry.name == name)?.command;
	Some(Invocation { command, arguments })
}

fn split_word(text: &str) -> (&str, &str) {
	let end = text.find(char::is_whitespace).unwrap_or(text.len());
	(&text[..end], text[end..].trim_start())
}

impl<'a> Invocation<'a> {
	pub fn action(self) -> Result<Action<'a>, &'static str> {
		const TOO_LONG: &str = "The slash command result exceeds the message length limit.";
		if self.arguments.len() > client_core::MAX_CONTENT * 4
			|| self.arguments.chars().count() > client_core::MAX_CONTENT
		{
			return Err(TOO_LONG);
		}
		let text = self.arguments;
		let content = match self.command {
			Builtin::Gif | Builtin::Sticker if text.chars().count() > 64 => {
				return Err("Use up to 64 characters in a GIF or sticker search.");
			}
			Builtin::Gif => return Ok(Action::Gifs(text)),
			Builtin::Sticker => return Ok(Action::Stickers(text)),
			Builtin::Summary => {
				// A leading all-digit word is the count; any other text is the instruction.
				let (first, rest) = split_word(text.trim());
				return if !first.is_empty() && first.bytes().all(|b| b.is_ascii_digit()) {
					first
						.parse()
						.ok()
						.filter(|count| (1..=client_core::summary::MAX_COUNT).contains(count))
						.map(|count| Action::Summary {
							count,
							instruction: rest.trim_end(),
						})
						.ok_or("Use a number from 1 to 500: /summary [count] [instruction]")
				} else {
					Ok(Action::Summary {
						count: client_core::summary::DEFAULT_COUNT,
						instruction: text.trim(),
					})
				};
			}
			Builtin::Export => {
				let trimmed = text.trim();
				return if trimmed.is_empty() {
					Ok(Action::Export(client_core::export::Scope::Count(
						client_core::export::DEFAULT_COUNT,
					)))
				} else if trimmed.eq_ignore_ascii_case("all") {
					Ok(Action::Export(client_core::export::Scope::All))
				} else if trimmed.bytes().all(|b| b.is_ascii_digit()) {
					trimmed
						.parse()
						.ok()
						.filter(|count| (1..=client_core::export::MAX_COUNT).contains(count))
						.map(|count| Action::Export(client_core::export::Scope::Count(count)))
						.ok_or("export-invalid-usage")
				} else {
					Err("export-invalid-usage")
				};
			}
			Builtin::Msg => {
				let (recipient, text) = split_word(text);
				if recipient.is_empty() {
					return Err("Choose a recipient: /msg @user [message]");
				}
				return Ok(Action::Message { recipient, text });
			}
			Builtin::Me | Builtin::Spoiler if text.trim().is_empty() => {
				return Err("Add some text after the slash command.");
			}
			Builtin::Me => format!("*{text}*"),
			Builtin::Spoiler => format!("||{text}||"),
			Builtin::Shrug | Builtin::Tableflip | Builtin::Unflip => {
				// Escape Markdown punctuation so the emoticon survives message rendering.
				let emoticon = match self.command {
					Builtin::Shrug => r"¯\\\_(ツ)\_/¯",
					Builtin::Tableflip => "(╯°□°)╯︵ ┻━┻",
					_ => "┬─┬ ノ( ゜-゜ノ)",
				};
				if text.is_empty() {
					emoticon.to_owned()
				} else {
					format!("{text} {emoticon}")
				}
			}
		};
		if content.chars().count() > client_core::MAX_CONTENT {
			return Err(TOO_LONG);
		}
		Ok(Action::Text(content))
	}
}

/// One pending DM handoff, bounded by the composer's 2,000-character input limit.
pub(super) struct PendingMessage {
	peek: bool,
	generation: u64,
	user: Id,
	origin: Id,
	source: String,
	text: String,
}

fn direct_channel(state: &State, user: Id) -> Option<Id> {
	state.channels.iter().find_map(|channel| {
		(channel.guild.is_none()
			&& channel.kind == 1
			&& channel.recipients.len() == 1
			&& channel.recipients[0].id == user)
			.then_some(channel.id)
	})
}

fn recipient(state: &State, channel: Id, query: &str) -> Result<Id, &'static str> {
	let token = query
		.strip_prefix("<@")
		.and_then(|text| text.strip_suffix('>'))
		.map(|text| text.strip_prefix('!').unwrap_or(text))
		.unwrap_or(query);
	let id = token.parse::<u64>().ok().filter(|id| *id != 0).map(Id);
	let name = query.strip_prefix('@').unwrap_or(query);
	let known = crate::mentions::known_users(state, channel);
	let mut found = None;
	for user in known.iter().chain(state.friends()).chain(
		state
			.channels
			.iter()
			.flat_map(|channel| &channel.recipients),
	) {
		if user.webhook
			|| state.user.as_ref().is_some_and(|owner| owner.id == user.id)
			|| state.user_blocked(user.id) == Some(true)
		{
			continue;
		}
		let matches = id.map_or_else(
			|| {
				user.name.eq_ignore_ascii_case(name)
					|| state
						.friend_username(user.id)
						.is_some_and(|username| username.eq_ignore_ascii_case(name))
			},
			|id| id == user.id,
		);
		if matches {
			if found.is_some_and(|id| id != user.id) {
				return Err("Several users match. Use a user mention or ID with /msg.");
			}
			found = Some(user.id);
		}
	}
	found.ok_or("User not found. Use a known user's mention, ID, or exact username with /msg.")
}

impl crate::MessagingUi {
	pub(super) fn handle_builtin_slash(
		&mut self,
		state: &mut State,
		channel: Id,
		ctx: &egui::Context,
		commands: &mut Vec<Command>,
	) -> bool {
		let Some(source) = state
			.drafts
			.get(&channel)
			.filter(|text| parse(text).is_some())
		else {
			return false;
		};
		let source = source.clone();
		let invocation = parse(&source).expect("recognized builtin");
		if !invocation.command.available(state, channel) {
			state.status = crate::slash_commands::NO_PERMISSION;
			return true;
		}
		let action = match invocation.action() {
			Ok(action) => action,
			Err(error) => {
				state.status = error;
				if invocation.command == Builtin::Export {
					self.toasts.push(
						crate::design::Level::Error,
						crate::i18n::translate_if_key(error),
					);
				}
				return true;
			}
		};
		if state.selected != Some(channel) || self.editing.is_some() || self.upload_busy {
			state.status = "Finish editing or uploading before using a slash command.";
			return true;
		}
		match action {
			Action::Text(content) => {
				if self.parked_attachment_channels.contains(&channel) {
					self.attachment_target = Some(channel);
					return true;
				}
				let original_bytes = state.drafts.get(&channel).map_or(0, String::capacity);
				if state.draft_bytes().saturating_sub(original_bytes) + content.capacity()
					> MAX_DRAFT_BYTES
				{
					state.status =
						"Slash command exceeds the session input budget. Your draft was kept.";
					return true;
				}
				let original = state.drafts.insert(channel, content).expect("source draft");
				let files = if self.has_staged_files(state, channel) {
					self.selected_files()
				} else {
					Vec::new()
				};
				let names: Vec<_> = files.iter().map(|(name, _)| name.as_str()).collect();
				if let Some(command) = state.prepare_send_with_attachments(&names) {
					if !files.is_empty() {
						self.stage_pending_upload(ctx, &command);
					}
					self.clear_draft(state, channel);
					self.timeline.follow_latest(state);
					commands.push(command);
				} else {
					state.drafts.insert(channel, original);
				}
			}
			Action::Gifs(query) => {
				self.emoji_picker.open_gifs(query);
				self.clear_draft(state, channel);
			}
			Action::Stickers(query) => {
				self.emoji_picker.search_stickers(query);
				self.clear_draft(state, channel);
			}
			Action::Summary { count, instruction } => {
				match state.request_summary(channel, count, instruction) {
					Ok(command) => {
						self.clear_draft(state, channel);
						commands.push(command);
					}
					Err(error) => state.status = error,
				}
			}
			Action::Export(scope) => match state.request_export(channel, scope) {
				Ok(command) => {
					self.clear_draft(state, channel);
					commands.push(command);
				}
				Err(error) => {
					state.status = error;
					self.toasts.push(
						crate::design::Level::Error,
						crate::i18n::translate_if_key(error),
					);
				}
			},
			Action::Message { recipient, text } => {
				self.open_slash_direct(state, channel, &source, recipient, text, false, commands);
			}
		}
		true
	}

	#[allow(clippy::too_many_arguments)]
	pub(super) fn open_slash_direct(
		&mut self,
		state: &mut State,
		channel: Id,
		source: &str,
		query: &str,
		text: &str,
		peek: bool,
		commands: &mut Vec<Command>,
	) -> bool {
		if self.has_staged_files(state, channel) {
			state.status = "Send or remove the selected attachments before using /msg.";
			return false;
		}
		if self.slash_direct.is_some() {
			state.status = "Wait for the previous direct message to open.";
			return false;
		}
		let user = match recipient(state, channel, query) {
			Ok(user) => user,
			Err(error) => {
				state.status = error;
				return false;
			}
		};
		if state
			.draft_bytes()
			.saturating_add(source.len())
			.saturating_add(text.len())
			> MAX_DRAFT_BYTES
		{
			state.status = "Clear some draft space before using /msg. Your draft was kept.";
			return false;
		}
		let pending = PendingMessage {
			peek,
			generation: state.generation,
			user,
			origin: channel,
			source: source.to_owned(),
			text: text.to_owned(),
		};
		if let Some(target) = direct_channel(state, user) {
			if let Err(error) = self.check_slash_direct(state, &pending, target) {
				state.status = error;
				return false;
			}
			commands.extend(state.select(target));
			if state.selected == Some(target) {
				self.stage_slash_direct(state, pending, target);
				return true;
			}
		} else if state.friend(user).is_none() {
			state.status = "Open a DM with this user first, or choose a friend with /msg.";
		} else if let Some(command) = state.open_friend_dm(user) {
			self.slash_direct = Some(pending);
			commands.push(command);
		}
		false
	}

	pub(super) fn finish_slash_direct(&mut self, state: &mut State) {
		let Some(pending) = self.slash_direct.take() else {
			return;
		};
		let origin = if pending.peek {
			self.peek_draft()
				.filter(|(thread, _)| *thread == pending.origin)
				.map(|(_, draft)| draft)
		} else {
			state.drafts.get(&pending.origin).map(String::as_str)
		};
		if pending.generation != state.generation || origin != Some(pending.source.as_str()) {
			return;
		}
		if let Some(target) =
			direct_channel(state, pending.user).filter(|id| state.selected == Some(*id))
		{
			match self.check_slash_direct(state, &pending, target) {
				Ok(()) => self.stage_slash_direct(state, pending, target),
				Err(error) => state.status = error,
			}
		} else if state.showing(pending.origin) && state.user_action_pending() {
			self.slash_direct = Some(pending);
		}
	}

	fn check_slash_direct(
		&self,
		state: &State,
		pending: &PendingMessage,
		target: Id,
	) -> Result<(), &'static str> {
		if !pending.text.is_empty()
			&& target != pending.origin
			&& state
				.drafts
				.get(&target)
				.is_some_and(|text| !text.is_empty())
		{
			return Err(
				"This DM already has a draft. Your /msg text was kept in the original conversation.",
			);
		}
		if !pending.text.is_empty()
			&& !state.drafts.contains_key(&target)
			&& state.drafts.len() >= 64
			&& self.draft_restore_pending
		{
			return Err("Draft budget full. Clear an existing draft before using /msg.");
		}
		let source_bytes = if pending.peek {
			0
		} else {
			state
				.drafts
				.get(&pending.origin)
				.map_or(0, String::capacity)
		};
		if state.draft_bytes().saturating_sub(source_bytes) + pending.text.capacity()
			> MAX_DRAFT_BYTES
		{
			return Err("Clear some draft space before using /msg. Your draft was kept.");
		}
		Ok(())
	}

	fn stage_slash_direct(&mut self, state: &mut State, pending: PendingMessage, target: Id) {
		if pending.peek {
			self.thread_pane
				.clear_unsent(pending.origin, &pending.source);
		} else {
			self.clear_draft(state, pending.origin);
		}
		if !pending.text.is_empty() {
			state.drafts.insert(target, pending.text);
			self.draft_changes.push(target);
		}
		self.focus_switched_composer = true;
		state.status = "Direct message opened. Review the message, then press Enter to send.";
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn builtins_preserve_text_resolve_actions_and_reject_invalid_input() {
		assert_eq!(query("/"), Some(""));
		assert_eq!(query("/shr"), Some("shr"));
		for literal in ["look /shrug", " /me hi", "/meow", "/unknown", "//me"] {
			assert_eq!(parse(literal), None);
		}
		assert_eq!(query("/me text"), None);
		for (input, expected) in [
			("/me  ahoj 世界\n🙂", "*ahoj 世界\n🙂*"),
			("/spoiler secret", "||secret||"),
		] {
			assert_eq!(
				parse(input).unwrap().action(),
				Ok(Action::Text(expected.into()))
			);
		}
		assert_eq!(
			parse("/gif cats").unwrap().action(),
			Ok(Action::Gifs("cats"))
		);
		assert_eq!(
			parse("/sticker").unwrap().action(),
			Ok(Action::Stickers(""))
		);
		assert_eq!(
			parse("/msg <@42> hello 世界").unwrap().action(),
			Ok(Action::Message {
				recipient: "<@42>",
				text: "hello 世界"
			})
		);
		for (input, count, instruction) in [
			("/summary", client_core::summary::DEFAULT_COUNT, ""),
			("/summary 50", 50, ""),
			(
				"/summary 100 Hãy dùng tiếng Việt",
				100,
				"Hãy dùng tiếng Việt",
			),
			(
				"/summary Hãy dùng tiếng Việt",
				client_core::summary::DEFAULT_COUNT,
				"Hãy dùng tiếng Việt",
			),
		] {
			assert_eq!(
				parse(input).unwrap().action(),
				Ok(Action::Summary { count, instruction })
			);
		}
		for (input, expected) in [
			(
				"/export",
				client_core::export::Scope::Count(client_core::export::DEFAULT_COUNT),
			),
			("/export 50", client_core::export::Scope::Count(50)),
			("/export 2000", client_core::export::Scope::Count(2_000)),
			("/export all", client_core::export::Scope::All),
			("/export ALL", client_core::export::Scope::All),
		] {
			assert_eq!(parse(input).unwrap().action(), Ok(Action::Export(expected)));
		}
		for input in [
			"/me",
			"/spoiler\n\t",
			"/msg",
			"/summary 0",
			"/summary 501",
			"/summary 99999",
			"/export 0",
			"/export 2001",
			"/export foo",
			"/export 50 extra",
		] {
			assert!(parse(input).unwrap().action().is_err());
		}
		let fits = format!("/me {}", "🙂".repeat(client_core::MAX_CONTENT - 2));
		assert!(parse(&fits).unwrap().action().is_ok());
		let exceeds = format!("/shrug {}", "x".repeat(client_core::MAX_CONTENT - 7));
		assert!(parse(&exceeds).unwrap().action().is_err());
	}

	#[test]
	fn execution_sends_text_preserves_rejected_drafts_and_stages_direct_messages() {
		let mut state = test_support::demo_state();
		let mut ui = crate::MessagingUi::default();
		let ctx = egui::Context::default();
		let mut commands = Vec::new();
		let origin = state.selected.unwrap();
		state.drafts.insert(origin, "/me hello 世界".into());
		assert!(ui.handle_builtin_slash(&mut state, origin, &ctx, &mut commands));
		assert!(
			matches!(&commands[0], Command::Send { content, channel, .. }
			if content == "*hello 世界*" && *channel == origin)
		);
		assert!(!state.drafts.contains_key(&origin));
		commands.clear();

		state.demo = false;
		state.gateway_connected = false;
		state
			.drafts
			.insert(origin, "/spoiler send during recovery".into());
		assert!(ui.handle_builtin_slash(&mut state, origin, &ctx, &mut commands));
		assert!(
			matches!(&commands[0], Command::Send { content, channel, .. }
			if content == "||send during recovery||" && *channel == origin)
		);
		assert!(!state.drafts.contains_key(&origin));
		commands.clear();
		state.auth = client_core::auth::AuthState::Expired;
		state.drafts.insert(origin, "/spoiler keep me".into());
		assert!(ui.handle_builtin_slash(&mut state, origin, &ctx, &mut commands));
		assert_eq!(state.drafts[&origin], "/spoiler keep me");
		assert!(commands.is_empty());
		state.auth = client_core::auth::AuthState::Authenticated;
		state.demo = true;

		ui.preview_attachment("keep.txt", 1, None);
		state.drafts.insert(origin, "/gif cats".into());
		assert!(ui.handle_builtin_slash(&mut state, origin, &ctx, &mut commands));
		assert!(!state.drafts.contains_key(&origin));
		assert_eq!(ui.selected_files(), vec![("keep.txt".into(), 1)]);
		assert!(commands.is_empty());
		ui.attachment = None;
		ui.attachment_files.clear();

		let dm = state
			.channels
			.iter()
			.find(|channel| channel.kind == 1)
			.unwrap()
			.clone();
		let source = format!("/msg <@{}> hello", dm.recipients[0].id);
		state.drafts.insert(origin, source.clone());
		state.drafts.insert(dm.id, "existing draft".into());
		assert!(ui.handle_builtin_slash(&mut state, origin, &ctx, &mut commands));
		assert_eq!(state.drafts[&origin], source);
		assert_eq!(state.drafts[&dm.id], "existing draft");
		assert_eq!(state.selected, Some(origin));
		state.drafts.remove(&dm.id);
		assert!(ui.handle_builtin_slash(&mut state, origin, &ctx, &mut commands));
		assert_eq!(state.selected, Some(dm.id));
		assert_eq!(state.drafts[&dm.id], "hello");
		assert!(!state.drafts.contains_key(&origin));
		assert!(
			!commands
				.iter()
				.any(|command| matches!(command, Command::Send { .. }))
		);

		state.select(origin);
		commands.clear();
		state
			.drafts
			.insert(origin, "/msg robin.synthetic new conversation".into());
		assert!(ui.handle_builtin_slash(&mut state, origin, &ctx, &mut commands));
		let Command::UserAction {
			action: client_core::user_actions::Action::OpenDm(user),
			request,
			..
		} = commands.remove(0)
		else {
			panic!("expected an explicit open-DM action");
		};
		assert!(ui.slash_direct.is_some());
		let mut opened = dm;
		opened.id = Id(991);
		opened.recipients = vec![state.friend(user).unwrap().clone()];
		state.apply(client_core::Envelope {
			generation: state.generation,
			event: client_core::Event::UserAction(client_core::user_actions::Event::DmOpened {
				user,
				request,
				result: Ok(Box::new(opened)),
			}),
		});
		state.select_opened_dm();
		ui.finish_slash_direct(&mut state);
		assert_eq!(state.selected, Some(Id(991)));
		assert_eq!(state.drafts[&Id(991)], "new conversation");
		assert!(!state.drafts.contains_key(&origin));
		assert!(ui.slash_direct.is_none());
	}
}
