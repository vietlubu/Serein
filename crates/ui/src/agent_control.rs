//! Settings section and mandatory in-app send confirmation modal for local agent control.
use crate::{design, dialog, i18n::Language, icons};
use client_core::{State, auth::AuthState};
use egui::RichText;
use model::{AgentControlPreferences, Channel, Id, PreferenceEdit};

pub struct AgentSendPrompt {
	pub id: u64,
	pub generation: u64,
	pub account: Id,
	pub channel: Id,
	pub destination_label: String,
	pub text: String,
	pub reply_to: Option<Id>,
	pub can_send: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentSendDecision {
	Confirm(u64),
	Cancel(u64),
}

pub(crate) fn show_confirm_modal(
	ctx: &egui::Context,
	prompt: &AgentSendPrompt,
) -> Option<AgentSendDecision> {
	let mut decision = None;
	let modal = dialog::Dialog::new(
		("agent-send-confirm", prompt.id),
		crate::i18n::translate("agent-control-confirm-heading"),
	)
	.subtitle(crate::i18n::translate("agent-control-confirm-subtitle"))
	.icon(icons::Icon::Send)
	.width(500.0)
	.show(ctx, |body| {
		body.scroll(220.0, |ui| {
			let colors = design::palette(ui);
			ui.spacing_mut().item_spacing.y = 8.0;
			design::notice(ui, design::Level::Warning, "agent-control-confirm-warning");
			design::card(ui, |ui| {
				ui.label(
					RichText::new(crate::i18n::translate("agent-control-confirm-destination"))
						.size(12.0)
						.color(colors.muted),
				);
				ui.label(
					RichText::new(&prompt.destination_label)
						.size(14.0)
						.strong()
						.color(colors.text_strong),
				);
				ui.label(
					RichText::new(prompt.channel.to_string())
						.size(11.0)
						.monospace()
						.color(colors.muted),
				);
				if let Some(reply) = prompt.reply_to {
					ui.label(
						RichText::new(crate::i18n::translate_args(
							"agent-control-confirm-reply",
							&[("id", &reply.to_string())],
						))
						.size(12.0)
						.color(colors.muted),
					);
				}
			});
			if !prompt.can_send {
				design::notice(
					ui,
					design::Level::Error,
					"agent-control-confirm-unavailable",
				);
			}
			design::card(ui, |ui| {
				ui.add(
					egui::Label::new(RichText::new(&prompt.text).color(colors.text_strong))
						.wrap()
						.selectable(true),
				);
			});
		});
		body.footer(|ui| {
			if ui
				.add_enabled_ui(prompt.can_send, |ui| {
					dialog::action(ui, "agent-control-confirm-send", dialog::Action::Primary)
				})
				.inner
				.clicked()
			{
				decision = Some(AgentSendDecision::Confirm(prompt.id));
			}
			if dialog::action(ui, "agent-control-confirm-cancel", dialog::Action::Neutral).clicked()
			{
				decision = Some(AgentSendDecision::Cancel(prompt.id));
			}
		});
	});
	if modal.close && decision.is_none() {
		decision = Some(AgentSendDecision::Cancel(prompt.id));
	}
	decision
}

pub fn channel_label(state: &State, channel: &Channel) -> String {
	if channel.guild.is_none() {
		let names: Vec<&str> = channel
			.recipients
			.iter()
			.filter_map(|user| (!user.name.is_empty()).then_some(user.name.as_str()))
			.collect();
		if !names.is_empty() {
			return names.join(", ");
		}
		if !channel.name.is_empty() {
			return channel.name.clone();
		}
		return channel.id.to_string();
	}
	let guild_name = state
		.guilds
		.iter()
		.find(|guild| Some(guild.id) == channel.guild)
		.map_or("", |guild| guild.name.as_str());
	if guild_name.is_empty() {
		format!("#{}", channel.name)
	} else {
		format!("{guild_name} / #{}", channel.name)
	}
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn show_settings(
	ui: &mut egui::Ui,
	state: &State,
	language: Language,
	enabled: &mut bool,
	socket: &str,
	status: &str,
	preferences: &mut AgentControlPreferences,
	preferences_changed: &mut bool,
	filter: &mut String,
) {
	design::group(ui, &language.text("agent-control-group"), |ui| {
		design::switch(
			ui,
			"agent-control-enable-label",
			Some("agent-control-enable-description"),
			enabled,
		);
		design::notice(ui, design::Level::Warning, "agent-control-privacy-notice");
		design::card_divider(ui);
		let status_text = if !status.is_empty() {
			status.to_owned()
		} else if *enabled {
			language.text("agent-control-status-listening")
		} else {
			language.text("agent-control-status-off")
		};
		design::row(
			ui,
			&language.text("agent-control-socket-label"),
			Some(&status_text),
			|ui| {
				ui.horizontal(|ui| {
					ui.add(
						egui::Label::new(
							RichText::new(socket)
								.size(12.0)
								.monospace()
								.color(design::palette(ui).muted),
						)
						.truncate(),
					);
					if design::button(ui, "agent-control-copy-socket", design::ButtonKind::Outline)
						.clicked()
						&& !socket.is_empty()
					{
						ui.ctx().copy_text(socket.to_owned());
					}
				});
			},
		);
		design::card_divider(ui);
		if state.auth != AuthState::Authenticated {
			design::hint(ui, "agent-control-sign-in-hint");
			return;
		}
		ui.horizontal(|ui| {
			let heading = language.text_with_count(
				"agent-control-allowed-heading",
				Some(preferences.allowed_channels.len()),
				&[(
					"limit",
					&AgentControlPreferences::MAX_ALLOWED_CHANNELS.to_string(),
				)],
			);
			ui.label(design::medium(ui, &heading, 14.0).color(design::palette(ui).text_strong));
			ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
				if ui
					.add_enabled_ui(!preferences.allowed_channels.is_empty(), |ui| {
						design::button(
							ui,
							"agent-control-allowed-clear",
							design::ButtonKind::Outline,
						)
					})
					.inner
					.clicked()
					&& preferences.clear()
				{
					*preferences_changed = true;
				}
			});
		});
		design::input(
			ui,
			egui::TextEdit::singleline(filter)
				.hint_text(language.text("agent-control-allowed-filter"))
				.char_limit(128)
				.desired_width(f32::INFINITY),
		);
		let query = filter.trim().to_lowercase();
		let mut rows: Vec<(bool, String, Id)> = state
			.channels
			.iter()
			.filter(|channel| channel.supports_text() && state.can_view(channel.id))
			.map(|channel| {
				(
					channel.guild.is_none(),
					channel_label(state, channel),
					channel.id,
				)
			})
			.filter(|(_, label, id)| {
				query.is_empty()
					|| label.to_lowercase().contains(&query)
					|| id.to_string().contains(&query)
			})
			.collect();
		rows.sort_by(|a, b| {
			b.0.cmp(&a.0)
				.then_with(|| a.1.cmp(&b.1))
				.then_with(|| a.2.cmp(&b.2))
		});
		if rows.is_empty() {
			design::hint(ui, "agent-control-allowed-empty");
		} else {
			egui::ScrollArea::vertical()
				.id_salt("agent-control-allowed-channels")
				.max_height(220.0)
				.show(ui, |ui| {
					let at_limit = preferences.allowed_channels.len()
						>= AgentControlPreferences::MAX_ALLOWED_CHANNELS;
					for (_, label, id) in rows {
						let mut allowed = preferences.allows(id);
						let enable_toggle = allowed || !at_limit;
						if ui
							.add_enabled(
								enable_toggle,
								egui::Checkbox::new(&mut allowed, format!("{label} ({id})")),
							)
							.changed()
							&& preferences.set(id, allowed) == PreferenceEdit::Changed
						{
							*preferences_changed = true;
						}
					}
				});
		}
	});
}
