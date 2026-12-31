//! Lightweight CLI client for Serein's opt-in local agent control IPC socket.

use agent_ipc::{
	ChannelFilter, ChannelsParams, CreateThreadParams, CreateThreadStatus, DEFAULT_SEND_TIMEOUT_MS,
	DEFAULT_WAIT_TIMEOUT_MS, DownloadAttachmentParams, Endpoint, ErrorCode, ForwardParams,
	InboxParams, MAX_AGENT_ATTACHMENT_BYTES, MAX_CHANNELS_LIMIT, MAX_INBOX_LIMIT,
	MAX_MESSAGES_LIMIT, MAX_SEND_TEXT_BYTES, MAX_SEND_TIMEOUT_MS, MAX_WAIT_CHANNELS,
	MAX_WAIT_TIMEOUT_MS, MIN_SEND_TIMEOUT_MS, MIN_WAIT_TIMEOUT_MS, MessagesParams, Method, Request,
	Response, ResponseData, SendParams, SendStatus, WaitParams, parse_snowflake,
};
use std::{
	ffi::OsString,
	fs,
	io::{self, Read, Write},
	path::{Path, PathBuf},
	process::ExitCode,
	time::{Duration, SystemTime, UNIX_EPOCH},
};

const EXIT_OK: u8 = 0;
const EXIT_OTHER: u8 = 1;
const EXIT_USAGE: u8 = 2;
const EXIT_UNREACHABLE: u8 = 3;
const EXIT_DENIED: u8 = 4;
const EXIT_NO_RETRY: u8 = 5;

const HELP: &str = "\
serein-ctl - Control a running Serein desktop client over local IPC

USAGE:
    serein-ctl [--socket <path>] <COMMAND>

COMMANDS:
    status
    channels [--query <text>] [--type all|dm|guild] [--limit <1..250>]
    inbox [--limit <1..50>]
    messages <channel_id> [--limit <1..50>] [--after <id>] [--before <id>]
    wait [--channel <id>]... [--after <id>] [--mentions-only] [--timeout <secs>]
    send <channel_id> (--text <text> | --stdin) [--reply-to <id>] [--timeout <secs>]
    forward <from_channel_id> <message_id> --to <channel_id> [--timeout <secs>]
    thread create <channel_id> --name <name> [--message <id>] [--private] [--timeout <secs>]
    attachment download <channel_id> <message_id> <attachment_id> --out <path> [--overwrite] [--max-bytes <bytes>]

OPTIONS:
    --socket <path>   Override SEREIN_SOCKET endpoint path
    -h, --help        Print help
    -V, --version     Print version

EXIT CODES:
    0  Success (including wait timed_out: true, send/forward sent or staged, and thread create created or staged)
    1  Other error
    2  Invalid arguments
    3  Serein unreachable or local control disabled
    4  Denied, rejected by user, or not allowed
    5  Non-retryable write outcome (needs_verification, throttled, unknown)
";

#[derive(Debug, PartialEq, Eq)]
enum Parsed {
	Help,
	Version,
	Run {
		socket: Option<OsString>,
		request: Request,
		client_timeout: Duration,
	},
	RunDownload {
		socket: Option<OsString>,
		request: Request,
		out_path: PathBuf,
		overwrite: bool,
		max_bytes: u64,
		client_timeout: Duration,
	},
}

fn parse_args(args: Vec<String>) -> Result<Parsed, String> {
	let mut iter = args.into_iter().peekable();
	let mut socket: Option<OsString> = None;

	while let Some(arg) = iter.peek() {
		match arg.as_str() {
			"-h" | "--help" => return Ok(Parsed::Help),
			"-V" | "--version" => return Ok(Parsed::Version),
			"--socket" => {
				iter.next();
				let value = iter
					.next()
					.ok_or_else(|| "Missing value for --socket".to_owned())?;
				if value.is_empty() {
					return Err("--socket must not be empty".to_owned());
				}
				socket = Some(OsString::from(value));
			}
			_ => break,
		}
	}

	let Some(cmd) = iter.next() else {
		return Err("Missing command (try --help)".to_owned());
	};

	let (method, client_timeout) = match cmd.as_str() {
		"status" => {
			if let Some(extra) = iter.next() {
				return Err(format!("Unexpected argument for status: {extra}"));
			}
			(Method::Status, Duration::from_secs(10))
		}
		"channels" => {
			let mut query = None;
			let mut kind = None;
			let mut limit = None;
			while let Some(flag) = iter.next() {
				match flag.as_str() {
					"--query" => {
						query = Some(
							iter.next()
								.ok_or_else(|| "Missing value for --query".to_owned())?,
						);
					}
					"--type" => {
						let raw = iter
							.next()
							.ok_or_else(|| "Missing value for --type".to_owned())?;
						kind = Some(match raw.as_str() {
							"all" => ChannelFilter::All,
							"dm" => ChannelFilter::Dm,
							"guild" => ChannelFilter::Guild,
							_ => {
								return Err(
									"Invalid --type (expected all, dm, or guild)".to_owned()
								);
							}
						});
					}
					"--limit" => {
						let value = parse_u16_flag("--limit", iter.next(), 1, MAX_CHANNELS_LIMIT)?;
						limit = Some(value);
					}
					"-h" | "--help" => return Ok(Parsed::Help),
					other => return Err(format!("Unknown argument for channels: {other}")),
				}
			}
			(
				Method::Channels(ChannelsParams { query, kind, limit }),
				Duration::from_secs(10),
			)
		}
		"inbox" => {
			let mut limit = None;
			while let Some(flag) = iter.next() {
				match flag.as_str() {
					"--limit" => {
						limit = Some(parse_u16_flag("--limit", iter.next(), 1, MAX_INBOX_LIMIT)?);
					}
					"-h" | "--help" => return Ok(Parsed::Help),
					other => return Err(format!("Unknown argument for inbox: {other}")),
				}
			}
			(
				Method::Inbox(InboxParams { limit }),
				Duration::from_secs(10),
			)
		}
		"messages" => {
			let channel = iter
				.next()
				.ok_or_else(|| "Missing <channel_id> for messages".to_owned())?;
			if channel == "-h" || channel == "--help" {
				return Ok(Parsed::Help);
			}
			if parse_snowflake(&channel).is_none() {
				return Err("Invalid <channel_id> snowflake".to_owned());
			}
			let mut after = None;
			let mut before = None;
			let mut limit = None;
			while let Some(flag) = iter.next() {
				match flag.as_str() {
					"--after" => {
						let id = iter
							.next()
							.ok_or_else(|| "Missing value for --after".to_owned())?;
						if parse_snowflake(&id).is_none() {
							return Err("Invalid --after snowflake".to_owned());
						}
						after = Some(id);
					}
					"--before" => {
						let id = iter
							.next()
							.ok_or_else(|| "Missing value for --before".to_owned())?;
						if parse_snowflake(&id).is_none() {
							return Err("Invalid --before snowflake".to_owned());
						}
						before = Some(id);
					}
					"--limit" => {
						let value = parse_u16_flag(
							"--limit",
							iter.next(),
							1,
							u16::from(MAX_MESSAGES_LIMIT),
						)?;
						limit = Some(value as u8);
					}
					"-h" | "--help" => return Ok(Parsed::Help),
					other => return Err(format!("Unknown argument for messages: {other}")),
				}
			}
			if after.is_some() && before.is_some() {
				return Err("Specify either --after or --before, not both".to_owned());
			}
			(
				Method::Messages(MessagesParams {
					channel,
					after,
					before,
					limit,
				}),
				Duration::from_secs(30),
			)
		}
		"wait" => {
			let mut channels = Vec::new();
			let mut after = None;
			let mut mentions_only = false;
			let mut timeout_ms = DEFAULT_WAIT_TIMEOUT_MS;
			while let Some(flag) = iter.next() {
				match flag.as_str() {
					"--channel" => {
						let id = iter
							.next()
							.ok_or_else(|| "Missing value for --channel".to_owned())?;
						if parse_snowflake(&id).is_none() {
							return Err("Invalid --channel snowflake".to_owned());
						}
						if channels.len() >= MAX_WAIT_CHANNELS {
							return Err("Too many --channel arguments (max 64)".to_owned());
						}
						channels.push(id);
					}
					"--after" => {
						let id = iter
							.next()
							.ok_or_else(|| "Missing value for --after".to_owned())?;
						if parse_snowflake(&id).is_none() {
							return Err("Invalid --after snowflake".to_owned());
						}
						after = Some(id);
					}
					"--mentions-only" => mentions_only = true,
					"--timeout" => {
						let secs = parse_u64_flag("--timeout", iter.next(), 1, 300)?;
						timeout_ms = (secs * 1000).clamp(MIN_WAIT_TIMEOUT_MS, MAX_WAIT_TIMEOUT_MS);
					}
					"-h" | "--help" => return Ok(Parsed::Help),
					other => return Err(format!("Unknown argument for wait: {other}")),
				}
			}
			let client_timeout =
				Duration::from_millis(timeout_ms).saturating_add(Duration::from_secs(10));
			(
				Method::Wait(WaitParams {
					channels,
					after,
					mentions_only,
					timeout_ms: Some(timeout_ms),
				}),
				client_timeout,
			)
		}
		"send" => {
			let channel = iter
				.next()
				.ok_or_else(|| "Missing <channel_id> for send".to_owned())?;
			if channel == "-h" || channel == "--help" {
				return Ok(Parsed::Help);
			}
			if parse_snowflake(&channel).is_none() {
				return Err("Invalid <channel_id> snowflake".to_owned());
			}
			let mut text: Option<String> = None;
			let mut use_stdin = false;
			let mut reply_to = None;
			let mut timeout_ms = DEFAULT_SEND_TIMEOUT_MS;
			while let Some(flag) = iter.next() {
				match flag.as_str() {
					"--text" => {
						if use_stdin || text.is_some() {
							return Err("Specify exactly one of --text or --stdin".to_owned());
						}
						text = Some(
							iter.next()
								.ok_or_else(|| "Missing value for --text".to_owned())?,
						);
					}
					"--stdin" => {
						if use_stdin || text.is_some() {
							return Err("Specify exactly one of --text or --stdin".to_owned());
						}
						use_stdin = true;
					}
					"--reply-to" => {
						let id = iter
							.next()
							.ok_or_else(|| "Missing value for --reply-to".to_owned())?;
						if parse_snowflake(&id).is_none() {
							return Err("Invalid --reply-to snowflake".to_owned());
						}
						reply_to = Some(id);
					}
					"--timeout" => {
						let secs = parse_u64_flag("--timeout", iter.next(), 1, 300)?;
						timeout_ms = (secs * 1000).clamp(MIN_SEND_TIMEOUT_MS, MAX_SEND_TIMEOUT_MS);
					}
					"-h" | "--help" => return Ok(Parsed::Help),
					other => return Err(format!("Unknown argument for send: {other}")),
				}
			}
			let text = if use_stdin {
				let mut buf = Vec::new();
				std::io::stdin()
					.take((MAX_SEND_TEXT_BYTES + 1) as u64)
					.read_to_end(&mut buf)
					.map_err(|error| format!("Failed reading stdin: {error}"))?;
				if buf.len() > MAX_SEND_TEXT_BYTES {
					return Err("Message text exceeds byte limit".to_owned());
				}
				String::from_utf8(buf)
					.map_err(|_| "Message stdin must be valid UTF-8".to_owned())?
			} else {
				text.ok_or_else(|| "Specify --text <text> or --stdin for send".to_owned())?
			};
			let client_timeout =
				Duration::from_millis(timeout_ms).saturating_add(Duration::from_secs(40));
			(
				Method::Send(SendParams {
					channel,
					text,
					reply_to,
					timeout_ms: Some(timeout_ms),
				}),
				client_timeout,
			)
		}
		"forward" => {
			let from_channel = iter
				.next()
				.ok_or_else(|| "Missing <from_channel_id> for forward".to_owned())?;
			if from_channel == "-h" || from_channel == "--help" {
				return Ok(Parsed::Help);
			}
			if parse_snowflake(&from_channel).is_none() {
				return Err("Invalid <from_channel_id> snowflake".to_owned());
			}
			let message_id = iter
				.next()
				.ok_or_else(|| "Missing <message_id> for forward".to_owned())?;
			if message_id == "-h" || message_id == "--help" {
				return Ok(Parsed::Help);
			}
			if parse_snowflake(&message_id).is_none() {
				return Err("Invalid <message_id> snowflake".to_owned());
			}
			let mut to_channel: Option<String> = None;
			let mut timeout_ms = DEFAULT_SEND_TIMEOUT_MS;
			while let Some(flag) = iter.next() {
				match flag.as_str() {
					"--to" => {
						let id = iter
							.next()
							.ok_or_else(|| "Missing value for --to".to_owned())?;
						if parse_snowflake(&id).is_none() {
							return Err("Invalid --to snowflake".to_owned());
						}
						to_channel = Some(id);
					}
					"--timeout" => {
						let secs = parse_u64_flag("--timeout", iter.next(), 1, 300)?;
						timeout_ms = (secs * 1000).clamp(MIN_SEND_TIMEOUT_MS, MAX_SEND_TIMEOUT_MS);
					}
					"-h" | "--help" => return Ok(Parsed::Help),
					other => return Err(format!("Unknown argument for forward: {other}")),
				}
			}
			let to_channel =
				to_channel.ok_or_else(|| "Missing --to <channel_id> for forward".to_owned())?;
			let client_timeout =
				Duration::from_millis(timeout_ms).saturating_add(Duration::from_secs(40));
			(
				Method::Forward(ForwardParams {
					from_channel,
					message_id,
					to_channel,
					timeout_ms: Some(timeout_ms),
				}),
				client_timeout,
			)
		}
		"thread" => {
			let Some(subcommand) = iter.next() else {
				return Err("Missing subcommand for thread (expected create)".to_owned());
			};
			if subcommand == "-h" || subcommand == "--help" {
				return Ok(Parsed::Help);
			}
			if subcommand != "create" {
				return Err(format!(
					"Unknown thread subcommand: {subcommand} (expected create)"
				));
			}
			let channel = iter
				.next()
				.ok_or_else(|| "Missing <channel_id> for thread create".to_owned())?;
			if channel == "-h" || channel == "--help" {
				return Ok(Parsed::Help);
			}
			if parse_snowflake(&channel).is_none() {
				return Err("Invalid <channel_id> snowflake".to_owned());
			}
			let mut name: Option<String> = None;
			let mut message: Option<String> = None;
			let mut private = false;
			let mut timeout_ms = DEFAULT_SEND_TIMEOUT_MS;
			while let Some(flag) = iter.next() {
				match flag.as_str() {
					"--name" => {
						name = Some(
							iter.next()
								.ok_or_else(|| "Missing value for --name".to_owned())?,
						);
					}
					"--message" => {
						let id = iter
							.next()
							.ok_or_else(|| "Missing value for --message".to_owned())?;
						if parse_snowflake(&id).is_none() {
							return Err("Invalid --message snowflake".to_owned());
						}
						message = Some(id);
					}
					"--private" => private = true,
					"--timeout" => {
						let secs = parse_u64_flag("--timeout", iter.next(), 1, 300)?;
						timeout_ms = (secs * 1000).clamp(MIN_SEND_TIMEOUT_MS, MAX_SEND_TIMEOUT_MS);
					}
					"-h" | "--help" => return Ok(Parsed::Help),
					other => return Err(format!("Unknown argument for thread create: {other}")),
				}
			}
			let name = name.ok_or_else(|| "Missing --name <name> for thread create".to_owned())?;
			if private && message.is_some() {
				return Err("Private threads cannot be created from a message".to_owned());
			}
			let client_timeout =
				Duration::from_millis(timeout_ms).saturating_add(Duration::from_secs(40));
			(
				Method::CreateThread(CreateThreadParams {
					channel,
					name,
					message,
					private,
					timeout_ms: Some(timeout_ms),
				}),
				client_timeout,
			)
		}
		"attachment" => {
			let Some(subcommand) = iter.next() else {
				return Err("Missing subcommand for attachment (expected download)".to_owned());
			};
			if subcommand == "-h" || subcommand == "--help" {
				return Ok(Parsed::Help);
			}
			if subcommand != "download" {
				return Err(format!(
					"Unknown attachment subcommand: {subcommand} (expected download)"
				));
			}
			let channel = iter
				.next()
				.ok_or_else(|| "Missing <channel_id> for attachment download".to_owned())?;
			if channel == "-h" || channel == "--help" {
				return Ok(Parsed::Help);
			}
			if parse_snowflake(&channel).is_none() {
				return Err("Invalid <channel_id> snowflake".to_owned());
			}
			let message_id = iter
				.next()
				.ok_or_else(|| "Missing <message_id> for attachment download".to_owned())?;
			if message_id == "-h" || message_id == "--help" {
				return Ok(Parsed::Help);
			}
			if parse_snowflake(&message_id).is_none() {
				return Err("Invalid <message_id> snowflake".to_owned());
			}
			let attachment_id = iter
				.next()
				.ok_or_else(|| "Missing <attachment_id> for attachment download".to_owned())?;
			if attachment_id == "-h" || attachment_id == "--help" {
				return Ok(Parsed::Help);
			}
			if parse_snowflake(&attachment_id).is_none() {
				return Err("Invalid <attachment_id> snowflake".to_owned());
			}
			let mut out_path: Option<PathBuf> = None;
			let mut overwrite = false;
			let mut max_bytes = MAX_AGENT_ATTACHMENT_BYTES;
			while let Some(flag) = iter.next() {
				match flag.as_str() {
					"--out" => {
						let raw = iter
							.next()
							.ok_or_else(|| "Missing value for --out".to_owned())?;
						if raw.is_empty() {
							return Err("--out must not be empty".to_owned());
						}
						out_path = Some(PathBuf::from(raw));
					}
					"--overwrite" => overwrite = true,
					"--max-bytes" => {
						max_bytes = parse_u64_flag(
							"--max-bytes",
							iter.next(),
							1,
							MAX_AGENT_ATTACHMENT_BYTES,
						)?;
					}
					"-h" | "--help" => return Ok(Parsed::Help),
					other => {
						return Err(format!("Unknown argument for attachment download: {other}"));
					}
				}
			}
			let out_path = out_path
				.ok_or_else(|| "Missing --out <path> for attachment download".to_owned())?;
			let request = Request::new(Method::DownloadAttachment(DownloadAttachmentParams {
				channel,
				message_id,
				attachment_id,
				max_bytes: Some(max_bytes),
			}));
			if let Err((_, message)) = request.validate() {
				return Err(message.to_owned());
			}
			return Ok(Parsed::RunDownload {
				socket,
				request,
				out_path,
				overwrite,
				max_bytes,
				client_timeout: Duration::from_secs(180),
			});
		}
		other => return Err(format!("Unknown command: {other} (try --help)")),
	};

	let request = Request::new(method);
	if let Err((_, message)) = request.validate() {
		return Err(message.to_owned());
	}

	Ok(Parsed::Run {
		socket,
		request,
		client_timeout,
	})
}

fn parse_u16_flag(flag: &str, value: Option<String>, min: u16, max: u16) -> Result<u16, String> {
	let raw = value.ok_or_else(|| format!("Missing value for {flag}"))?;
	let parsed = raw
		.parse::<u16>()
		.map_err(|_| format!("Invalid integer for {flag}: {raw}"))?;
	if !(min..=max).contains(&parsed) {
		return Err(format!("{flag} must be between {min} and {max}"));
	}
	Ok(parsed)
}

fn parse_u64_flag(flag: &str, value: Option<String>, min: u64, max: u64) -> Result<u64, String> {
	let raw = value.ok_or_else(|| format!("Missing value for {flag}"))?;
	let parsed = raw
		.parse::<u64>()
		.map_err(|_| format!("Invalid integer for {flag}: {raw}"))?;
	if !(min..=max).contains(&parsed) {
		return Err(format!("{flag} must be between {min} and {max}"));
	}
	Ok(parsed)
}

fn exit_code_for_response(response: &Response) -> u8 {
	if response.ok {
		if let Some(ResponseData::Send(result)) = &response.result {
			return match result.status {
				SendStatus::Sent | SendStatus::Staged => EXIT_OK,
				SendStatus::RejectedByUser | SendStatus::ConfirmationTimedOut => EXIT_DENIED,
				SendStatus::Throttled | SendStatus::NeedsVerification | SendStatus::Unknown => {
					EXIT_NO_RETRY
				}
				SendStatus::Failed => EXIT_OTHER,
			};
		}
		if let Some(ResponseData::Forward(result)) = &response.result {
			return match result.status {
				SendStatus::Sent | SendStatus::Staged => EXIT_OK,
				SendStatus::RejectedByUser | SendStatus::ConfirmationTimedOut => EXIT_DENIED,
				SendStatus::Throttled | SendStatus::NeedsVerification | SendStatus::Unknown => {
					EXIT_NO_RETRY
				}
				SendStatus::Failed => EXIT_OTHER,
			};
		}
		if let Some(ResponseData::CreateThread(result)) = &response.result {
			return match result.status {
				CreateThreadStatus::Created | CreateThreadStatus::Staged => EXIT_OK,
				CreateThreadStatus::RejectedByUser | CreateThreadStatus::ConfirmationTimedOut => {
					EXIT_DENIED
				}
				CreateThreadStatus::Throttled | CreateThreadStatus::Unknown => EXIT_NO_RETRY,
				CreateThreadStatus::Failed => EXIT_OTHER,
			};
		}
		return EXIT_OK;
	}
	match response.error.as_ref().map(|e| e.code) {
		Some(ErrorCode::Disabled | ErrorCode::NotConnected | ErrorCode::NotAuthenticated) => {
			EXIT_UNREACHABLE
		}
		Some(ErrorCode::NotAllowed | ErrorCode::Forbidden) => EXIT_DENIED,
		Some(ErrorCode::InvalidRequest | ErrorCode::UnsupportedVersion) => EXIT_USAGE,
		_ => EXIT_OTHER,
	}
}

fn print_error(code: &str, message: &str) {
	let payload = serde_json::json!({
		"ok": false,
		"error": {
			"code": code,
			"message": message,
		}
	});
	println!("{payload}");
}

fn resolve_cli_endpoint(socket: Option<OsString>) -> Result<Endpoint, std::io::Error> {
	let configured = socket.or_else(|| std::env::var_os("SEREIN_SOCKET"));
	agent_ipc::resolve_endpoint(configured, cfg!(feature = "development-data"))
}

fn validate_destination(path: &Path, overwrite: bool) -> Result<(), String> {
	if path.file_name().is_none() {
		return Err("--out must specify a file path".to_owned());
	}
	let parent = match path.parent() {
		Some(parent) if !parent.as_os_str().is_empty() => parent,
		_ => Path::new("."),
	};
	let parent_meta =
		fs::metadata(parent).map_err(|error| format!("Cannot access output directory: {error}"))?;
	if !parent_meta.is_dir() {
		return Err("Output parent path is not a directory".to_owned());
	}
	match fs::symlink_metadata(path) {
		Ok(meta) if meta.file_type().is_symlink() => {
			Err("Refusing to write to a symlink".to_owned())
		}
		Ok(meta) if !meta.is_file() => {
			Err("Destination exists and is not a regular file".to_owned())
		}
		Ok(_) if !overwrite => {
			Err("Destination already exists (pass --overwrite to replace)".to_owned())
		}
		Ok(_) => Ok(()),
		Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
		Err(error) => Err(format!("Cannot access destination: {error}")),
	}
}

struct PartialFile {
	parent: PathBuf,
	path: Option<PathBuf>,
	file: Option<fs::File>,
}

impl PartialFile {
	fn new(out_path: &Path) -> Self {
		let parent = match out_path.parent() {
			Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
			_ => PathBuf::from("."),
		};
		Self {
			parent,
			path: None,
			file: None,
		}
	}

	fn ensure_created(&mut self) -> io::Result<&mut fs::File> {
		if let Some(ref mut file) = self.file {
			return Ok(file);
		}
		let pid = std::process::id();
		let nanos = SystemTime::now()
			.duration_since(UNIX_EPOCH)
			.unwrap_or_default()
			.as_nanos();
		let mut last_err = None;
		for attempt in 0..16u32 {
			let candidate = self
				.parent
				.join(format!(".serein-ctl-{pid}-{nanos}-{attempt}.partial"));
			let mut options = fs::OpenOptions::new();
			options.write(true).create_new(true);
			#[cfg(unix)]
			{
				use std::os::unix::fs::OpenOptionsExt;
				options.mode(0o600);
			}
			match options.open(&candidate) {
				Ok(file) => {
					self.path = Some(candidate);
					self.file = Some(file);
					return Ok(self.file.as_mut().expect("just inserted"));
				}
				Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
					last_err = Some(error);
				}
				Err(error) => return Err(error),
			}
		}
		Err(last_err
			.unwrap_or_else(|| io::Error::new(io::ErrorKind::AlreadyExists, "temp file collision")))
	}

	fn write_chunk(&mut self, chunk: &[u8]) -> io::Result<()> {
		let file = self.ensure_created()?;
		file.write_all(chunk)
	}

	fn commit(mut self, out_path: &Path, overwrite: bool) -> Result<(), String> {
		let Some(file) = self.file.take() else {
			return Err("No attachment bytes received".to_owned());
		};
		let Some(partial_path) = self.path.clone() else {
			return Err("Temporary download file missing".to_owned());
		};
		file.sync_all()
			.map_err(|error| format!("Failed to flush downloaded file: {error}"))?;
		drop(file);

		if !overwrite {
			match fs::hard_link(&partial_path, out_path) {
				Ok(()) => {
					let _ = fs::remove_file(&partial_path);
					self.path = None;
					return Ok(());
				}
				Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
					return Err(
						"Destination already exists (pass --overwrite to replace)".to_owned()
					);
				}
				Err(error)
					if matches!(
						error.kind(),
						io::ErrorKind::Unsupported | io::ErrorKind::PermissionDenied
					) =>
				{
					// Atomic no-clobber claim on filesystems that do not support hard links.
					let placeholder = fs::OpenOptions::new()
						.write(true)
						.create_new(true)
						.open(out_path)
						.map_err(|claim_err| {
							if claim_err.kind() == io::ErrorKind::AlreadyExists {
								"Destination already exists (pass --overwrite to replace)"
									.to_owned()
							} else {
								format!("Failed to create destination file: {claim_err}")
							}
						})?;
					drop(placeholder);
					if let Err(rename_err) = fs::rename(&partial_path, out_path) {
						let _ = fs::remove_file(out_path);
						return Err(format!("Failed to finalize downloaded file: {rename_err}"));
					}
					self.path = None;
					return Ok(());
				}
				Err(error) => {
					return Err(format!("Failed to publish downloaded file: {error}"));
				}
			}
		}

		match fs::symlink_metadata(out_path) {
			Ok(meta) if meta.file_type().is_symlink() => {
				return Err("Refusing to overwrite a symlink".to_owned());
			}
			Ok(meta) if !meta.is_file() => {
				return Err("Destination exists and is not a regular file".to_owned());
			}
			Ok(_) => {}
			Err(error) if error.kind() == io::ErrorKind::NotFound => {}
			Err(error) => return Err(format!("Cannot access destination: {error}")),
		}
		fs::rename(&partial_path, out_path)
			.map_err(|error| format!("Failed to finalize downloaded file: {error}"))?;
		self.path = None;
		Ok(())
	}
}

impl Drop for PartialFile {
	fn drop(&mut self) {
		self.file.take();
		if let Some(path) = self.path.take() {
			let _ = fs::remove_file(path);
		}
	}
}

fn main() -> ExitCode {
	let parsed = match parse_args(std::env::args().skip(1).collect()) {
		Ok(parsed) => parsed,
		Err(message) => {
			print_error("invalid_args", &message);
			return ExitCode::from(EXIT_USAGE);
		}
	};
	let (socket, request, client_timeout, download) = match parsed {
		Parsed::Help => {
			print!("{HELP}");
			return ExitCode::from(EXIT_OK);
		}
		Parsed::Version => {
			println!("serein-ctl {}", env!("CARGO_PKG_VERSION"));
			return ExitCode::from(EXIT_OK);
		}
		Parsed::Run {
			socket,
			request,
			client_timeout,
		} => (socket, request, client_timeout, None),
		Parsed::RunDownload {
			socket,
			request,
			out_path,
			overwrite,
			max_bytes,
			client_timeout,
		} => (
			socket,
			request,
			client_timeout,
			Some((out_path, overwrite, max_bytes)),
		),
	};

	if let Some((ref out_path, overwrite, _)) = download
		&& let Err(message) = validate_destination(out_path, overwrite)
	{
		print_error("invalid_destination", &message);
		return ExitCode::from(EXIT_OTHER);
	}

	let endpoint = match resolve_cli_endpoint(socket) {
		Ok(endpoint) => endpoint,
		Err(error) => {
			print_error("invalid_socket", &error.to_string());
			return ExitCode::from(EXIT_USAGE);
		}
	};

	let runtime = match tokio::runtime::Builder::new_current_thread()
		.enable_all()
		.build()
	{
		Ok(rt) => rt,
		Err(error) => {
			print_error("internal", &error.to_string());
			return ExitCode::from(EXIT_OTHER);
		}
	};

	if let Some((out_path, overwrite, max_bytes)) = download {
		let mut partial = PartialFile::new(&out_path);
		return match runtime.block_on(agent_ipc::call_download(
			&endpoint,
			&request,
			max_bytes,
			client_timeout,
			|chunk| partial.write_chunk(chunk),
		)) {
			Ok(mut response) => {
				if response.ok {
					if let Err(message) = partial.commit(&out_path, overwrite) {
						print_error("write_failed", &message);
						return ExitCode::from(EXIT_OTHER);
					}
					if let Some(ResponseData::DownloadAttachment(ref mut info)) = response.result {
						info.saved_path = Some(out_path.display().to_string());
					}
				}
				let code = exit_code_for_response(&response);
				if let Ok(line) = serde_json::to_string(&response) {
					println!("{line}");
				}
				ExitCode::from(code)
			}
			Err(agent_ipc::ClientError::Connect(error)) => {
				print_error(
					"unreachable",
					&format!(
						"Could not connect to Serein at {}: {error}",
						endpoint.display()
					),
				);
				ExitCode::from(EXIT_UNREACHABLE)
			}
			Err(agent_ipc::ClientError::Timeout) => {
				print_error("timeout", "Timed out waiting for Serein response");
				ExitCode::from(EXIT_OTHER)
			}
			Err(error) => {
				print_error("ipc_error", &error.to_string());
				ExitCode::from(EXIT_OTHER)
			}
		};
	}

	match runtime.block_on(agent_ipc::call(&endpoint, &request, client_timeout)) {
		Ok(response) => {
			let code = exit_code_for_response(&response);
			if let Ok(line) = serde_json::to_string(&response) {
				println!("{line}");
			}
			ExitCode::from(code)
		}
		Err(agent_ipc::ClientError::Connect(error)) => {
			print_error(
				"unreachable",
				&format!(
					"Could not connect to Serein at {}: {error}",
					endpoint.display()
				),
			);
			ExitCode::from(EXIT_UNREACHABLE)
		}
		Err(agent_ipc::ClientError::Timeout) => {
			let non_retryable = matches!(
				request.method,
				Method::Send(_) | Method::Forward(_) | Method::CreateThread(_)
			);
			let message = if non_retryable {
				"Timed out waiting for Serein; do not retry blindly because the action may already have completed"
			} else {
				"Timed out waiting for Serein response"
			};
			let code = if non_retryable {
				EXIT_NO_RETRY
			} else {
				EXIT_OTHER
			};
			print_error("timeout", message);
			ExitCode::from(code)
		}
		Err(error) => {
			print_error("ipc_error", &error.to_string());
			ExitCode::from(EXIT_OTHER)
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn args(items: &[&str]) -> Vec<String> {
		items.iter().map(|s| (*s).to_owned()).collect()
	}

	#[test]
	fn parses_commands_and_rejects_invalid_combinations() {
		assert!(parse_args(args(&["messages", "10", "--after", "1", "--before", "2"])).is_err());
		assert!(parse_args(args(&["wait", "--timeout", "0"])).is_err());
		assert!(parse_args(args(&["wait", "--timeout", "301"])).is_err());
		assert!(parse_args(args(&["send", "10", "--text", "hi", "--stdin"])).is_err());
		assert!(parse_args(args(&["send", "10"])).is_err());
		assert!(parse_args(args(&["forward", "10", "55"])).is_err());
		assert!(
			parse_args(args(&[
				"thread",
				"create",
				"10",
				"--name",
				"Secret",
				"--message",
				"55",
				"--private"
			]))
			.is_err()
		);
		assert!(parse_args(args(&["thread", "create", "10"])).is_err());

		let Parsed::Run {
			socket, request, ..
		} = parse_args(args(&[
			"--socket",
			"/tmp/test.sock",
			"wait",
			"--channel",
			"10",
			"--channel",
			"20",
			"--after",
			"99",
			"--mentions-only",
			"--timeout",
			"15",
		]))
		.unwrap()
		else {
			panic!("expected run");
		};
		assert_eq!(socket, Some(OsString::from("/tmp/test.sock")));
		assert_eq!(
			request.method,
			Method::Wait(WaitParams {
				channels: vec!["10".into(), "20".into()],
				after: Some("99".into()),
				mentions_only: true,
				timeout_ms: Some(15_000),
			})
		);

		let Parsed::Run { request, .. } =
			parse_args(args(&["send", "10", "--text", "hello", "--reply-to", "55"])).unwrap()
		else {
			panic!("expected send");
		};
		assert_eq!(
			request.method,
			Method::Send(SendParams {
				channel: "10".into(),
				text: "hello".into(),
				reply_to: Some("55".into()),
				timeout_ms: Some(DEFAULT_SEND_TIMEOUT_MS),
			})
		);

		let Parsed::Run { request, .. } = parse_args(args(&[
			"forward",
			"10",
			"55",
			"--to",
			"20",
			"--timeout",
			"45",
		]))
		.unwrap() else {
			panic!("expected forward");
		};
		assert_eq!(
			request.method,
			Method::Forward(ForwardParams {
				from_channel: "10".into(),
				message_id: "55".into(),
				to_channel: "20".into(),
				timeout_ms: Some(45_000),
			})
		);

		let Parsed::Run { request, .. } = parse_args(args(&[
			"thread",
			"create",
			"10",
			"--name",
			"Release notes",
			"--message",
			"55",
			"--timeout",
			"30",
		]))
		.unwrap() else {
			panic!("expected thread create");
		};
		assert_eq!(
			request.method,
			Method::CreateThread(CreateThreadParams {
				channel: "10".into(),
				name: "Release notes".into(),
				message: Some("55".into()),
				private: false,
				timeout_ms: Some(30_000),
			})
		);

		let make_send_resp = |status| {
			Response::ok(ResponseData::Send(agent_ipc::SendResult {
				account_id: "1".into(),
				channel_id: "10".into(),
				status,
				message_id: None,
				detail: None,
				retry_safe: false,
			}))
		};
		assert_eq!(
			exit_code_for_response(&make_send_resp(SendStatus::Staged)),
			EXIT_OK
		);

		let make_forward_resp = |status| {
			Response::ok(ResponseData::Forward(agent_ipc::ForwardResult {
				account_id: "1".into(),
				from_channel_id: "10".into(),
				source_message_id: "55".into(),
				to_channel_id: "20".into(),
				status,
				message_id: None,
				detail: None,
				retry_safe: false,
			}))
		};
		assert_eq!(
			exit_code_for_response(&make_forward_resp(SendStatus::Sent)),
			EXIT_OK
		);
		assert_eq!(
			exit_code_for_response(&make_forward_resp(SendStatus::Staged)),
			EXIT_OK
		);
		assert_eq!(
			exit_code_for_response(&make_forward_resp(SendStatus::RejectedByUser)),
			EXIT_DENIED
		);
		assert_eq!(
			exit_code_for_response(&make_forward_resp(SendStatus::NeedsVerification)),
			EXIT_NO_RETRY
		);
		assert_eq!(
			exit_code_for_response(&make_forward_resp(SendStatus::Unknown)),
			EXIT_NO_RETRY
		);

		let make_thread_resp = |status| {
			Response::ok(ResponseData::CreateThread(agent_ipc::CreateThreadResult {
				account_id: "1".into(),
				channel_id: "10".into(),
				status,
				thread_id: None,
				thread_name: None,
				private: false,
				allowed: false,
				detail: None,
				retry_safe: false,
			}))
		};
		assert_eq!(
			exit_code_for_response(&make_thread_resp(CreateThreadStatus::Created)),
			EXIT_OK
		);
		assert_eq!(
			exit_code_for_response(&make_thread_resp(CreateThreadStatus::Staged)),
			EXIT_OK
		);
		assert_eq!(
			exit_code_for_response(&make_thread_resp(CreateThreadStatus::RejectedByUser)),
			EXIT_DENIED
		);
		assert_eq!(
			exit_code_for_response(&make_thread_resp(CreateThreadStatus::Throttled)),
			EXIT_NO_RETRY
		);
		assert_eq!(
			exit_code_for_response(&make_thread_resp(CreateThreadStatus::Unknown)),
			EXIT_NO_RETRY
		);
		assert_eq!(
			exit_code_for_response(&make_thread_resp(CreateThreadStatus::Failed)),
			EXIT_OTHER
		);

		assert!(parse_args(args(&["attachment"])).is_err());
		assert!(parse_args(args(&["attachment", "list", "10", "20", "30"])).is_err());
		assert!(parse_args(args(&["attachment", "download", "10", "20", "30"])).is_err());
		assert!(
			parse_args(args(&[
				"attachment",
				"download",
				"10",
				"20",
				"30",
				"--out",
				"out.png",
				"--max-bytes",
				"0",
			]))
			.is_err()
		);
		assert!(
			parse_args(args(&[
				"attachment",
				"download",
				"10",
				"20",
				"30",
				"--out",
				"out.png",
				"--max-bytes",
				"26214401",
			]))
			.is_err()
		);
		let Parsed::RunDownload {
			request,
			out_path,
			overwrite,
			max_bytes,
			..
		} = parse_args(args(&[
			"attachment",
			"download",
			"10",
			"20",
			"30",
			"--out",
			"dir/out.png",
			"--overwrite",
			"--max-bytes",
			"4096",
		]))
		.unwrap()
		else {
			panic!("expected attachment download");
		};
		assert_eq!(
			request.method,
			Method::DownloadAttachment(DownloadAttachmentParams {
				channel: "10".into(),
				message_id: "20".into(),
				attachment_id: "30".into(),
				max_bytes: Some(4096),
			})
		);
		assert_eq!(out_path, PathBuf::from("dir/out.png"));
		assert!(overwrite);
		assert_eq!(max_bytes, 4096);
	}

	#[test]
	fn partial_file_enforces_no_clobber_overwrite_symlink_and_drop_cleanup() {
		let dir = std::env::temp_dir().join(format!(
			"serein-ctl-partial-test-{}-{}",
			std::process::id(),
			SystemTime::now()
				.duration_since(UNIX_EPOCH)
				.unwrap_or_default()
				.as_nanos()
		));
		fs::create_dir_all(&dir).unwrap();
		let dest = dir.join("image.png");

		// Uncommitted PartialFile removes its temporary sibling on Drop.
		let mut dropped = PartialFile::new(&dest);
		dropped.write_chunk(b"partial-bytes").unwrap();
		let temp_path = dropped.path.clone().unwrap();
		assert!(temp_path.exists());
		drop(dropped);
		assert!(!temp_path.exists());
		assert!(!dest.exists());

		// Commit writes file without clobbering existing destination.
		validate_destination(&dest, false).unwrap();
		let mut ok_partial = PartialFile::new(&dest);
		ok_partial.write_chunk(b"first").unwrap();
		ok_partial.commit(&dest, false).unwrap();
		assert_eq!(fs::read(&dest).unwrap(), b"first");

		assert!(validate_destination(&dest, false).is_err());
		let mut clobber = PartialFile::new(&dest);
		clobber.write_chunk(b"second").unwrap();
		let clobber_temp = clobber.path.clone().unwrap();
		assert!(clobber.commit(&dest, false).is_err());
		assert!(!clobber_temp.exists());
		assert_eq!(fs::read(&dest).unwrap(), b"first");

		// --overwrite replaces an existing regular file atomically.
		validate_destination(&dest, true).unwrap();
		let mut replace = PartialFile::new(&dest);
		replace.write_chunk(b"replaced").unwrap();
		replace.commit(&dest, true).unwrap();
		assert_eq!(fs::read(&dest).unwrap(), b"replaced");

		// Directories are rejected.
		let subdir = dir.join("subdir");
		fs::create_dir(&subdir).unwrap();
		assert!(validate_destination(&subdir, true).is_err());

		// Symlinks are rejected even with --overwrite.
		#[cfg(unix)]
		{
			let link = dir.join("link.png");
			std::os::unix::fs::symlink(&dest, &link).unwrap();
			assert!(validate_destination(&link, true).is_err());
			let mut symlink_partial = PartialFile::new(&link);
			symlink_partial.write_chunk(b"bad").unwrap();
			assert!(symlink_partial.commit(&link, true).is_err());
			assert_eq!(fs::read(&dest).unwrap(), b"replaced");
		}

		let _ = fs::remove_dir_all(&dir);
	}
}
