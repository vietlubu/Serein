use super::{LocalStore, Result, StoreError};
use model::{AgentControlPreferences, Id};
use rusqlite::{OptionalExtension, params};

impl LocalStore {
	pub fn agent_control_preferences(&self, account: Id) -> Result<AgentControlPreferences> {
		let value: Option<Option<String>> = self.0.query_row(
			"SELECT CASE WHEN typeof(value)='text' AND length(CAST(value AS BLOB))<=4096 THEN value ELSE NULL END FROM agent_control_preferences WHERE account=?1",
			[account.to_string()],
			|row| row.get(0),
		).optional()?;
		let value = match value {
			None => AgentControlPreferences::default(),
			Some(None) => return Err(StoreError::Incompatible),
			Some(Some(value)) => serde_json::from_str::<AgentControlPreferences>(&value)
				.map_err(|_| StoreError::Incompatible)?,
		};
		if !value.is_valid() {
			return Err(StoreError::Incompatible);
		}
		Ok(value)
	}

	pub fn save_agent_control_preferences(
		&self,
		account: Id,
		value: &AgentControlPreferences,
	) -> Result<()> {
		if !value.is_valid() {
			return Err(StoreError::Capacity);
		}
		let encoded = serde_json::to_string(value).map_err(|_| StoreError::Incompatible)?;
		if encoded.len() > AgentControlPreferences::MAX_JSON_BYTES {
			return Err(StoreError::Capacity);
		}
		self.0.execute(
			"INSERT INTO agent_control_preferences(account,value) VALUES(?1,?2) ON CONFLICT(account) DO UPDATE SET value=excluded.value",
			params![account.to_string(), encoded],
		)?;
		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::AppPreferences;
	use model::PreferenceEdit;

	#[test]
	fn agent_control_preferences_round_trip_isolate_accounts_and_reject_tampering() {
		let mut store =
			LocalStore::initialize(rusqlite::Connection::open_in_memory().unwrap()).unwrap();
		assert!(!store.app_preferences().unwrap().agent_control_enabled);
		assert!(!store.app_preferences().unwrap().agent_control_auto_send);

		let legacy_json = r#"{"notifications_enabled":true}"#;
		let decoded: AppPreferences = serde_json::from_str(legacy_json).unwrap();
		assert!(!decoded.agent_control_enabled);
		assert!(!decoded.agent_control_auto_send);

		let saved_prefs = AppPreferences {
			agent_control_enabled: true,
			agent_control_auto_send: true,
			..Default::default()
		};
		store.save_app_preferences(&saved_prefs).unwrap();
		let loaded_prefs = store.app_preferences().unwrap();
		assert!(loaded_prefs.agent_control_enabled);
		assert!(loaded_prefs.agent_control_auto_send);

		let legacy_allowlist: AgentControlPreferences =
			serde_json::from_str(r#"{"allowed_channels":["101"]}"#).unwrap();
		assert!(!legacy_allowlist.allow_all);
		assert!(legacy_allowlist.allows_direct(Id(101)));

		let mut prefs = AgentControlPreferences::default();
		assert_eq!(prefs.set(Id(101), true), PreferenceEdit::Changed);
		assert_eq!(prefs.set(Id(202), true), PreferenceEdit::Changed);
		assert!(prefs.set_allow_all(true));
		store.save_agent_control_preferences(Id(1), &prefs).unwrap();
		store.save_agent_control_preferences(Id(2), &prefs).unwrap();
		assert_eq!(store.agent_control_preferences(Id(1)).unwrap(), prefs);
		assert!(store.agent_control_preferences(Id(1)).unwrap().allow_all);
		assert_eq!(
			store.agent_control_preferences(Id(3)).unwrap(),
			AgentControlPreferences::default()
		);

		store.forget_account(Id(1)).unwrap();
		assert_eq!(
			store.agent_control_preferences(Id(1)).unwrap(),
			AgentControlPreferences::default()
		);
		assert_eq!(store.agent_control_preferences(Id(2)).unwrap(), prefs);

		store
			.0
			.execute(
				"UPDATE agent_control_preferences SET value=?1 WHERE account='2'",
				[r#"{"allowed_channels":["9","9"]}"#],
			)
			.unwrap();
		assert_eq!(
			store.agent_control_preferences(Id(2)),
			Err(StoreError::Incompatible)
		);

		store
			.0
			.execute_batch("PRAGMA ignore_check_constraints=ON;")
			.unwrap();
		store
			.0
			.execute(
				"UPDATE agent_control_preferences SET value=?1 WHERE account='2'",
				["x".repeat(AgentControlPreferences::MAX_JSON_BYTES + 1)],
			)
			.unwrap();
		assert_eq!(
			store.agent_control_preferences(Id(2)),
			Err(StoreError::Incompatible)
		);
	}
}
