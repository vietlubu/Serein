//! Bounded local IPC protocol, endpoint resolution, NDJSON framing, and async client
//! for Serein's opt-in local agent control bridge.

use model::Id;
use serde::{Deserialize, Serialize};
use std::{ffi::OsString, io, path::PathBuf, time::Duration};
use tokio::io::{
	AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};

pub const PROTOCOL_VERSION: u32 = 1;
pub const MAX_REQUEST_BYTES: usize = 32 * 1024;
pub const MAX_RESPONSE_BYTES: usize = 512 * 1024;
pub const MAX_CHANNELS_LIMIT: u16 = 250;
pub const DEFAULT_CHANNELS_LIMIT: u16 = 100;
pub const MAX_INBOX_LIMIT: u16 = 50;
pub const DEFAULT_INBOX_LIMIT: u16 = 50;
pub const MAX_MESSAGES_LIMIT: u8 = 50;
pub const DEFAULT_MESSAGES_LIMIT: u8 = 20;
pub const MAX_WAIT_CHANNELS: usize = 64;
pub const DEFAULT_WAIT_TIMEOUT_MS: u64 = 25_000;
pub const MIN_WAIT_TIMEOUT_MS: u64 = 100;
pub const MAX_WAIT_TIMEOUT_MS: u64 = 300_000;
pub const DEFAULT_SEND_TIMEOUT_MS: u64 = 120_000;
pub const MIN_SEND_TIMEOUT_MS: u64 = 1_000;
pub const MAX_SEND_TIMEOUT_MS: u64 = 300_000;
pub const MAX_QUERY_BYTES: usize = 128;
pub const MAX_SEND_TEXT_CHARS: usize = 2000;
pub const MAX_SEND_TEXT_BYTES: usize = 8192;
pub const MAX_MESSAGE_CONTENT_BYTES: usize = 4096;
pub const MAX_THREAD_NAME_CHARS: usize = 100;
pub const MAX_THREAD_NAME_BYTES: usize = 400;
pub const MAX_AGENT_ATTACHMENT_BYTES: u64 = 25 * 1024 * 1024;
pub const MAX_ATTACHMENT_CHUNK_BYTES: usize = 64 * 1024;
pub const MAX_ATTACHMENT_FILENAME_BYTES: usize = 256;
pub const MAX_ATTACHMENT_DESCRIPTION_BYTES: usize = 512;
pub const MAX_ATTACHMENT_CONTENT_TYPE_BYTES: usize = 128;

#[cfg(unix)]
const CONTROL_SOCKET_NAME: &str = "control.sock";
#[cfg(windows)]
const PROD_PIPE_NAME: &str = r"\\.\pipe\cz.viceverse.serein.control";
#[cfg(windows)]
const DEV_PIPE_NAME: &str = r"\\.\pipe\cz.viceverse.serein.development.control";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Endpoint {
	#[cfg(unix)]
	Unix(PathBuf),
	#[cfg(windows)]
	NamedPipe(String),
}

impl Endpoint {
	pub fn display(&self) -> String {
		match self {
			#[cfg(unix)]
			Self::Unix(path) => path.display().to_string(),
			#[cfg(windows)]
			Self::NamedPipe(name) => name.clone(),
		}
	}
}

/// Resolves an explicit `SEREIN_SOCKET` override or the per-user default endpoint.
/// Never falls back to `/tmp`, loopback TCP, or a default path when an override is invalid.
pub fn resolve_endpoint(
	configured: Option<OsString>,
	development_data: bool,
) -> io::Result<Endpoint> {
	if let Some(raw) = configured {
		if raw.is_empty() {
			return Err(io::Error::new(
				io::ErrorKind::InvalidInput,
				"SEREIN_SOCKET must not be empty",
			));
		}
		#[cfg(unix)]
		{
			use std::os::unix::ffi::OsStrExt;
			if raw.as_bytes().contains(&0) {
				return Err(io::Error::new(
					io::ErrorKind::InvalidInput,
					"SEREIN_SOCKET must not contain NUL bytes",
				));
			}
			let path = PathBuf::from(raw);
			if !path.is_absolute() {
				return Err(io::Error::new(
					io::ErrorKind::InvalidInput,
					"SEREIN_SOCKET must be an absolute path",
				));
			}
			return Ok(Endpoint::Unix(path));
		}
		#[cfg(windows)]
		{
			let name = raw.into_string().map_err(|_| {
				io::Error::new(
					io::ErrorKind::InvalidInput,
					"SEREIN_SOCKET must be valid UTF-8",
				)
			})?;
			let suffix = name.strip_prefix(r"\\.\pipe\").ok_or_else(|| {
				io::Error::new(
					io::ErrorKind::InvalidInput,
					r"SEREIN_SOCKET must start with \\.\pipe\",
				)
			})?;
			if suffix.is_empty()
				|| suffix.contains("..")
				|| suffix.contains(['/', '\\'])
				|| suffix.chars().any(char::is_control)
			{
				return Err(io::Error::new(
					io::ErrorKind::InvalidInput,
					"SEREIN_SOCKET pipe name is invalid",
				));
			}
			return Ok(Endpoint::NamedPipe(name));
		}
	}

	#[cfg(unix)]
	{
		let base = std::env::var_os("XDG_RUNTIME_DIR")
			.filter(|value| !value.is_empty())
			.map(PathBuf::from)
			.filter(|path| path.is_absolute())
			.or_else(dirs::cache_dir)
			.or_else(dirs::data_local_dir)
			.ok_or_else(|| {
				io::Error::new(
					io::ErrorKind::NotFound,
					"No per-user runtime, cache, or data directory available",
				)
			})?;
		let dir = if development_data {
			"serein-development"
		} else {
			"serein"
		};
		Ok(Endpoint::Unix(base.join(dir).join(CONTROL_SOCKET_NAME)))
	}
	#[cfg(windows)]
	{
		let name = if development_data {
			DEV_PIPE_NAME
		} else {
			PROD_PIPE_NAME
		};
		Ok(Endpoint::NamedPipe(name.to_owned()))
	}
}

pub fn default_endpoint() -> io::Result<Endpoint> {
	resolve_endpoint(
		std::env::var_os("SEREIN_SOCKET"),
		cfg!(feature = "development-data"),
	)
}

pub fn parse_snowflake(raw: &str) -> Option<Id> {
	if raw.is_empty() || raw.len() > 20 || !raw.bytes().all(|b| b.is_ascii_digit()) {
		return None;
	}
	let value = raw.parse::<u64>().ok()?;
	(value != 0).then_some(Id(value))
}

/// Truncate UTF-8 cleanly to at most `max_bytes` bytes.
pub fn truncate_utf8(input: &str, max_bytes: usize) -> (String, bool) {
	if input.len() <= max_bytes {
		return (input.to_owned(), false);
	}
	let mut end = max_bytes;
	while end > 0 && !input.is_char_boundary(end) {
		end -= 1;
	}
	(input[..end].to_owned(), true)
}

pub fn valid_thread_name(name: &str) -> bool {
	!name.trim().is_empty()
		&& name.chars().count() <= MAX_THREAD_NAME_CHARS
		&& name.len() <= MAX_THREAD_NAME_BYTES
		&& !name.chars().any(char::is_control)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
	pub version: u32,
	#[serde(flatten)]
	pub method: Method,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "method", content = "params", rename_all = "snake_case")]
pub enum Method {
	Status,
	Channels(ChannelsParams),
	Inbox(InboxParams),
	Messages(MessagesParams),
	Wait(WaitParams),
	Send(SendParams),
	CreateThread(CreateThreadParams),
	Forward(ForwardParams),
	DownloadAttachment(DownloadAttachmentParams),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelFilter {
	All,
	Dm,
	Guild,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelsParams {
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub query: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub kind: Option<ChannelFilter>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub limit: Option<u16>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxParams {
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub limit: Option<u16>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessagesParams {
	pub channel: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub after: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub before: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub limit: Option<u8>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitParams {
	#[serde(default)]
	pub channels: Vec<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub after: Option<String>,
	#[serde(default)]
	pub mentions_only: bool,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub timeout_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendParams {
	pub channel: String,
	pub text: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub reply_to: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub timeout_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateThreadParams {
	pub channel: String,
	pub name: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub message: Option<String>,
	#[serde(default)]
	pub private: bool,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub timeout_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForwardParams {
	pub from_channel: String,
	pub message_id: String,
	pub to_channel: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub timeout_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadAttachmentParams {
	pub channel: String,
	pub message_id: String,
	pub attachment_id: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub max_bytes: Option<u64>,
}

impl Request {
	pub fn new(method: Method) -> Self {
		Self {
			version: PROTOCOL_VERSION,
			method,
		}
	}

	pub fn validate(&self) -> Result<(), (ErrorCode, &'static str)> {
		if self.version != PROTOCOL_VERSION {
			return Err((
				ErrorCode::UnsupportedVersion,
				"Unsupported IPC protocol version",
			));
		}
		match &self.method {
			Method::Status => Ok(()),
			Method::Channels(params) => {
				if params
					.query
					.as_deref()
					.is_some_and(|query| query.len() > MAX_QUERY_BYTES)
				{
					return Err((ErrorCode::InvalidRequest, "Channel query is too long"));
				}
				if params
					.limit
					.is_some_and(|limit| limit == 0 || limit > MAX_CHANNELS_LIMIT)
				{
					return Err((ErrorCode::InvalidRequest, "Channel limit must be 1..=250"));
				}
				Ok(())
			}
			Method::Inbox(params) => {
				if params
					.limit
					.is_some_and(|limit| limit == 0 || limit > MAX_INBOX_LIMIT)
				{
					return Err((ErrorCode::InvalidRequest, "Inbox limit must be 1..=50"));
				}
				Ok(())
			}
			Method::Messages(params) => {
				if parse_snowflake(&params.channel).is_none() {
					return Err((ErrorCode::InvalidRequest, "Invalid channel ID"));
				}
				if params.after.is_some() && params.before.is_some() {
					return Err((
						ErrorCode::InvalidRequest,
						"Specify either after or before, not both",
					));
				}
				if params
					.after
					.as_deref()
					.is_some_and(|id| parse_snowflake(id).is_none())
				{
					return Err((ErrorCode::InvalidRequest, "Invalid after message ID"));
				}
				if params
					.before
					.as_deref()
					.is_some_and(|id| parse_snowflake(id).is_none())
				{
					return Err((ErrorCode::InvalidRequest, "Invalid before message ID"));
				}
				if params
					.limit
					.is_some_and(|limit| limit == 0 || limit > MAX_MESSAGES_LIMIT)
				{
					return Err((ErrorCode::InvalidRequest, "Message limit must be 1..=50"));
				}
				Ok(())
			}
			Method::Wait(params) => {
				if params.channels.len() > MAX_WAIT_CHANNELS {
					return Err((ErrorCode::InvalidRequest, "Too many wait channels (max 64)"));
				}
				for channel in &params.channels {
					if parse_snowflake(channel).is_none() {
						return Err((ErrorCode::InvalidRequest, "Invalid channel ID in wait"));
					}
				}
				if params
					.after
					.as_deref()
					.is_some_and(|id| parse_snowflake(id).is_none())
				{
					return Err((ErrorCode::InvalidRequest, "Invalid after cursor ID"));
				}
				if params
					.timeout_ms
					.is_some_and(|ms| !(MIN_WAIT_TIMEOUT_MS..=MAX_WAIT_TIMEOUT_MS).contains(&ms))
				{
					return Err((
						ErrorCode::InvalidRequest,
						"Wait timeout must be between 100ms and 300000ms",
					));
				}
				Ok(())
			}
			Method::Send(params) => {
				if parse_snowflake(&params.channel).is_none() {
					return Err((ErrorCode::InvalidRequest, "Invalid channel ID"));
				}
				if params
					.reply_to
					.as_deref()
					.is_some_and(|id| parse_snowflake(id).is_none())
				{
					return Err((ErrorCode::InvalidRequest, "Invalid reply_to message ID"));
				}
				if params.text.trim().is_empty() {
					return Err((ErrorCode::InvalidRequest, "Message text must not be empty"));
				}
				if params.text.len() > MAX_SEND_TEXT_BYTES
					|| params.text.chars().count() > MAX_SEND_TEXT_CHARS
				{
					return Err((ErrorCode::InvalidRequest, "Message text is too long"));
				}
				if params
					.timeout_ms
					.is_some_and(|ms| !(MIN_SEND_TIMEOUT_MS..=MAX_SEND_TIMEOUT_MS).contains(&ms))
				{
					return Err((
						ErrorCode::InvalidRequest,
						"Send timeout must be between 1000ms and 300000ms",
					));
				}
				Ok(())
			}
			Method::CreateThread(params) => {
				if parse_snowflake(&params.channel).is_none() {
					return Err((ErrorCode::InvalidRequest, "Invalid channel ID"));
				}
				if !valid_thread_name(&params.name) {
					return Err((ErrorCode::InvalidRequest, "Thread name is invalid"));
				}
				if params
					.message
					.as_deref()
					.is_some_and(|id| parse_snowflake(id).is_none())
				{
					return Err((ErrorCode::InvalidRequest, "Invalid starter message ID"));
				}
				if params.private && params.message.is_some() {
					return Err((
						ErrorCode::InvalidRequest,
						"Private threads cannot be created from a message",
					));
				}
				if params
					.timeout_ms
					.is_some_and(|ms| !(MIN_SEND_TIMEOUT_MS..=MAX_SEND_TIMEOUT_MS).contains(&ms))
				{
					return Err((
						ErrorCode::InvalidRequest,
						"Timeout must be between 1000ms and 300000ms",
					));
				}
				Ok(())
			}
			Method::Forward(params) => {
				if parse_snowflake(&params.from_channel).is_none() {
					return Err((ErrorCode::InvalidRequest, "Invalid source channel ID"));
				}
				if parse_snowflake(&params.message_id).is_none() {
					return Err((ErrorCode::InvalidRequest, "Invalid message ID"));
				}
				if parse_snowflake(&params.to_channel).is_none() {
					return Err((ErrorCode::InvalidRequest, "Invalid destination channel ID"));
				}
				if params
					.timeout_ms
					.is_some_and(|ms| !(MIN_SEND_TIMEOUT_MS..=MAX_SEND_TIMEOUT_MS).contains(&ms))
				{
					return Err((
						ErrorCode::InvalidRequest,
						"Timeout must be between 1000ms and 300000ms",
					));
				}
				Ok(())
			}
			Method::DownloadAttachment(params) => {
				if parse_snowflake(&params.channel).is_none() {
					return Err((ErrorCode::InvalidRequest, "Invalid channel ID"));
				}
				if parse_snowflake(&params.message_id).is_none() {
					return Err((ErrorCode::InvalidRequest, "Invalid message ID"));
				}
				if parse_snowflake(&params.attachment_id).is_none() {
					return Err((ErrorCode::InvalidRequest, "Invalid attachment ID"));
				}
				if params
					.max_bytes
					.is_some_and(|bytes| bytes == 0 || bytes > MAX_AGENT_ATTACHMENT_BYTES)
				{
					return Err((
						ErrorCode::InvalidRequest,
						"max_bytes must be between 1 and 26214400",
					));
				}
				Ok(())
			}
		}
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
	Disabled,
	NotConnected,
	NotAuthenticated,
	NotAllowed,
	NotFound,
	InvalidRequest,
	UnsupportedVersion,
	Busy,
	RateLimited,
	Forbidden,
	AccountChanged,
	Cancelled,
	Timeout,
	TooLarge,
	Internal,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorInfo {
	pub code: ErrorCode,
	pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Response {
	pub version: u32,
	pub ok: bool,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub result: Option<ResponseData>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub error: Option<ErrorInfo>,
}

impl Response {
	pub fn ok(data: ResponseData) -> Self {
		Self {
			version: PROTOCOL_VERSION,
			ok: true,
			result: Some(data),
			error: None,
		}
	}

	pub fn err(code: ErrorCode, message: impl Into<String>) -> Self {
		Self {
			version: PROTOCOL_VERSION,
			ok: false,
			result: None,
			error: Some(ErrorInfo {
				code,
				message: message.into(),
			}),
		}
	}
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ResponseData {
	Status(StatusResult),
	Channels(ChannelsResult),
	Inbox(InboxResult),
	Messages(MessagesResult),
	Wait(WaitResult),
	Send(SendResult),
	CreateThread(CreateThreadResult),
	Forward(ForwardResult),
	DownloadAttachment(DownloadAttachmentResult),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountInfo {
	pub id: String,
	pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusResult {
	pub protocol_version: u32,
	pub connected: bool,
	pub authenticated: bool,
	pub demo: bool,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub account: Option<AccountInfo>,
	pub allowed_channel_count: usize,
	#[serde(default)]
	pub allow_all: bool,
	pub socket: String,
	pub pending_send_confirmation: bool,
	#[serde(default)]
	pub staged_draft_count: usize,
	pub auto_send: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelInfo {
	pub id: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub guild_id: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub guild_name: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub parent_id: Option<String>,
	pub name: String,
	pub kind: u8,
	pub is_dm: bool,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub last_message_id: Option<String>,
	pub can_read_history: bool,
	pub can_send: bool,
	pub can_create_thread: bool,
	pub can_create_private_thread: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelsResult {
	pub account_id: String,
	pub channels: Vec<ChannelInfo>,
	pub truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxEntry {
	pub channel_id: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub guild_id: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub guild_name: Option<String>,
	pub name: String,
	pub is_dm: bool,
	pub unread_count: u32,
	pub mention_count: u32,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub last_message_id: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub read_marker_id: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub preview: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxResult {
	pub account_id: String,
	pub items: Vec<InboxEntry>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub cursor: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageSource {
	Cache,
	Rest,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentItem {
	pub id: String,
	pub filename: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub content_type: Option<String>,
	pub size: u64,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub width: Option<u32>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub height: Option<u32>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub description: Option<String>,
	pub is_image: bool,
	pub is_video: bool,
	pub is_audio: bool,
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub spoiler: bool,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub duration_ms: Option<u32>,
}

impl AttachmentItem {
	pub fn from_model(attachment: &model::Attachment) -> Self {
		let (filename, _) = truncate_utf8(&attachment.filename, MAX_ATTACHMENT_FILENAME_BYTES);
		let content_type = attachment
			.content_type
			.as_deref()
			.map(|ct| truncate_utf8(ct, MAX_ATTACHMENT_CONTENT_TYPE_BYTES).0);
		let description = attachment
			.description
			.as_deref()
			.map(|desc| truncate_utf8(desc, MAX_ATTACHMENT_DESCRIPTION_BYTES).0);
		Self {
			id: attachment.id.to_string(),
			filename,
			content_type,
			size: attachment.size,
			width: (attachment.media.width > 0).then_some(attachment.media.width),
			height: (attachment.media.height > 0).then_some(attachment.media.height),
			description,
			is_image: attachment.is_image(),
			is_video: attachment.is_video(),
			is_audio: attachment.is_audio(),
			spoiler: attachment.spoiler,
			duration_ms: attachment.duration_ms,
		}
	}
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageItem {
	pub id: String,
	pub channel_id: String,
	pub author_id: String,
	pub author_name: String,
	pub content: String,
	pub content_truncated: bool,
	pub edited: bool,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub reply_to: Option<String>,
	pub attachment_count: usize,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub attachments: Vec<AttachmentItem>,
	pub embed_count: usize,
	pub mention_everyone: bool,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub mention_ids: Vec<String>,
}

impl MessageItem {
	pub fn from_model(message: &model::Message) -> Self {
		let (content, content_truncated) =
			truncate_utf8(&message.content, MAX_MESSAGE_CONTENT_BYTES);
		let author_name = message
			.author_nick
			.as_deref()
			.filter(|nick| !nick.is_empty())
			.unwrap_or(&message.author.name)
			.to_owned();
		let mention_ids = message
			.mentions
			.iter()
			.take(50)
			.map(|user| user.id.to_string())
			.collect();
		let attachments = message
			.attachments
			.iter()
			.take(model::MAX_ATTACHMENTS)
			.map(AttachmentItem::from_model)
			.collect();
		Self {
			id: message.id.to_string(),
			channel_id: message.channel.to_string(),
			author_id: message.author.id.to_string(),
			author_name,
			content,
			content_truncated,
			edited: message.edited,
			reply_to: message.reply_to.map(|id| id.to_string()),
			attachment_count: message.attachments.len(),
			attachments,
			embed_count: message.embeds.len(),
			mention_everyone: message.mention_everyone,
			mention_ids,
		}
	}
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessagesResult {
	pub account_id: String,
	pub channel_id: String,
	pub source: MessageSource,
	pub messages: Vec<MessageItem>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub next_cursor: Option<String>,
	pub has_more: bool,
	pub truncated: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitEventKind {
	Message,
	PassiveUpdate,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitEvent {
	pub channel_id: String,
	pub message_id: String,
	pub kind: WaitEventKind,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub message: Option<MessageItem>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitResult {
	pub account_id: String,
	pub timed_out: bool,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub cursor: Option<String>,
	pub events: Vec<WaitEvent>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SendStatus {
	Sent,
	Staged,
	RejectedByUser,
	ConfirmationTimedOut,
	Throttled,
	NeedsVerification,
	Failed,
	Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendResult {
	pub account_id: String,
	pub channel_id: String,
	pub status: SendStatus,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub message_id: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub detail: Option<String>,
	pub retry_safe: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CreateThreadStatus {
	Created,
	Staged,
	RejectedByUser,
	ConfirmationTimedOut,
	Throttled,
	Failed,
	Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateThreadResult {
	pub account_id: String,
	pub channel_id: String,
	pub status: CreateThreadStatus,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub thread_id: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub thread_name: Option<String>,
	pub private: bool,
	pub allowed: bool,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub detail: Option<String>,
	pub retry_safe: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForwardResult {
	pub account_id: String,
	pub from_channel_id: String,
	pub source_message_id: String,
	pub to_channel_id: String,
	pub status: SendStatus,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub message_id: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub detail: Option<String>,
	pub retry_safe: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadAttachmentResult {
	pub account_id: String,
	pub channel_id: String,
	pub message_id: String,
	pub attachment_id: String,
	pub filename: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub content_type: Option<String>,
	pub size: u64,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub width: Option<u32>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub height: Option<u32>,
	pub is_image: bool,
	pub is_video: bool,
	pub is_audio: bool,
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub spoiler: bool,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub saved_path: Option<String>,
}

/// Read one newline-delimited JSON frame without allocating past `limit`.
pub async fn read_frame<R: AsyncRead + Unpin>(reader: &mut R, limit: usize) -> io::Result<Vec<u8>> {
	let mut buf = Vec::new();
	let mut chunk = [0u8; 4096];
	loop {
		let remaining = limit.saturating_add(1).saturating_sub(buf.len());
		let to_read = remaining.min(chunk.len());
		let read = reader.read(&mut chunk[..to_read]).await?;
		if read == 0 {
			if buf.is_empty() {
				return Err(io::Error::new(
					io::ErrorKind::UnexpectedEof,
					"IPC peer closed before sending a frame",
				));
			}
			return Err(io::Error::new(
				io::ErrorKind::UnexpectedEof,
				"IPC frame terminated without newline",
			));
		}
		if let Some(newline) = chunk[..read].iter().position(|&b| b == b'\n') {
			if buf.len() + newline > limit {
				return Err(io::Error::new(
					io::ErrorKind::InvalidData,
					"IPC frame exceeds size limit",
				));
			}
			buf.extend_from_slice(&chunk[..newline]);
			if buf.last() == Some(&b'\r') {
				buf.pop();
			}
			return Ok(buf);
		}
		if buf.len() + read > limit {
			return Err(io::Error::new(
				io::ErrorKind::InvalidData,
				"IPC frame exceeds size limit",
			));
		}
		buf.extend_from_slice(&chunk[..read]);
	}
}

/// Read one newline-delimited JSON frame from a buffered reader so bytes following `\n`
/// (such as binary attachment chunks) remain available for subsequent reads.
pub async fn read_frame_buffered<R: AsyncBufRead + Unpin>(
	reader: &mut R,
	limit: usize,
) -> io::Result<Vec<u8>> {
	let mut buf = Vec::new();
	loop {
		let available = reader.fill_buf().await?;
		if available.is_empty() {
			if buf.is_empty() {
				return Err(io::Error::new(
					io::ErrorKind::UnexpectedEof,
					"IPC peer closed before sending a frame",
				));
			}
			return Err(io::Error::new(
				io::ErrorKind::UnexpectedEof,
				"IPC frame terminated without newline",
			));
		}
		if let Some(newline) = available.iter().position(|&b| b == b'\n') {
			if buf.len() + newline > limit {
				return Err(io::Error::new(
					io::ErrorKind::InvalidData,
					"IPC frame exceeds size limit",
				));
			}
			buf.extend_from_slice(&available[..newline]);
			reader.consume(newline + 1);
			if buf.last() == Some(&b'\r') {
				buf.pop();
			}
			return Ok(buf);
		}
		if buf.len() + available.len() > limit {
			return Err(io::Error::new(
				io::ErrorKind::InvalidData,
				"IPC frame exceeds size limit",
			));
		}
		let len = available.len();
		buf.extend_from_slice(available);
		reader.consume(len);
	}
}

/// Write one length-prefixed binary attachment chunk (`u32` big-endian len + bytes).
pub async fn write_binary_chunk<W: AsyncWrite + Unpin>(
	writer: &mut W,
	chunk: &[u8],
) -> io::Result<()> {
	if chunk.is_empty() || chunk.len() > MAX_ATTACHMENT_CHUNK_BYTES {
		return Err(io::Error::new(
			io::ErrorKind::InvalidInput,
			"Binary chunk length out of bounds",
		));
	}
	let len = (chunk.len() as u32).to_be_bytes();
	writer.write_all(&len).await?;
	writer.write_all(chunk).await
}

/// Terminate a binary attachment stream with a zero-length chunk and flush.
pub async fn write_binary_eof<W: AsyncWrite + Unpin>(writer: &mut W) -> io::Result<()> {
	writer.write_all(&0u32.to_be_bytes()).await?;
	writer.flush().await
}

/// Read length-prefixed binary chunks until the zero-length terminator, validating bounds
/// and exact expected byte count.
pub async fn read_binary_stream<R: AsyncRead + Unpin, F>(
	reader: &mut R,
	expected_bytes: u64,
	max_bytes: u64,
	mut on_chunk: F,
) -> io::Result<u64>
where
	F: FnMut(&[u8]) -> io::Result<()>,
{
	if expected_bytes > max_bytes {
		return Err(io::Error::new(
			io::ErrorKind::InvalidData,
			"Attachment exceeds allowed size limit",
		));
	}
	let mut total = 0u64;
	let mut len_buf = [0u8; 4];
	let mut payload = vec![0u8; MAX_ATTACHMENT_CHUNK_BYTES];
	loop {
		reader.read_exact(&mut len_buf).await?;
		let len = u32::from_be_bytes(len_buf) as usize;
		if len == 0 {
			if total != expected_bytes {
				return Err(io::Error::new(
					io::ErrorKind::UnexpectedEof,
					"Attachment stream ended with unexpected byte count",
				));
			}
			return Ok(total);
		}
		if len > MAX_ATTACHMENT_CHUNK_BYTES {
			return Err(io::Error::new(
				io::ErrorKind::InvalidData,
				"Binary attachment chunk exceeds limit",
			));
		}
		let next_total = total.checked_add(len as u64).ok_or_else(|| {
			io::Error::new(io::ErrorKind::InvalidData, "Attachment size overflow")
		})?;
		if next_total > expected_bytes || next_total > max_bytes {
			return Err(io::Error::new(
				io::ErrorKind::InvalidData,
				"Attachment stream exceeded expected byte count",
			));
		}
		reader.read_exact(&mut payload[..len]).await?;
		on_chunk(&payload[..len])?;
		total = next_total;
	}
}

/// Serialize and write one bounded newline-delimited JSON frame.
pub async fn write_frame<W: AsyncWrite + Unpin>(
	writer: &mut W,
	value: &impl Serialize,
	limit: usize,
) -> io::Result<()> {
	let mut bytes = serde_json::to_vec(value)
		.map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
	if bytes.len() > limit {
		return Err(io::Error::new(
			io::ErrorKind::InvalidData,
			"IPC frame exceeds size limit",
		));
	}
	bytes.push(b'\n');
	writer.write_all(&bytes).await?;
	writer.flush().await
}

#[derive(Debug)]
pub enum ClientError {
	Connect(io::Error),
	Io(io::Error),
	Protocol(String),
	Timeout,
}

impl std::fmt::Display for ClientError {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::Connect(error) => write!(f, "Could not connect to Serein: {error}"),
			Self::Io(error) => write!(f, "IPC I/O error: {error}"),
			Self::Protocol(message) => write!(f, "IPC protocol error: {message}"),
			Self::Timeout => write!(f, "IPC request timed out"),
		}
	}
}

impl std::error::Error for ClientError {}

/// Send one request and wait for one bounded response over the local control endpoint.
pub async fn call(
	endpoint: &Endpoint,
	request: &Request,
	timeout: Duration,
) -> Result<Response, ClientError> {
	tokio::time::timeout(timeout, call_inner(endpoint, request))
		.await
		.map_err(|_| ClientError::Timeout)?
}

/// Send one download request and stream binary attachment chunks into `on_chunk` when approved.
pub async fn call_download<F>(
	endpoint: &Endpoint,
	request: &Request,
	max_bytes: u64,
	timeout: Duration,
	on_chunk: F,
) -> Result<Response, ClientError>
where
	F: FnMut(&[u8]) -> io::Result<()>,
{
	tokio::time::timeout(
		timeout,
		call_download_inner(endpoint, request, max_bytes, on_chunk),
	)
	.await
	.map_err(|_| ClientError::Timeout)?
}

async fn call_inner(endpoint: &Endpoint, request: &Request) -> Result<Response, ClientError> {
	match endpoint {
		#[cfg(unix)]
		Endpoint::Unix(path) => {
			let mut stream = tokio::net::UnixStream::connect(path)
				.await
				.map_err(ClientError::Connect)?;
			exchange(&mut stream, request).await
		}
		#[cfg(windows)]
		Endpoint::NamedPipe(name) => {
			let mut stream = connect_pipe(name).await?;
			exchange(&mut stream, request).await
		}
	}
}

async fn call_download_inner<F>(
	endpoint: &Endpoint,
	request: &Request,
	max_bytes: u64,
	on_chunk: F,
) -> Result<Response, ClientError>
where
	F: FnMut(&[u8]) -> io::Result<()>,
{
	match endpoint {
		#[cfg(unix)]
		Endpoint::Unix(path) => {
			let mut stream = tokio::net::UnixStream::connect(path)
				.await
				.map_err(ClientError::Connect)?;
			exchange_download(&mut stream, request, max_bytes, on_chunk).await
		}
		#[cfg(windows)]
		Endpoint::NamedPipe(name) => {
			let mut stream = connect_pipe(name).await?;
			exchange_download(&mut stream, request, max_bytes, on_chunk).await
		}
	}
}

#[cfg(windows)]
async fn connect_pipe(
	name: &str,
) -> Result<tokio::net::windows::named_pipe::NamedPipeClient, ClientError> {
	use tokio::net::windows::named_pipe::ClientOptions;
	const ERROR_PIPE_BUSY: i32 = 231;
	loop {
		match ClientOptions::new().open(name) {
			Ok(client) => return Ok(client),
			Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
				tokio::time::sleep(Duration::from_millis(25)).await;
			}
			Err(error) => return Err(ClientError::Connect(error)),
		}
	}
}

async fn exchange<S: AsyncRead + AsyncWrite + Unpin>(
	stream: &mut S,
	request: &Request,
) -> Result<Response, ClientError> {
	write_frame(stream, request, MAX_REQUEST_BYTES)
		.await
		.map_err(ClientError::Io)?;
	let frame = read_frame(stream, MAX_RESPONSE_BYTES)
		.await
		.map_err(ClientError::Io)?;
	let response: Response =
		serde_json::from_slice(&frame).map_err(|error| ClientError::Protocol(error.to_string()))?;
	if response.version != PROTOCOL_VERSION {
		return Err(ClientError::Protocol(format!(
			"unexpected protocol version {}",
			response.version
		)));
	}
	Ok(response)
}

async fn exchange_download<S: AsyncRead + AsyncWrite + Unpin, F>(
	stream: &mut S,
	request: &Request,
	max_bytes: u64,
	on_chunk: F,
) -> Result<Response, ClientError>
where
	F: FnMut(&[u8]) -> io::Result<()>,
{
	let (read_half, mut write_half) = tokio::io::split(stream);
	write_frame(&mut write_half, request, MAX_REQUEST_BYTES)
		.await
		.map_err(ClientError::Io)?;
	let mut reader = BufReader::new(read_half);
	let frame = read_frame_buffered(&mut reader, MAX_RESPONSE_BYTES)
		.await
		.map_err(ClientError::Io)?;
	let response: Response =
		serde_json::from_slice(&frame).map_err(|error| ClientError::Protocol(error.to_string()))?;
	if response.version != PROTOCOL_VERSION {
		return Err(ClientError::Protocol(format!(
			"unexpected protocol version {}",
			response.version
		)));
	}
	if response.ok {
		let Some(ResponseData::DownloadAttachment(ref info)) = response.result else {
			return Err(ClientError::Protocol(
				"unexpected response payload for attachment download".into(),
			));
		};
		if info.size == 0 {
			return Err(ClientError::Protocol("empty attachment stream".into()));
		}
		read_binary_stream(&mut reader, info.size, max_bytes, on_chunk)
			.await
			.map_err(ClientError::Io)?;
	}
	Ok(response)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn validates_protocol_snowflakes_and_bounds() {
		assert_eq!(parse_snowflake("0"), None);
		assert_eq!(parse_snowflake("abc"), None);
		assert_eq!(parse_snowflake("99999999999999999999"), None);
		assert_eq!(
			parse_snowflake("123456789012345678"),
			Some(Id(123456789012345678))
		);

		let mut bad_version = Request::new(Method::Status);
		bad_version.version = 2;
		assert_eq!(
			bad_version.validate().unwrap_err().0,
			ErrorCode::UnsupportedVersion
		);

		let both_cursors = Request::new(Method::Messages(MessagesParams {
			channel: "10".into(),
			after: Some("1".into()),
			before: Some("2".into()),
			limit: Some(10),
		}));
		assert_eq!(
			both_cursors.validate().unwrap_err().0,
			ErrorCode::InvalidRequest
		);

		let ok_send = Request::new(Method::Send(SendParams {
			channel: "10".into(),
			text: "hello".into(),
			reply_to: Some("99".into()),
			timeout_ms: Some(DEFAULT_SEND_TIMEOUT_MS),
		}));
		assert!(ok_send.validate().is_ok());

		let blank_send = Request::new(Method::Send(SendParams {
			channel: "10".into(),
			text: "   ".into(),
			reply_to: None,
			timeout_ms: None,
		}));
		assert_eq!(
			blank_send.validate().unwrap_err().0,
			ErrorCode::InvalidRequest
		);

		assert!(
			Request::new(Method::CreateThread(CreateThreadParams {
				channel: "10".into(),
				name: "Release notes".into(),
				message: None,
				private: false,
				timeout_ms: Some(DEFAULT_SEND_TIMEOUT_MS),
			}))
			.validate()
			.is_ok()
		);
		assert!(
			Request::new(Method::CreateThread(CreateThreadParams {
				channel: "10".into(),
				name: "Discussion".into(),
				message: Some("99".into()),
				private: false,
				timeout_ms: None,
			}))
			.validate()
			.is_ok()
		);
		assert!(
			Request::new(Method::CreateThread(CreateThreadParams {
				channel: "10".into(),
				name: "Private room".into(),
				message: None,
				private: true,
				timeout_ms: None,
			}))
			.validate()
			.is_ok()
		);
		for bad in [
			CreateThreadParams {
				channel: "10".into(),
				name: "Secret".into(),
				message: Some("99".into()),
				private: true,
				timeout_ms: None,
			},
			CreateThreadParams {
				channel: "10".into(),
				name: "   ".into(),
				message: None,
				private: false,
				timeout_ms: None,
			},
			CreateThreadParams {
				channel: "10".into(),
				name: "bad\nname".into(),
				message: None,
				private: false,
				timeout_ms: None,
			},
			CreateThreadParams {
				channel: "10".into(),
				name: "a".repeat(MAX_THREAD_NAME_CHARS + 1),
				message: None,
				private: false,
				timeout_ms: None,
			},
		] {
			assert_eq!(
				Request::new(Method::CreateThread(bad))
					.validate()
					.unwrap_err()
					.0,
				ErrorCode::InvalidRequest
			);
		}

		assert!(
			Request::new(Method::Forward(ForwardParams {
				from_channel: "10".into(),
				message_id: "55".into(),
				to_channel: "20".into(),
				timeout_ms: Some(DEFAULT_SEND_TIMEOUT_MS),
			}))
			.validate()
			.is_ok()
		);
		for bad in [
			ForwardParams {
				from_channel: "0".into(),
				message_id: "55".into(),
				to_channel: "20".into(),
				timeout_ms: None,
			},
			ForwardParams {
				from_channel: "10".into(),
				message_id: "abc".into(),
				to_channel: "20".into(),
				timeout_ms: None,
			},
			ForwardParams {
				from_channel: "10".into(),
				message_id: "55".into(),
				to_channel: "0".into(),
				timeout_ms: None,
			},
			ForwardParams {
				from_channel: "10".into(),
				message_id: "55".into(),
				to_channel: "20".into(),
				timeout_ms: Some(500),
			},
		] {
			assert_eq!(
				Request::new(Method::Forward(bad)).validate().unwrap_err().0,
				ErrorCode::InvalidRequest
			);
		}

		#[cfg(unix)]
		{
			assert!(resolve_endpoint(Some(OsString::from("relative.sock")), false).is_err());
			assert!(resolve_endpoint(Some(OsString::from("")), false).is_err());
			let resolved =
				resolve_endpoint(Some(OsString::from("/tmp/custom.sock")), false).unwrap();
			assert_eq!(resolved, Endpoint::Unix(PathBuf::from("/tmp/custom.sock")));
		}
	}

	#[tokio::test]
	async fn framing_round_trips_and_rejects_oversized_frames() {
		let (mut client, mut server) = tokio::io::duplex(4096);
		let req = Request::new(Method::Status);
		write_frame(&mut client, &req, MAX_REQUEST_BYTES)
			.await
			.unwrap();
		let frame = read_frame(&mut server, MAX_REQUEST_BYTES).await.unwrap();
		let decoded: Request = serde_json::from_slice(&frame).unwrap();
		assert_eq!(decoded, req);

		let mut big = vec![b'a'; 128];
		big.push(b'\n');
		client.write_all(&big).await.unwrap();
		let err = read_frame(&mut server, 64).await.unwrap_err();
		assert_eq!(err.kind(), io::ErrorKind::InvalidData);

		let send_staged = serde_json::to_string(&SendStatus::Staged).unwrap();
		assert_eq!(send_staged, "\"staged\"");
		assert_eq!(
			serde_json::from_str::<SendStatus>(&send_staged).unwrap(),
			SendStatus::Staged
		);
		let thread_staged = serde_json::to_string(&CreateThreadStatus::Staged).unwrap();
		assert_eq!(thread_staged, "\"staged\"");
		assert_eq!(
			serde_json::from_str::<CreateThreadStatus>(&thread_staged).unwrap(),
			CreateThreadStatus::Staged
		);

		assert!(
			Request::new(Method::DownloadAttachment(DownloadAttachmentParams {
				channel: "10".into(),
				message_id: "20".into(),
				attachment_id: "30".into(),
				max_bytes: Some(MAX_AGENT_ATTACHMENT_BYTES),
			}))
			.validate()
			.is_ok()
		);
		for bad in [
			DownloadAttachmentParams {
				channel: "0".into(),
				message_id: "20".into(),
				attachment_id: "30".into(),
				max_bytes: None,
			},
			DownloadAttachmentParams {
				channel: "10".into(),
				message_id: "x".into(),
				attachment_id: "30".into(),
				max_bytes: None,
			},
			DownloadAttachmentParams {
				channel: "10".into(),
				message_id: "20".into(),
				attachment_id: "0".into(),
				max_bytes: None,
			},
			DownloadAttachmentParams {
				channel: "10".into(),
				message_id: "20".into(),
				attachment_id: "30".into(),
				max_bytes: Some(0),
			},
			DownloadAttachmentParams {
				channel: "10".into(),
				message_id: "20".into(),
				attachment_id: "30".into(),
				max_bytes: Some(MAX_AGENT_ATTACHMENT_BYTES + 1),
			},
		] {
			assert_eq!(
				Request::new(Method::DownloadAttachment(bad))
					.validate()
					.unwrap_err()
					.0,
				ErrorCode::InvalidRequest
			);
		}

		// MessageItem includes bounded attachment metadata without raw URLs.
		let msg = model::Message {
			id: Id(1),
			channel: Id(2),
			author: model::User {
				kind: Default::default(),
				webhook: false,
				id: Id(3),
				name: "Tester".into(),
				username: None,
				avatar: None,
				discriminator: 0,
				primary_guild: None,
				cosmetics: None,
			},
			attachments: vec![model::Attachment {
				id: Id(42),
				filename: format!("{}.png", "a".repeat(300)),
				description: Some("d".repeat(600)),
				content_type: Some("image/png".into()),
				size: 1234,
				media: model::EmbedMedia {
					url: Some("https://cdn.discordapp.com/attachments/2/42/secret?hm=1".into()),
					proxy_url: Some("https://media.discordapp.net/attachments/2/42/secret".into()),
					width: 800,
					height: 600,
					..Default::default()
				},
				spoiler: true,
				duration_ms: None,
				waveform: Vec::new(),
			}],
			poll: None,
			sticker_items: Vec::new(),
			flags: 0,
			ephemeral: false,
			components: Vec::new(),
			application_id: None,
			reactions: None,
			author_roles: Vec::new(),
			author_nick: None,
			content: "look".into(),
			mentions: Vec::new(),
			mention_roles: Vec::new(),
			mention_everyone: false,
			suppress_notifications: false,
			edited: false,
			edited_at: None,
			revision: 0,
			nonce: None,
			reply_to: None,
			thread: None,
			kind: 0,
			reply_deleted: false,
			forwarded: false,
			forward_origin: None,
			interaction: None,
			unsupported: false,
			extra_content: Default::default(),
			embeds: Vec::new(),
			embeds_suppressed: false,
		};
		let item = MessageItem::from_model(&msg);
		assert_eq!(item.attachment_count, 1);
		assert_eq!(item.attachments.len(), 1);
		let att = &item.attachments[0];
		assert_eq!(att.id, "42");
		assert_eq!(att.filename.len(), MAX_ATTACHMENT_FILENAME_BYTES);
		assert_eq!(
			att.description.as_deref().unwrap().len(),
			MAX_ATTACHMENT_DESCRIPTION_BYTES
		);
		assert_eq!((att.width, att.height), (Some(800), Some(600)));
		assert!(att.is_image && !att.is_video && !att.is_audio && att.spoiler);
		let serialized = serde_json::to_string(&item).unwrap();
		assert!(!serialized.contains("cdn.discordapp.com"));
		assert!(!serialized.contains("media.discordapp.net"));

		// Framed JSON + binary stream roundtrip preserves bytes written right after '\n'.
		let payload = b"hello-binary-attachment-bytes";
		let (mut tx, rx) = tokio::io::duplex(4096);
		let header = Response::ok(ResponseData::DownloadAttachment(DownloadAttachmentResult {
			account_id: "3".into(),
			channel_id: "2".into(),
			message_id: "1".into(),
			attachment_id: "42".into(),
			filename: "a.png".into(),
			content_type: Some("image/png".into()),
			size: payload.len() as u64,
			width: Some(10),
			height: Some(10),
			is_image: true,
			is_video: false,
			is_audio: false,
			spoiler: false,
			saved_path: None,
		}));
		write_frame(&mut tx, &header, MAX_RESPONSE_BYTES)
			.await
			.unwrap();
		write_binary_chunk(&mut tx, &payload[..10]).await.unwrap();
		write_binary_chunk(&mut tx, &payload[10..]).await.unwrap();
		write_binary_eof(&mut tx).await.unwrap();

		let mut reader = BufReader::new(rx);
		let frame = read_frame_buffered(&mut reader, MAX_RESPONSE_BYTES)
			.await
			.unwrap();
		let decoded: Response = serde_json::from_slice(&frame).unwrap();
		let Some(ResponseData::DownloadAttachment(info)) = decoded.result else {
			panic!("expected DownloadAttachment");
		};
		let mut collected = Vec::new();
		let read = read_binary_stream(&mut reader, info.size, 1024, |chunk| {
			collected.extend_from_slice(chunk);
			Ok(())
		})
		.await
		.unwrap();
		assert_eq!(read, payload.len() as u64);
		assert_eq!(collected, payload);

		// Truncated stream (missing zero EOF terminator) must error.
		let (mut tx2, mut rx2) = tokio::io::duplex(256);
		write_binary_chunk(&mut tx2, b"abc").await.unwrap();
		drop(tx2);
		assert!(
			read_binary_stream(&mut rx2, 3, 10, |_| Ok(()))
				.await
				.is_err()
		);

		// Oversized chunk header must error.
		let (mut tx3, mut rx3) = tokio::io::duplex(256);
		let bad_len = (MAX_ATTACHMENT_CHUNK_BYTES as u32 + 1).to_be_bytes();
		tx3.write_all(&bad_len).await.unwrap();
		assert_eq!(
			read_binary_stream(&mut rx3, 100, 1024, |_| Ok(()))
				.await
				.unwrap_err()
				.kind(),
			io::ErrorKind::InvalidData
		);

		// Byte-count mismatch at EOF terminator must error.
		let (mut tx4, mut rx4) = tokio::io::duplex(256);
		write_binary_chunk(&mut tx4, b"ab").await.unwrap();
		write_binary_eof(&mut tx4).await.unwrap();
		assert!(
			read_binary_stream(&mut rx4, 5, 10, |_| Ok(()))
				.await
				.is_err()
		);
	}
}
