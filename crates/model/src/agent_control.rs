use crate::{Id, PreferenceEdit};

/// Per-account allowlist of conversations accessible to the opt-in local agent control IPC.
/// Never synchronized to Discord; empty by default so no conversation is exposed until opted in.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct AgentControlPreferences {
	pub allowed_channels: Vec<Id>,
}

impl AgentControlPreferences {
	pub const MAX_ALLOWED_CHANNELS: usize = 128;
	pub const MAX_JSON_BYTES: usize = 4096;

	pub fn is_valid(&self) -> bool {
		self.allowed_channels.len() <= Self::MAX_ALLOWED_CHANNELS
			&& self.allowed_channels.capacity() <= Self::MAX_ALLOWED_CHANNELS * 2
			&& self
				.allowed_channels
				.iter()
				.enumerate()
				.all(|(index, id)| id.0 != 0 && !self.allowed_channels[..index].contains(id))
	}

	pub fn allows(&self, channel: Id) -> bool {
		channel.0 != 0 && self.allowed_channels.contains(&channel)
	}

	pub fn set(&mut self, channel: Id, allowed: bool) -> PreferenceEdit {
		if channel.0 == 0 {
			return PreferenceEdit::Unchanged;
		}
		if allowed {
			if self.allowed_channels.contains(&channel) {
				return PreferenceEdit::Unchanged;
			}
			if self.allowed_channels.len() >= Self::MAX_ALLOWED_CHANNELS {
				return PreferenceEdit::CapacityReached;
			}
			self.allowed_channels.push(channel);
			PreferenceEdit::Changed
		} else {
			if self.forget(channel) {
				PreferenceEdit::Changed
			} else {
				PreferenceEdit::Unchanged
			}
		}
	}

	pub fn forget(&mut self, channel: Id) -> bool {
		let before = self.allowed_channels.len();
		self.allowed_channels.retain(|id| *id != channel);
		self.allowed_channels.len() != before
	}

	pub fn clear(&mut self) -> bool {
		if self.allowed_channels.is_empty() {
			false
		} else {
			self.allowed_channels.clear();
			true
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn allowlist_rejects_zero_and_duplicates_and_enforces_bound() {
		let mut prefs = AgentControlPreferences::default();
		assert_eq!(prefs.set(Id(0), true), PreferenceEdit::Unchanged);
		assert!(!prefs.allows(Id(0)));
		assert_eq!(prefs.set(Id(42), true), PreferenceEdit::Changed);
		assert_eq!(prefs.set(Id(42), true), PreferenceEdit::Unchanged);
		assert!(prefs.allows(Id(42)));
		assert!(prefs.is_valid());

		prefs.allowed_channels.push(Id(42));
		assert!(!prefs.is_valid());
		prefs.allowed_channels.pop();

		for id in 1..AgentControlPreferences::MAX_ALLOWED_CHANNELS as u64 {
			if id == 42 {
				continue;
			}
			assert_eq!(prefs.set(Id(id), true), PreferenceEdit::Changed);
		}
		assert_eq!(prefs.set(Id(999), true), PreferenceEdit::Changed);
		assert_eq!(
			prefs.allowed_channels.len(),
			AgentControlPreferences::MAX_ALLOWED_CHANNELS
		);
		assert_eq!(prefs.set(Id(1000), true), PreferenceEdit::CapacityReached);
		assert!(prefs.is_valid());

		assert!(prefs.forget(Id(42)));
		assert!(!prefs.forget(Id(42)));
		assert!(!prefs.allows(Id(42)));
		assert!(prefs.clear());
		assert!(!prefs.clear());
	}
}
