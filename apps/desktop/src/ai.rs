//! Shared completion providers for user-triggered AI requests.
use discord_api::translate::Error;
use std::{
	io::{Read, Write},
	path::PathBuf,
	process::Stdio,
	time::{Duration, Instant},
};

pub enum Completion {
	Omp { model: String },
	OpenAi { endpoint: String, model: String },
}

impl Completion {
	pub async fn run(self, prompt: String, input: String) -> Result<String, &'static str> {
		match self {
			Self::Omp { model } => tokio::task::spawn_blocking(move || omp(&model, &prompt, input))
				.await
				.map_err(|_| "ai-error-omp")?,
			Self::OpenAi { endpoint, model } => {
				let key = load_key().await?;
				discord_api::translate::complete(&endpoint, &model, &key, &prompt, &input)
					.await
					.map_err(error_label)
			}
		}
	}
}

pub async fn load_key() -> Result<zeroize::Zeroizing<String>, &'static str> {
	tokio::task::spawn_blocking(platform::translation_key::load)
		.await
		.map_err(|_| "translation-key-failed")?
		.map_err(|_| "translation-key-failed")?
		.ok_or("ai-error-missing-key")
}

pub type ModelAnswer = std::sync::mpsc::Receiver<Result<Vec<String>, &'static str>>;

pub fn spawn_models(
	runtime: &tokio::runtime::Handle,
	ctx: &eframe::egui::Context,
	endpoint: String,
	demo: bool,
) -> ModelAnswer {
	let (send, receive) = std::sync::mpsc::sync_channel(1);
	let ctx = ctx.clone();
	runtime.spawn(async move {
		let result = if demo {
			Ok(
				["gpt-4o-mini", "synthetic-summary", "synthetic-translation"]
					.into_iter()
					.map(str::to_owned)
					.collect(),
			)
		} else {
			match load_key().await {
				Ok(key) => discord_api::translate::list_models(&endpoint, &key)
					.await
					.map_err(|error| match error {
						Error::InvalidEndpoint => "ai-models-endpoint",
						_ => error_label(error),
					}),
				Err(error) => Err(error),
			}
		};
		let _ = send.send(result);
		ctx.request_repaint();
	});
	receive
}

fn error_label(error: Error) -> &'static str {
	match error {
		Error::TooLong => "translation-error-too-long",
		Error::InvalidEndpoint => "ai-error-config",
		Error::MissingKey => "ai-error-missing-key",
		Error::Network | Error::RateLimited | Error::Unauthorized | Error::Status => {
			"ai-error-request"
		}
		Error::InvalidResponse | Error::ResponseLimit | Error::Empty => "ai-error-response",
	}
}

/// `--no-tools` still exposes MCP tools; `always-ask` makes every call fail without a UI.
const OMP_ARGS: &[&str] = &[
	"-p",
	"--no-session",
	"--no-tools",
	"--approval-mode",
	"always-ask",
	"--no-title",
	"--no-extensions",
	"--no-skills",
	"--no-rules",
	"--no-context-files",
	"--no-lsp",
	"--max-time",
	"120",
];
const MAX_OUTPUT_BYTES: usize = 64 * 1024;
// omp's own --max-time is 120 seconds.
const DEADLINE: Duration = Duration::from_secs(150);

fn omp(model: &str, prompt: &str, input: String) -> Result<String, &'static str> {
	let model = model.trim();
	if model.is_empty()
		|| model.len() > 512
		|| model.starts_with('-')
		|| model.chars().any(char::is_control)
	{
		return Err("ai-error-config");
	}
	let path = locate().ok_or("ai-error-omp-missing")?;
	let mut command = std::process::Command::new(path);
	command
		.args(OMP_ARGS)
		.arg("--model")
		.arg(model)
		.arg("--system-prompt")
		.arg(prompt)
		// omp needs HOME for its login and model roles, so the environment is inherited.
		.current_dir(std::env::temp_dir())
		.stdin(Stdio::piped())
		.stdout(Stdio::piped())
		.stderr(Stdio::null());
	#[cfg(windows)]
	{
		use std::os::windows::process::CommandExt;
		command.creation_flags(0x0800_0000);
	}
	let mut child = command.spawn().map_err(|_| "ai-error-omp")?;
	let mut stdin = child.stdin.take().ok_or("ai-error-omp")?;
	let stdout = child.stdout.take().ok_or("ai-error-omp")?;
	// Both pipes run concurrently so neither side blocks on a full buffer.
	std::thread::spawn(move || {
		let _ = stdin.write_all(input.as_bytes());
	});
	let reader = std::thread::spawn(move || {
		let mut output = Vec::new();
		let _ = stdout
			.take(MAX_OUTPUT_BYTES as u64 + 1)
			.read_to_end(&mut output);
		output
	});
	let started = Instant::now();
	let status = loop {
		match child.try_wait() {
			Ok(Some(status)) => break status,
			Ok(None) if started.elapsed() < DEADLINE => {
				std::thread::sleep(Duration::from_millis(50))
			}
			_ => {
				let _ = child.kill();
				let _ = child.wait();
				return Err("ai-error-omp-timeout");
			}
		}
	};
	if !status.success() {
		return Err("ai-error-omp");
	}
	let output = reader.join().map_err(|_| "ai-error-omp")?;
	let text = String::from_utf8_lossy(&output);
	let text = text.trim();
	if text.is_empty() {
		return Err("ai-error-response");
	}
	if text.len() > MAX_OUTPUT_BYTES {
		return Err("ai-error-response");
	}
	Ok(text.to_owned())
}

fn locate() -> Option<PathBuf> {
	let name = if cfg!(windows) { "omp.exe" } else { "omp" };
	let home =
		std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from);
	std::env::var_os("PATH")
		.map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
		.unwrap_or_default()
		.into_iter()
		.chain(
			home.iter()
				.flat_map(|home| [home.join(".bun/bin"), home.join(".local/bin")]),
		)
		.chain(["/opt/homebrew/bin", "/usr/local/bin"].map(PathBuf::from))
		.map(|dir| dir.join(name))
		.find(|path| path.is_file())
}
