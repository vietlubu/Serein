use crate::{Id, PreferenceEdit};

/// Per-account allowlist of conversations accessible to the opt-in local agent control IPC.
/// Never synchronized to Discord; empty by default so no conversation is exposed until opted in.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct AgentControlPreferences {
	#[serde(default)]
	pub allow_all: bool,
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

	pub fn set_allow_all(&mut self, allow_all: bool) -> bool {
		if self.allow_all == allow_all {
			false
		} else {
			self.allow_all = allow_all;
			true
		}
	}

	pub fn allows_direct(&self, channel: Id) -> bool {
		channel.0 != 0 && self.allowed_channels.contains(&channel)
	}

	pub fn allows(&self, channel: Id) -> bool {
		channel.0 != 0 && (self.allow_all || self.allowed_channels.contains(&channel))
	}

	pub fn allows_channel(&self, channel: &crate::Channel) -> bool {
		if channel.id.0 == 0 {
			return false;
		}
		self.allow_all
			|| self.allowed_channels.contains(&channel.id)
			|| (channel.is_thread()
				&& channel
					.parent_id
					.is_some_and(|parent| parent.0 != 0 && self.allowed_channels.contains(&parent)))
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
		} else if self.forget(channel) {
			PreferenceEdit::Changed
		} else {
			PreferenceEdit::Unchanged
		}
	}

	pub fn forget(&mut self, channel: Id) -> bool {
		let before = self.allowed_channels.len();
		self.allowed_channels.retain(|id| *id != channel);
		self.allowed_channels.len() != before
	}

	pub fn clear(&mut self) -> bool {
		if !self.allow_all && self.allowed_channels.is_empty() {
			false
		} else {
			self.allow_all = false;
			self.allowed_channels.clear();
			true
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn sample_channel(id: u64, kind: u8, parent_id: Option<u64>) -> crate::Channel {
		crate::Channel {
			icon: None,
			last_message: None,
			id: Id(id),
			guild: Some(Id(1)),
			parent_id: parent_id.map(Id),
			position: 0,
			name: "chan".into(),
			kind,
			recipients: Vec::new(),
			owner: None,
			member_list_id: None,
			message_count: None,
			user_limit: None,
			bitrate: None,
			topic: None,
			slowmode: 0,
			tags: None,
		}
	}

	#[test]
	fn allowlist_rejects_zero_and_duplicates_and_enforces_bound() {
		let mut prefs = AgentControlPreferences::default();
		assert_eq!(prefs.set(Id(0), true), PreferenceEdit::Unchanged);
		assert!(!prefs.allows(Id(0)));
		assert_eq!(prefs.set(Id(42), true), PreferenceEdit::Changed);
		assert_eq!(prefs.set(Id(42), true), PreferenceEdit::Unchanged);
		assert!(prefs.allows(Id(42)));
		assert!(prefs.allows_direct(Id(42)));
		assert!(prefs.is_valid());

		// Threads inherit access from allowed text/forum parent channels; non-thread channels
		// under a category parent_id do not inherit.
		let thread_in_text = sample_channel(100, 11, Some(42));
		let forum_thread = sample_channel(101, 11, Some(42));
		let sibling_channel = sample_channel(102, 0, Some(42));
		assert!(prefs.allows_channel(&thread_in_text));
		assert!(prefs.allows_channel(&forum_thread));
		assert!(!prefs.allows_channel(&sibling_channel));
		assert!(!prefs.allows_direct(Id(100)));

		// allow_all enables every non-zero channel and clear() resets it.
		assert!(prefs.set_allow_all(true));
		assert!(!prefs.set_allow_all(true));
		assert!(prefs.allows(Id(500)));
		assert!(!prefs.allows_direct(Id(500)));
		assert!(prefs.allows_channel(&sibling_channel));
		assert!(!prefs.allows(Id(0)));
		assert!(!prefs.allows_channel(&sample_channel(0, 0, None)));
		assert!(prefs.set_allow_all(false));
		assert!(!prefs.allows(Id(500)));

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
		assert!(prefs.set_allow_all(true));
		assert!(prefs.clear());
		assert!(!prefs.allow_all);
		assert!(prefs.allowed_channels.is_empty());
		assert!(!prefs.clear());
	}
}
