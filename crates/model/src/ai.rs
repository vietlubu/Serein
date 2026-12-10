//! Device-local choices for AI features. API keys are stored separately by the desktop.
use crate::translation::TranslationEngine;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Provider {
	OpenAiCompatible,
	#[default]
	#[serde(other)]
	Omp,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Preferences {
	pub translation_engine: TranslationEngine,
	/// Keep the original on-disk field so existing installations retain their endpoint.
	#[serde(rename = "translation_endpoint")]
	pub endpoint: String,
	pub translation_model: String,
	pub translation_omp_model: String,
	pub summary_provider: Provider,
	pub summary_model: String,
	pub summary_omp_model: String,
}

impl Default for Preferences {
	fn default() -> Self {
		Self {
			translation_engine: TranslationEngine::default(),
			endpoint: "https://api.openai.com/v1/chat/completions".into(),
			translation_model: "gpt-4o-mini".into(),
			translation_omp_model: "@smol".into(),
			summary_provider: Provider::default(),
			summary_model: "gpt-4o-mini".into(),
			summary_omp_model: "@smol".into(),
		}
	}
}

impl Preferences {
	pub fn is_valid(&self) -> bool {
		self.endpoint.len() <= 1024
			&& [
				&self.translation_model,
				&self.translation_omp_model,
				&self.summary_model,
				&self.summary_omp_model,
			]
			.into_iter()
			.all(|model| model.len() <= 512)
	}
}
