//! Formats loaded conversation history as a bounded plain-text log and saves it via a native dialog.
use eframe::egui;
use model::{Id, Message};
use std::{
	collections::HashMap, fmt::Write as _, future::Future, io::Write as _, path::PathBuf,
	sync::mpsc,
};

const HEADER_RESERVE_BYTES: usize = 4 * 1024;
const MAX_FILENAME_STEM_CHARS: usize = 60;

pub struct Run {
	pub generation: u64,
	pub channel: Id,
	pub job: u64,
	pub work: Work,
}

pub enum Work {
	Saving(mpsc::Receiver<SaveOutcome>),
}

pub enum SaveOutcome {
	Saved {
		path: PathBuf,
		count: usize,
		truncated: bool,
	},
	Cancelled,
	Failed,
}

pub struct FormattedLog {
	pub text: String,
	pub count: usize,
	pub truncated: bool,
}

/// Returns the thread starter message when the export reached the start of a thread.
pub fn thread_starter(
	state: &client_core::State,
	channel: Id,
	reached_start: bool,
) -> Option<&Message> {
	if !reached_start {
		return None;
	}
	let conversation = state.channel(channel)?;
	if !matches!(conversation.kind, 10..=12) {
		return None;
	}
	if state.selected == Some(channel) {
		state.thread_starter()
	} else {
		let parent = conversation.parent_id?;
		(state.selected == Some(parent) && state.can_read_history(parent))
			.then(|| state.timeline.get(channel))
			.flatten()
	}
}

pub fn default_filename(
	state: &client_core::State,
	channel: Id,
	now: time::OffsetDateTime,
) -> String {
	let raw = state
		.channel(channel)
		.map_or("chat-export", |c| state.conversation_name(c));
	let mut stem = String::new();
	let mut prev_dash = false;
	for ch in raw.chars() {
		if ch.is_alphanumeric() || ch == '_' {
			stem.push(ch);
			prev_dash = false;
		} else if (ch.is_whitespace() || ch == '-') && !prev_dash && !stem.is_empty() {
			stem.push('-');
			prev_dash = true;
		}
		if stem.chars().count() >= MAX_FILENAME_STEM_CHARS {
			break;
		}
	}
	let stem = stem.trim_matches(['-', '_', '.']);
	let stem = if stem.is_empty() { "chat-export" } else { stem };
	let name = format!(
		"{stem}-{:04}{:02}{:02}-{:02}{:02}{:02}Z.log",
		now.year(),
		u8::from(now.month()),
		now.day(),
		now.hour(),
		now.minute(),
		now.second(),
	);
	platform::save::safe_filename(&name)
}

/// Formats `messages` (newest first) into a UTF-8 plain-text log ordered oldest first.
/// Stops adding older entries once `export::MAX_OUTPUT_BYTES` would be exceeded.
pub fn format_log(
	state: &client_core::State,
	channel: Id,
	messages: &[Message],
	starter: Option<&Message>,
	truncated: bool,
	exported_at: time::OffsetDateTime,
) -> FormattedLog {
	let starter_already_present = starter.is_some_and(|s| messages.iter().any(|m| m.id == s.id));
	let mut ordered: Vec<(&Message, bool)> =
		Vec::with_capacity(messages.len() + usize::from(starter.is_some()));
	for message in messages {
		if let Some(s) = starter
			&& !starter_already_present
			&& message.kind == 21
			&& (message.id == s.id || message.reply_to == Some(s.id))
		{
			continue;
		}
		ordered.push((message, starter.is_some_and(|s| s.id == message.id)));
	}
	if let Some(s) = starter
		&& !starter_already_present
	{
		ordered.push((s, true));
	}

	let mut by_id: HashMap<Id, &Message> = HashMap::with_capacity(ordered.len());
	for &(message, _) in &ordered {
		by_id.insert(message.id, message);
	}

	let budget = client_core::export::MAX_OUTPUT_BYTES.saturating_sub(HEADER_RESERVE_BYTES);
	let mut body_bytes = 0usize;
	let mut entries: Vec<String> = Vec::with_capacity(ordered.len());
	let mut oldest_ts: Option<i64> = None;
	let mut newest_ts: Option<i64> = None;
	let mut output_truncated = false;

	for (message, is_starter) in ordered {
		let entry = format_message(state, channel, message, is_starter, &by_id);
		if body_bytes.saturating_add(entry.len()) > budget {
			output_truncated = true;
			break;
		}
		let secs = model::threads::snowflake_ms(message.id) / 1000;
		oldest_ts = Some(secs);
		if newest_ts.is_none() {
			newest_ts = Some(secs);
		}
		body_bytes += entry.len();
		entries.push(entry);
	}
	entries.reverse();

	let truncated = truncated || output_truncated;
	let count = entries.len();
	let header = format_header(
		state,
		channel,
		exported_at,
		count,
		oldest_ts.zip(newest_ts),
		truncated,
	);
	let mut text = String::with_capacity(header.len() + body_bytes);
	text.push_str(&header);
	for entry in entries {
		text.push_str(&entry);
	}
	FormattedLog {
		text,
		count,
		truncated,
	}
}

fn format_header(
	state: &client_core::State,
	channel: Id,
	exported_at: time::OffsetDateTime,
	count: usize,
	range: Option<(i64, i64)>,
	truncated: bool,
) -> String {
	let mut out = String::from("Serein Chat Export\n");
	let conversation = state.channel(channel);
	if let Some(guild) = conversation
		.and_then(|c| c.guild)
		.and_then(|id| state.guild(id))
	{
		let _ = writeln!(out, "Server: {}", clean_meta(&guild.name));
	}
	if let Some(parent) = conversation
		.filter(|c| matches!(c.kind, 10..=12))
		.and_then(|c| c.parent_id)
		.and_then(|id| state.channel(id))
		.filter(|p| state.can_view(p.id))
	{
		let _ = writeln!(
			out,
			"Parent: #{}",
			clean_meta(state.conversation_name(parent))
		);
	}
	let name = conversation.map_or("unknown", |c| state.conversation_name(c));
	let label = match conversation.map(|c| c.kind) {
		Some(10..=12) => format!("{} (thread)", clean_meta(name)),
		Some(1) => format!("{} (direct message)", clean_meta(name)),
		Some(3) => format!("{} (group DM)", clean_meta(name)),
		_ => format!("#{} (channel)", clean_meta(name)),
	};
	let _ = writeln!(out, "Conversation: {label}");
	let _ = writeln!(out, "Channel ID: {channel}");
	let _ = writeln!(out, "Exported at: {}", format_datetime(exported_at));
	let _ = writeln!(out, "Messages: {count}");
	if let Some((oldest, newest)) = range {
		let _ = writeln!(
			out,
			"Range: {} .. {}",
			format_unix(oldest),
			format_unix(newest)
		);
	}
	if truncated {
		let _ = writeln!(
			out,
			"Note: Export truncated at safety limit; newest messages kept."
		);
	}
	out.push('\n');
	out
}

fn format_message(
	state: &client_core::State,
	channel: Id,
	message: &Message,
	is_starter: bool,
	by_id: &HashMap<Id, &Message>,
) -> String {
	let mut out = String::new();
	let secs = model::threads::snowflake_ms(message.id) / 1000;
	let _ = write!(
		out,
		"[{}] {}",
		format_unix(secs),
		clean_meta(state.message_author_name(message))
	);
	if let Some(badge) = message.author.account_label() {
		let _ = write!(out, " [{badge}]");
	}
	if is_starter {
		out.push_str(" (thread starter)");
	}
	if let Some(reply_id) = message.reply_to {
		let parent = by_id.get(&reply_id).copied().or_else(|| {
			(state.selected == Some(channel))
				.then(|| state.timeline.get(reply_id))
				.flatten()
		});
		if let Some(parent) = parent {
			let _ = write!(
				out,
				" (replying to {})",
				clean_meta(state.message_author_name(parent))
			);
		} else if message.reply_deleted {
			out.push_str(" (replying to deleted message)");
		} else {
			let _ = write!(out, " (replying to message {reply_id})");
		}
	}
	if message.forwarded {
		out.push_str(" (forwarded)");
	}
	if message.edited {
		out.push_str(" (edited)");
	}

	let content = normalize_newlines(&resolve_mentions(state, message));
	if !content.is_empty() {
		out.push_str(": ");
		push_indented_lines(&mut out, &content, "  ");
	}
	out.push('\n');

	for attachment in &message.attachments {
		let url = attachment
			.media
			.url
			.as_deref()
			.or(attachment.media.proxy_url.as_deref())
			.filter(|u| !u.is_empty());
		let _ = write!(
			out,
			"  [Attachment] {} ({})",
			clean_meta(&attachment.filename),
			format_size(attachment.size)
		);
		if let Some(url) = url {
			let _ = write!(out, " - {}", clean_meta(url));
		}
		out.push('\n');
		if let Some(description) = attachment
			.description
			.as_deref()
			.filter(|d| !d.trim().is_empty())
		{
			let normalized = normalize_newlines(description);
			out.push_str("  [Attachment description] ");
			push_indented_lines(&mut out, &normalized, "    ");
			out.push('\n');
		}
	}

	for embed in &message.embeds {
		let mut parts = Vec::new();
		if let Some(author) = embed.author.as_ref().filter(|a| !a.name.is_empty()) {
			parts.push(clean_meta(&author.name));
		}
		if let Some(title) = embed.title.as_deref().filter(|t| !t.is_empty()) {
			parts.push(clean_meta(title));
		} else if parts.is_empty()
			&& let Some(provider) = embed.provider.as_ref().filter(|p| !p.name.is_empty())
		{
			parts.push(clean_meta(&provider.name));
		}
		let embed_url = embed
			.url
			.as_deref()
			.filter(|u| !u.is_empty())
			.map(clean_meta);
		out.push_str("  [Embed]");
		if !parts.is_empty() {
			out.push(' ');
			out.push_str(&parts.join(" · "));
		}
		if let Some(url) = embed_url.as_deref() {
			let _ = write!(out, " - {url}");
		}
		out.push('\n');
		if let Some(description) = embed.description.as_deref().filter(|d| !d.is_empty()) {
			let normalized = normalize_newlines(description);
			out.push_str("    ");
			push_indented_lines(&mut out, &normalized, "    ");
			out.push('\n');
		}
		for field in &embed.fields {
			let name = clean_meta(&field.name);
			let value = normalize_newlines(&field.value);
			let _ = write!(out, "    {name}: ");
			push_indented_lines(&mut out, &value, "      ");
			out.push('\n');
		}
		for (label, media) in [
			("Image", &embed.image),
			("Video", &embed.video),
			("Audio", &embed.audio),
		] {
			if let Some(url) = media
				.as_ref()
				.and_then(|m| m.url.as_deref().or(m.proxy_url.as_deref()))
				.filter(|u| !u.is_empty())
				&& Some(clean_meta(url)).as_deref() != embed_url.as_deref()
			{
				let _ = writeln!(out, "    [{label}] {}", clean_meta(url));
			}
		}
		if let Some(footer) = embed.footer.as_ref().filter(|f| !f.text.is_empty()) {
			let _ = writeln!(out, "    [Footer] {}", clean_meta(&footer.text));
		}
	}

	for sticker in &message.sticker_items {
		let _ = writeln!(out, "  [Sticker] {}", clean_meta(&sticker.name));
	}

	if let Some(poll) = &message.poll {
		let _ = writeln!(out, "  [Poll] {}", clean_meta(&poll.question));
		for answer in &poll.answers {
			let emoji = answer
				.media
				.emoji
				.as_ref()
				.map(|e| format!("{} ", clean_meta(&e.label())))
				.unwrap_or_default();
			let text = clean_meta(&answer.media.text);
			let _ = write!(out, "    - {emoji}{text}");
			if poll.results_known {
				let word = if answer.votes == 1 { "vote" } else { "votes" };
				let _ = write!(out, " ({} {word})", answer.votes);
			}
			out.push('\n');
		}
	}

	if let Some(reactions) = &message.reactions
		&& !reactions.is_empty()
	{
		let summary: Vec<String> = reactions
			.iter()
			.map(|r| format!("{} {}", clean_meta(&r.emoji.label()), r.count))
			.collect();
		let _ = writeln!(out, "  [Reactions] {}", summary.join(", "));
	}

	out
}

fn resolve_mentions(state: &client_core::State, message: &Message) -> String {
	let mut text = message.display_text().into_owned();
	for user in &message.mentions {
		let replacement = format!("@{}", user.name);
		text = text
			.replace(&format!("<@{}>", user.id), &replacement)
			.replace(&format!("<@!{}>", user.id), &replacement);
	}
	resolve_channel_mentions(state, &text)
}

fn resolve_channel_mentions(state: &client_core::State, text: &str) -> String {
	if !text.contains("<#") {
		return text.to_owned();
	}
	let mut out = String::with_capacity(text.len());
	let mut rest = text;
	while let Some(start) = rest.find("<#") {
		out.push_str(&rest[..start]);
		let after = &rest[start + 2..];
		if let Some(end) = after.find('>') {
			let token = &after[..end];
			if !token.is_empty()
				&& token.bytes().all(|b| b.is_ascii_digit())
				&& let Ok(raw_id) = token.parse::<u64>()
				&& let Some(channel) = state.channel(Id(raw_id))
				&& state.can_view(channel.id)
			{
				out.push('#');
				out.push_str(&clean_meta(state.conversation_name(channel)));
				rest = &after[end + 1..];
				continue;
			}
		}
		out.push_str("<#");
		rest = after;
	}
	out.push_str(rest);
	out
}

fn push_indented_lines(out: &mut String, text: &str, indent: &str) {
	for (idx, line) in text.split('\n').enumerate() {
		if idx > 0 {
			out.push('\n');
			out.push_str(indent);
		}
		out.push_str(line);
	}
}

fn normalize_newlines(text: &str) -> String {
	text.replace("\r\n", "\n").replace('\r', "\n")
}

fn clean_meta(text: &str) -> String {
	text.chars()
		.map(|ch| if ch.is_control() { ' ' } else { ch })
		.collect::<String>()
		.trim()
		.to_owned()
}

fn format_unix(secs: i64) -> String {
	let dt =
		time::OffsetDateTime::from_unix_timestamp(secs).unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
	format_datetime(dt)
}

fn format_datetime(dt: time::OffsetDateTime) -> String {
	format!(
		"{:04}-{:02}-{:02} {:02}:{:02}:{:02} UTC",
		dt.year(),
		u8::from(dt.month()),
		dt.day(),
		dt.hour(),
		dt.minute(),
		dt.second(),
	)
}

fn format_size(bytes: u64) -> String {
	const KIB: f64 = 1024.0;
	const MIB: f64 = KIB * 1024.0;
	const GIB: f64 = MIB * 1024.0;
	if bytes < 1024 {
		format!("{bytes} B")
	} else if (bytes as f64) < MIB {
		format!("{:.1} KiB", bytes as f64 / KIB)
	} else if (bytes as f64) < GIB {
		format!("{:.1} MiB", bytes as f64 / MIB)
	} else {
		format!("{:.1} GiB", bytes as f64 / GIB)
	}
}

/// Awaits a UI-thread-constructed save dialog, then writes the formatted UTF-8 log directly to
/// the chosen path (no sibling temp files, so Flatpak desktop portal grants work).
pub fn spawn_save(
	runtime: &tokio::runtime::Handle,
	wake: egui::Context,
	dialog: impl Future<Output = Option<PathBuf>> + Send + 'static,
	log: FormattedLog,
) -> mpsc::Receiver<SaveOutcome> {
	let (send, receive) = mpsc::sync_channel(1);
	runtime.spawn(async move {
		let outcome = match dialog.await {
			None => SaveOutcome::Cancelled,
			Some(path) => {
				let written = path.clone();
				let bytes = log.text;
				match tokio::task::spawn_blocking(move || {
					let mut file = std::fs::File::create(&written)?;
					file.write_all(bytes.as_bytes())?;
					file.sync_all()
				})
				.await
				{
					Ok(Ok(())) => SaveOutcome::Saved {
						path,
						count: log.count,
						truncated: log.truncated,
					},
					_ => SaveOutcome::Failed,
				}
			}
		};
		let _ = send.send(outcome);
		wake.request_repaint();
	});
	receive
}

#[cfg(test)]
mod tests {
	use super::*;
	use model::{
		Attachment, Channel, Embed, EmbedAuthor, EmbedField, EmbedFooter, EmbedMedia, Freshness,
		Guild, Reaction, ReactionEmoji, Sticker, User,
	};

	fn channel(
		id: u64,
		guild: Option<u64>,
		parent_id: Option<u64>,
		kind: u8,
		name: &str,
	) -> Channel {
		Channel {
			user_limit: None,
			bitrate: None,
			slowmode: 0,
			id: Id(id),
			guild: guild.map(Id),
			owner: None,
			parent_id: parent_id.map(Id),
			kind,
			name: name.into(),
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

	fn user(id: u64, name: &str) -> User {
		User {
			kind: model::AccountKind::Human,
			webhook: false,
			id: Id(id),
			name: name.into(),
			avatar: None,
			discriminator: 0,
			username: None,
			primary_guild: None,
			cosmetics: None,
		}
	}

	fn msg(id: u64, channel: u64, author: User, content: &str) -> Message {
		let mut m = test_support::message(id, Id(channel));
		m.author = author;
		m.content = content.into();
		m
	}

	#[test]
	fn formats_log_with_mentions_media_thread_starter_truncation_and_safe_filename() {
		let mut state = client_core::State {
			freshness: Freshness::Fresh,
			selected: Some(Id(10)),
			user: Some(user(1, "Owner")),
			guilds: vec![Guild {
				banner: None,
				premium_tier: None,
				premium_subscription_count: None,
				premium_progress_bar_enabled: None,
				default_message_notifications: None,
				stickers: None,
				emojis: None,
				id: Id(1),
				name: "Dev\nGuild".into(),
				icon: None,
			}],
			channels: vec![
				channel(10, Some(1), None, 0, "general / dev"),
				channel(11, Some(1), None, 0, "secret-room"),
				channel(12, Some(1), Some(10), 11, "bug thread"),
			],
			..client_core::State::default()
		};
		// Grant view/history only on 10 and 12; leave 11 hidden.
		state
			.permissions
			.replace(model::permissions::Snapshot {
				guilds: vec![model::permissions::Guild {
					id: Id(1),
					owner: None,
					roles: Some(vec![model::permissions::Role {
						id: Id(1),
						bits: model::permissions::VIEW_CHANNEL
							| model::permissions::READ_MESSAGE_HISTORY,
						name: "@everyone".into(),
						color: 0,
						secondary_color: None,
						tertiary_color: None,
						position: 0,
						hoist: false,
						managed: false,
					}]),
					member: Some(model::permissions::Member {
						roles: Vec::new(),
						timeout_until: None,
					}),
				}],
				channels: vec![
					model::permissions::Channel {
						id: Id(10),
						guild: Id(1),
						overwrites: Some(Vec::new()),
					},
					model::permissions::Channel {
						id: Id(11),
						guild: Id(1),
						overwrites: Some(vec![model::permissions::Overwrite {
							id: Id(1),
							kind: 0,
							allow: 0,
							deny: model::permissions::VIEW_CHANNEL,
						}]),
					},
					model::permissions::Channel {
						id: Id(12),
						guild: Id(1),
						overwrites: Some(Vec::new()),
					},
				],
			})
			.unwrap();

		let alice = user(2, "Alice");
		let mut bob = user(3, "Bob");
		bob.kind = model::AccountKind::App;

		let starter = msg(100, 10, alice.clone(), "Starter line 1\nStarter line 2");
		let marker = {
			let mut m = msg(101, 12, alice.clone(), "");
			m.kind = 21;
			m.reply_to = Some(Id(100));
			m
		};
		let mut rich = msg(
			102,
			12,
			bob,
			"Hi <@2> <@!2> check <#10> and <#11>\r\nSecond line",
		);
		rich.mentions.push(alice);
		rich.reply_to = Some(Id(100));
		rich.edited = true;
		rich.attachments.push(Attachment {
			id: Id(500),
			filename: "notes.txt".into(),
			description: Some("Log notes".into()),
			content_type: Some("text/plain".into()),
			size: 2048,
			media: EmbedMedia {
				url: Some("https://cdn.example/notes.txt".into()),
				..Default::default()
			},
			spoiler: false,
			duration_ms: None,
			waveform: Vec::new(),
		});
		rich.embeds.push(Embed {
			kind: "rich".into(),
			title: Some("Report".into()),
			url: Some("https://example.invalid/report".into()),
			description: Some("Line A\nLine B".into()),
			author: Some(EmbedAuthor {
				name: "CI".into(),
				..Default::default()
			}),
			fields: vec![EmbedField {
				name: "Status".into(),
				value: "Green".into(),
				inline: true,
			}],
			footer: Some(EmbedFooter {
				text: "Build 7".into(),
				..Default::default()
			}),
			..Default::default()
		});
		rich.sticker_items.push(Sticker {
			id: Id(9),
			name: "wave".into(),
			description: String::new(),
			tags: String::new(),
			format_type: 1,
			guild_id: None,
			pack_id: None,
			available: true,
		});
		rich.reactions = Some(vec![Reaction {
			emoji: ReactionEmoji {
				id: None,
				name: Some("👍".into()),
			},
			count: 3,
			me: false,
			me_burst: false,
		}]);

		let exported_at = time::OffsetDateTime::from_unix_timestamp(1_700_000_000).unwrap();
		// Newest first input; marker row should be deduplicated when starter is supplied.
		let log = format_log(
			&state,
			Id(12),
			&[rich, marker],
			Some(&starter),
			false,
			exported_at,
		);
		assert!(!log.truncated);
		assert_eq!(log.count, 2);
		assert!(log.text.contains("Server: Dev Guild\n"));
		assert!(log.text.contains("Parent: #general / dev\n"));
		assert!(log.text.contains("Conversation: bug thread (thread)\n"));
		let starter_pos = log
			.text
			.find("(thread starter): Starter line 1\n  Starter line 2\n")
			.unwrap();
		let rich_pos = log.text.find("Bob [APP] (replying to Alice) (edited): Hi @Alice @Alice check #general / dev and <#11>\n  Second line\n").unwrap();
		assert!(starter_pos < rich_pos, "oldest first ordering");
		assert!(
			!log.text.contains("secret-room"),
			"hidden channel name must not leak"
		);
		assert!(
			log.text
				.contains("  [Attachment] notes.txt (2.0 KiB) - https://cdn.example/notes.txt\n")
		);
		assert!(log.text.contains("  [Attachment description] Log notes\n"));
		assert!(
			log.text
				.contains("  [Embed] CI · Report - https://example.invalid/report\n")
		);
		assert!(log.text.contains("    Line A\n    Line B\n"));
		assert!(log.text.contains("    Status: Green\n"));
		assert!(log.text.contains("    [Footer] Build 7\n"));
		assert!(log.text.contains("  [Sticker] wave\n"));
		assert!(log.text.contains("  [Reactions] 👍 3\n"));

		// Output byte cap keeps the newest messages and marks truncated.
		let big_content = "x".repeat(400_000);
		let many: Vec<Message> = (1..=50u64)
			.rev()
			.map(|id| msg(id, 10, user(2, "Alice"), &big_content))
			.collect();
		let capped = format_log(&state, Id(10), &many, None, false, exported_at);
		assert!(capped.truncated);
		assert!(capped.text.len() <= client_core::export::MAX_OUTPUT_BYTES);
		assert!(capped.count > 0 && capped.count < 50);
		assert!(
			capped
				.text
				.contains("Note: Export truncated at safety limit; newest messages kept.\n")
		);

		// Safe filename strips path separators and appends UTC timestamp.
		let name = default_filename(&state, Id(10), exported_at);
		assert!(!name.contains(['/', '\\', ':', '\n']));
		assert!(name.ends_with(".log"));
		assert!(name.starts_with("general-dev-20231114-"));
	}
}
