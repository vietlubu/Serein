//! Runs one explicit Globe translation or API-key change off the UI thread.
use discord_api::translate::Error;
use eframe::egui;
use model::{ai::Preferences, translation::TranslationEngine};
use std::sync::mpsc;
use ui::translation::KeyRequest;

pub type Answer = mpsc::Receiver<Result<String, &'static str>>;
pub type KeyAnswer = mpsc::Receiver<Result<&'static str, &'static str>>;

pub fn spawn(
	runtime: &tokio::runtime::Handle,
	ctx: &egui::Context,
	demo: bool,
	text: String,
	target: &'static str,
	preferences: Preferences,
) -> Answer {
	let (send, answer) = mpsc::sync_channel(1);
	let ctx = ctx.clone();
	runtime.spawn(async move {
		let result = if demo {
			Ok(format!("[{target}] {text}"))
		} else {
			translate(text, target, preferences).await
		};
		let _ = send.send(result);
		ctx.request_repaint();
	});
	answer
}

async fn translate(
	text: String,
	target: &'static str,
	preferences: Preferences,
) -> Result<String, &'static str> {
	if text.len() > discord_api::translate::MAX_TEXT_BYTES {
		return Err("translation-error-too-long");
	}
	let name = model::translation::language(target).map_or(target, |(_, name)| name);
	let result = match preferences.translation_engine {
		TranslationEngine::Google => discord_api::translate::google(&text, target).await,
		TranslationEngine::OpenAiCompatible => {
			let key = crate::ai::load_key().await?;
			discord_api::translate::openai(
				&text,
				target,
				name,
				&preferences.endpoint,
				&preferences.translation_model,
				&key,
			)
			.await
		}
		TranslationEngine::Omp => {
			return crate::ai::Completion::Omp {
				model: preferences.translation_omp_model,
			}
			.run(discord_api::translate::prompt(target, name), text)
			.await;
		}
	};
	result.map_err(|error| match error {
		Error::TooLong => "translation-error-too-long",
		Error::InvalidEndpoint => "translation-error-endpoint",
		Error::MissingKey => "translation-error-missing-key",
		Error::Network => "translation-error-network",
		Error::RateLimited => "translation-error-rate-limited",
		Error::Unauthorized => "translation-error-unauthorized",
		Error::Status | Error::InvalidResponse | Error::ResponseLimit | Error::Empty => {
			"translation-error-response"
		}
	})
}

pub fn spawn_key(
	runtime: &tokio::runtime::Handle,
	ctx: &egui::Context,
	demo: bool,
	request: KeyRequest,
) -> KeyAnswer {
	let (send, answer) = mpsc::sync_channel(1);
	let ctx = ctx.clone();
	runtime.spawn_blocking(move || {
		let result = match request {
			KeyRequest::Save(_) if demo => Ok("translation-key-saved"),
			KeyRequest::Forget if demo => Ok("translation-key-removed"),
			KeyRequest::Save(key) => platform::translation_key::save(&key)
				.map(|()| "translation-key-saved")
				.map_err(|_| "translation-key-failed"),
			KeyRequest::Forget => platform::translation_key::forget()
				.map(|()| "translation-key-removed")
				.map_err(|_| "translation-key-failed"),
		};
		let _ = send.send(result);
		ctx.request_repaint();
	});
	answer
}
