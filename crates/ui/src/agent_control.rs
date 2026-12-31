//! Settings page and non-blocking staged drafts for local agent control.
use crate::{design, dialog, i18n::Language, icons};
use client_core::{State, auth::AuthState};
use egui::RichText;
use model::{AgentControlPreferences, Channel, Id, PreferenceEdit};

pub const MAX_STAGED_DRAFTS: usize = 16;

pub enum AgentDraftKind {
	Send {
		text: String,
		reply_to: Option<Id>,
		mass_mention: bool,
	},
	Forward {
		source_channel: Id,
		source_label: String,
		message_id: Id,
		preview: Option<String>,
	},
	CreateThread {
		guild: Id,
		name: String,
		starter_message: Option<Id>,
		private: bool,
	},
}

pub struct AgentStagedDraft {
	pub id: u64,
	pub generation: u64,
	pub account: Id,
	pub channel: Id,
	pub destination_label: String,
	pub can_execute: bool,
	pub kind: AgentDraftKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentDraftAction {
	Send(u64),
	Dismiss(u64),
	OpenChannel(Id),
	JumpToMessage(Id),
}

fn draft_highlight(colors: &design::Palette, kind: &AgentDraftKind) -> (egui::Color32, f32, f32) {
	if matches!(
		kind,
		AgentDraftKind::Send {
			mass_mention: true,
			..
		}
	) {
		(colors.warning, 0.16, 0.25)
	} else {
		(colors.accent, 0.12, 0.22)
	}
}

fn draft_chrome(kind: &AgentDraftKind) -> (&'static str, icons::Icon, &'static str, &'static str) {
	match kind {
		AgentDraftKind::Send {
			reply_to: Some(_), ..
		} => (
			"agent-control-draft-reply-badge",
			icons::Icon::Send,
			"agent-control-confirm-send",
			"agent-control-confirm-unavailable",
		),
		AgentDraftKind::Send { reply_to: None, .. } => (
			"agent-control-draft-send-badge",
			icons::Icon::Send,
			"agent-control-confirm-send",
			"agent-control-confirm-unavailable",
		),
		AgentDraftKind::Forward { .. } => (
			"agent-control-draft-forward-badge",
			icons::Icon::ArrowRight,
			"agent-control-confirm-forward-action",
			"agent-control-confirm-forward-unavailable",
		),
		AgentDraftKind::CreateThread { .. } => (
			"agent-control-draft-thread-badge",
			icons::Icon::Thread,
			"agent-control-confirm-thread-create",
			"agent-control-confirm-thread-unavailable",
		),
	}
}

/// Renders the first staged agent draft targeting `channel` as a highlighted, editable box
/// sitting above the user's normal composer without taking focus or mutating `state.drafts`.
pub(crate) fn show_channel_drafts(
	ui: &mut egui::Ui,
	state: &State,
	channel: Id,
	drafts: &mut [AgentStagedDraft],
) -> Option<AgentDraftAction> {
	let total = drafts.iter().filter(|d| d.channel == channel).count();
	let draft = drafts.iter_mut().find(|d| d.channel == channel)?;
	let colors = design::palette(ui);
	let (highlight, body_mix, header_mix) = draft_highlight(&colors, &draft.kind);
	let (badge_key, icon, action_key, unavailable_key) = draft_chrome(&draft.kind);
	let mut action = None;
	let content_limit = state.content_limit() + model::message_options::PREFIX_ALLOWANCE;

	egui::Frame::new()
		.fill(design::mix(colors.raised, highlight, body_mix))
		.stroke(egui::Stroke::new(1.5, highlight))
		.corner_radius(8)
		.inner_margin(0)
		.show(ui, |ui| {
			ui.set_min_width(ui.available_width());
			egui::Frame::new()
				.fill(design::mix(colors.raised, highlight, header_mix))
				.corner_radius(egui::CornerRadius {
					nw: 7,
					ne: 7,
					sw: 0,
					se: 0,
				})
				.inner_margin(egui::Margin::symmetric(10, 5))
				.show(ui, |ui| {
					ui.set_min_width(ui.available_width());
					ui.horizontal(|ui| {
						ui.spacing_mut().item_spacing.x = 6.0;
						let (rect, _) =
							ui.allocate_exact_size(egui::vec2(14.0, 14.0), egui::Sense::hover());
						icons::paint(ui.painter(), icon, rect, highlight);
						ui.label(
							RichText::new(crate::i18n::translate(badge_key))
								.size(12.5)
								.strong()
								.color(colors.text_strong),
						);
						if total > 1 {
							ui.label(
								RichText::new(crate::i18n::translate_args(
									"agent-control-draft-queue",
									&[("index", "1"), ("total", &total.to_string())],
								))
								.size(11.0)
								.color(colors.muted),
							);
						}
						ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
							if icons::button(
								ui,
								icons::Icon::Close,
								20.0,
								&crate::i18n::translate("agent-control-draft-discard"),
							)
							.clicked()
							{
								action = Some(AgentDraftAction::Dismiss(draft.id));
							}
						});
					});
				});

			egui::Frame::new()
				.inner_margin(egui::Margin::symmetric(10, 8))
				.show(ui, |ui| {
					ui.set_min_width(ui.available_width());
					ui.spacing_mut().item_spacing.y = 6.0;
					match &mut draft.kind {
						AgentDraftKind::Send {
							text,
							reply_to,
							mass_mention,
						} => {
							if let Some(reply_id) = reply_to {
								ui.horizontal(|ui| {
									ui.label(
										RichText::new(crate::i18n::translate_args(
											"agent-control-confirm-reply",
											&[("id", &reply_id.to_string())],
										))
										.size(12.0)
										.color(colors.muted),
									);
									if ui
										.add_enabled(
											state.can_open_reply_target(*reply_id),
											egui::Button::new(
												RichText::new(crate::i18n::translate(
													"lib-ime-updates-text-view-original",
												))
												.size(12.0)
												.color(colors.link),
											)
											.frame(false),
										)
										.clicked()
									{
										action = Some(AgentDraftAction::JumpToMessage(*reply_id));
									}
								});
							}
							if *mass_mention {
								design::notice(
									ui,
									design::Level::Warning,
									"agent-control-confirm-mass-mention-warning",
								);
							}
							egui::Frame::new()
								.fill(design::mix(colors.chat, highlight, 0.08))
								.stroke(egui::Stroke::new(1.0, highlight.gamma_multiply(0.45)))
								.corner_radius(6)
								.inner_margin(egui::Margin::symmetric(8, 6))
								.show(ui, |ui| {
									ui.set_min_width(ui.available_width());
									egui::ScrollArea::vertical()
										.id_salt(("agent-staged-draft-scroll", draft.id))
										.max_height(132.0)
										.show(ui, |ui| {
											let response = ui.add(
												egui::TextEdit::multiline(text)
													.id_salt((
														"agent-staged-draft-editor",
														draft.id,
													))
													.frame(egui::Frame::NONE)
													.desired_rows(2)
													.desired_width(f32::INFINITY)
													.char_limit(content_limit)
													.text_color(colors.text_strong),
											);
											if response.changed() {
												*mass_mention = model::has_mass_mention(text);
											}
										});
								});
						}
						AgentDraftKind::Forward {
							source_channel,
							source_label,
							message_id,
							preview,
						} => {
							ui.horizontal(|ui| {
								ui.spacing_mut().item_spacing.x = 6.0;
								ui.label(
									RichText::new(crate::i18n::translate(
										"agent-control-confirm-forward-source",
									))
									.size(12.0)
									.color(colors.muted),
								);
								ui.label(
									RichText::new(source_label.as_str())
										.size(12.5)
										.strong()
										.color(colors.text_strong),
								);
								let can_open_source = state.channel(*source_channel).is_some()
									&& state.can_view(*source_channel);
								if ui
									.add_enabled(
										can_open_source,
										egui::Button::new(
											RichText::new(crate::i18n::translate(
												"agent-control-draft-open-source",
											))
											.size(12.0)
											.color(colors.link),
										)
										.frame(false),
									)
									.clicked()
								{
									action = Some(AgentDraftAction::OpenChannel(*source_channel));
								}
							});
							ui.label(
								RichText::new(crate::i18n::translate_args(
									"agent-control-confirm-forward-message",
									&[("id", &message_id.to_string())],
								))
								.size(12.0)
								.color(colors.muted),
							);
							if let Some(preview_text) = preview {
								egui::Frame::new()
									.fill(design::mix(colors.chat, highlight, 0.08))
									.stroke(egui::Stroke::new(1.0, highlight.gamma_multiply(0.45)))
									.corner_radius(6)
									.inner_margin(egui::Margin::symmetric(8, 6))
									.show(ui, |ui| {
										ui.set_min_width(ui.available_width());
										egui::ScrollArea::vertical()
											.id_salt(("agent-staged-forward-scroll", draft.id))
											.max_height(96.0)
											.show(ui, |ui| {
												ui.add(
													egui::Label::new(
														RichText::new(preview_text.as_str())
															.color(colors.text_strong),
													)
													.wrap()
													.selectable(true),
												);
											});
									});
							}
						}
						AgentDraftKind::CreateThread {
							name,
							starter_message,
							private,
							..
						} => {
							let visibility_key = if *private {
								"agent-control-confirm-thread-visibility-private"
							} else {
								"agent-control-confirm-thread-visibility-public"
							};
							ui.horizontal(|ui| {
								ui.label(
									RichText::new(crate::i18n::translate(visibility_key))
										.size(12.0)
										.color(colors.muted),
								);
								if let Some(msg_id) = starter_message {
									ui.label(
										RichText::new(crate::i18n::translate_args(
											"agent-control-confirm-thread-message",
											&[("id", &msg_id.to_string())],
										))
										.size(12.0)
										.color(colors.muted),
									);
									if ui
										.add_enabled(
											state.can_open_reply_target(*msg_id),
											egui::Button::new(
												RichText::new(crate::i18n::translate(
													"lib-ime-updates-text-view-original",
												))
												.size(12.0)
												.color(colors.link),
											)
											.frame(false),
										)
										.clicked()
									{
										action = Some(AgentDraftAction::JumpToMessage(*msg_id));
									}
								}
							});
							ui.label(
								RichText::new(crate::i18n::translate(
									"agent-control-confirm-thread-name",
								))
								.size(12.0)
								.color(colors.muted),
							);
							egui::Frame::new()
								.fill(design::mix(colors.chat, highlight, 0.08))
								.stroke(egui::Stroke::new(1.0, highlight.gamma_multiply(0.45)))
								.corner_radius(6)
								.inner_margin(egui::Margin::symmetric(8, 5))
								.show(ui, |ui| {
									ui.set_min_width(ui.available_width());
									ui.add(
										egui::TextEdit::singleline(name)
											.id_salt(("agent-staged-thread-name", draft.id))
											.frame(egui::Frame::NONE)
											.char_limit(100)
											.desired_width(f32::INFINITY)
											.text_color(colors.text_strong),
									);
								});
						}
					}
					if !draft.can_execute {
						design::notice(ui, design::Level::Error, unavailable_key);
					}
					ui.horizontal(|ui| {
						ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
							ui.spacing_mut().item_spacing.x = 6.0;
							if ui
								.add_enabled_ui(draft.can_execute, |ui| {
									dialog::action(ui, action_key, dialog::Action::Primary)
								})
								.inner
								.clicked()
							{
								action = Some(AgentDraftAction::Send(draft.id));
							}
							if dialog::action(
								ui,
								"agent-control-draft-discard",
								dialog::Action::Neutral,
							)
							.clicked()
							{
								action = Some(AgentDraftAction::Dismiss(draft.id));
							}
							ui.with_layout(
								egui::Layout::left_to_right(egui::Align::Center),
								|ui| {
									ui.add(
										egui::Label::new(
											RichText::new(crate::i18n::translate(
												"agent-control-draft-hint",
											))
											.size(11.0)
											.color(colors.muted),
										)
										.truncate(),
									);
								},
							);
						});
					});
				});
		});
	ui.add_space(6.0);
	action
}

/// Non-blocking banner shown when staged agent drafts exist in conversations not currently open.
pub(crate) fn show_other_channel_banner(
	ui: &mut egui::Ui,
	active_channels: &[Id],
	drafts: &[AgentStagedDraft],
) -> Option<AgentDraftAction> {
	let mut others = drafts
		.iter()
		.filter(|draft| !active_channels.contains(&draft.channel));
	let first = others.next()?;
	let more = others.count();
	let colors = design::palette(ui);
	let (highlight, _, _) = draft_highlight(&colors, &first.kind);
	let (_, icon, _, _) = draft_chrome(&first.kind);
	let mut action = None;

	egui::Frame::new()
		.outer_margin(egui::Margin::symmetric(12, 6))
		.fill(design::mix(colors.raised, highlight, 0.14))
		.stroke(egui::Stroke::new(1.0, highlight))
		.corner_radius(8)
		.inner_margin(egui::Margin::symmetric(12, 6))
		.show(ui, |ui| {
			ui.set_min_width(ui.available_width());
			ui.horizontal(|ui| {
				ui.spacing_mut().item_spacing.x = 8.0;
				let (rect, _) =
					ui.allocate_exact_size(egui::vec2(14.0, 14.0), egui::Sense::hover());
				icons::paint(ui.painter(), icon, rect, highlight);
				ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
					ui.spacing_mut().item_spacing.x = 6.0;
					if dialog::action(ui, "agent-control-draft-discard", dialog::Action::Neutral)
						.clicked()
					{
						action = Some(AgentDraftAction::Dismiss(first.id));
					}
					if dialog::action(ui, "agent-control-draft-open", dialog::Action::Primary)
						.clicked()
					{
						action = Some(AgentDraftAction::OpenChannel(first.channel));
					}
					ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
						let label = crate::i18n::translate_args(
							"agent-control-draft-banner",
							&[("channel", &first.destination_label)],
						);
						ui.add(
							egui::Label::new(
								RichText::new(label)
									.size(12.5)
									.strong()
									.color(colors.text_strong),
							)
							.truncate(),
						);
						if more > 0 {
							ui.label(
								RichText::new(crate::i18n::translate_args(
									"agent-control-draft-banner-more",
									&[("count", &more.to_string())],
								))
								.size(12.0)
								.color(colors.muted),
							);
						}
					});
				});
			});
		});
	action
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
	let parent_name = channel
		.is_thread()
		.then_some(channel.parent_id)
		.flatten()
		.and_then(|parent_id| state.channel(parent_id))
		.filter(|parent| parent.guild == channel.guild && !parent.name.is_empty())
		.map(|parent| parent.name.as_str());
	match (guild_name.is_empty(), parent_name) {
		(true, Some(parent)) => format!("#{parent} › {}", channel.name),
		(false, Some(parent)) => format!("{guild_name} / #{parent} › {}", channel.name),
		(true, None) => format!("#{}", channel.name),
		(false, None) => format!("{guild_name} / #{}", channel.name),
	}
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn show_settings(
	ui: &mut egui::Ui,
	state: &State,
	language: Language,
	enabled: &mut bool,
	auto_send: &mut bool,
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
		design::switch(
			ui,
			"agent-control-auto-send-label",
			Some("agent-control-auto-send-description"),
			auto_send,
		);
		if *auto_send {
			design::notice(
				ui,
				design::Level::Warning,
				"agent-control-auto-send-warning",
			);
		}
	});
	design::group(ui, &language.text("agent-control-allowed-group"), |ui| {
		if state.auth != AuthState::Authenticated {
			design::hint(ui, "agent-control-sign-in-hint");
			return;
		}
		let mut allow_all = preferences.allow_all;
		if design::switch(
			ui,
			"agent-control-allow-all-label",
			Some("agent-control-allow-all-description"),
			&mut allow_all,
		)
		.changed()
			&& preferences.set_allow_all(allow_all)
		{
			*preferences_changed = true;
		}
		if preferences.allow_all {
			design::notice(
				ui,
				design::Level::Warning,
				"agent-control-allow-all-warning",
			);
			return;
		}
		design::card_divider(ui);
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
		design::hint(ui, "agent-control-allowed-threads-hint");
		design::input(
			ui,
			egui::TextEdit::singleline(filter)
				.hint_text(language.text("agent-control-allowed-filter"))
				.char_limit(128)
				.desired_width(f32::INFINITY),
		);
		let query = filter.trim().to_lowercase();
		let eligible: Vec<&Channel> = state
			.channels
			.iter()
			.filter(|channel| {
				(channel.supports_text() || channel.is_forum_like()) && state.can_view(channel.id)
			})
			.collect();
		let viewable_parents: std::collections::BTreeSet<Id> = eligible
			.iter()
			.filter(|c| c.can_host_threads() && c.guild.is_some())
			.map(|c| c.id)
			.collect();
		let mut threads_by_parent: std::collections::BTreeMap<Id, Vec<&Channel>> =
			std::collections::BTreeMap::new();
		let mut top_level: Vec<(bool, String, &Channel)> = Vec::new();
		for &channel in &eligible {
			let same_guild_parent = channel
				.is_thread()
				.then_some(channel.parent_id)
				.flatten()
				.filter(|pid| {
					viewable_parents.contains(pid)
						&& state
							.channel(*pid)
							.is_some_and(|p| p.guild == channel.guild)
				});
			if let Some(parent_id) = same_guild_parent {
				threads_by_parent
					.entry(parent_id)
					.or_default()
					.push(channel);
			} else {
				top_level.push((
					channel.guild.is_none(),
					channel_label(state, channel),
					channel,
				));
			}
		}
		top_level.sort_by(|a, b| {
			b.0.cmp(&a.0)
				.then_with(|| a.1.cmp(&b.1))
				.then_with(|| a.2.id.cmp(&b.2.id))
		});
		for threads in threads_by_parent.values_mut() {
			threads.sort_by(|a, b| {
				a.name
					.to_lowercase()
					.cmp(&b.name.to_lowercase())
					.then_with(|| a.name.cmp(&b.name))
					.then_with(|| a.id.cmp(&b.id))
			});
		}

		struct Row {
			id: Id,
			display_name: String,
			indent: bool,
			can_host_threads: bool,
			inherited_parent: Option<Id>,
		}
		let mut rows: Vec<Row> = Vec::new();
		for (_, full_label, channel) in top_level {
			let id_str = channel.id.to_string();
			if query.is_empty()
				|| full_label.to_lowercase().contains(&query)
				|| id_str.contains(&query)
			{
				rows.push(Row {
					id: channel.id,
					display_name: full_label,
					indent: false,
					can_host_threads: channel.can_host_threads(),
					inherited_parent: None,
				});
			}
			if let Some(children) = threads_by_parent.get(&channel.id) {
				for &thread in children {
					let thread_full_label = channel_label(state, thread);
					let thread_id_str = thread.id.to_string();
					if query.is_empty() {
						let short = if thread.name.is_empty() {
							thread_id_str
						} else {
							thread.name.clone()
						};
						rows.push(Row {
							id: thread.id,
							display_name: format!("↳ {short}"),
							indent: true,
							can_host_threads: false,
							inherited_parent: Some(channel.id),
						});
					} else if thread_full_label.to_lowercase().contains(&query)
						|| thread_id_str.contains(&query)
					{
						rows.push(Row {
							id: thread.id,
							display_name: thread_full_label,
							indent: false,
							can_host_threads: false,
							inherited_parent: Some(channel.id),
						});
					}
				}
			}
		}
		if rows.is_empty() {
			design::hint(ui, "agent-control-allowed-empty");
		} else {
			egui::ScrollArea::vertical()
				.id_salt("agent-control-allowed-channels")
				.max_height(320.0)
				.show(ui, |ui| {
					for row in rows {
						let inherited = row
							.inherited_parent
							.is_some_and(|pid| preferences.allows_direct(pid));
						let id_text = row.id.to_string();
						if inherited {
							let mut checked = true;
							let text = language.text_with_args(
								"agent-control-allowed-via-channel",
								&[("name", &row.display_name), ("id", &id_text)],
							);
							ui.horizontal(|ui| {
								if row.indent {
									ui.add_space(20.0);
								}
								ui.add_enabled(false, egui::Checkbox::new(&mut checked, text));
							});
							continue;
						}
						let mut allowed = preferences.allows_direct(row.id);
						let direct_child_ids: Vec<Id> = if row.can_host_threads {
							let guild = state.channel(row.id).and_then(|c| c.guild);
							state
								.channels
								.iter()
								.filter(|t| {
									t.is_thread()
										&& t.parent_id == Some(row.id)
										&& t.guild == guild
										&& preferences.allows_direct(t.id)
								})
								.map(|t| t.id)
								.collect()
						} else {
							Vec::new()
						};
						let fits = preferences
							.allowed_channels
							.len()
							.saturating_sub(direct_child_ids.len())
							< AgentControlPreferences::MAX_ALLOWED_CHANNELS;
						let enable_toggle = allowed || fits;
						let changed = ui
							.horizontal(|ui| {
								if row.indent {
									ui.add_space(20.0);
								}
								ui.add_enabled(
									enable_toggle,
									egui::Checkbox::new(
										&mut allowed,
										format!("{} ({id_text})", row.display_name),
									),
								)
								.changed()
							})
							.inner;
						if changed {
							if allowed {
								if fits {
									let mut edited = false;
									for child_id in direct_child_ids {
										edited |= preferences.forget(child_id);
									}
									if preferences.set(row.id, true) == PreferenceEdit::Changed
										|| edited
									{
										*preferences_changed = true;
									}
								}
							} else if preferences.set(row.id, false) == PreferenceEdit::Changed {
								*preferences_changed = true;
							}
						}
					}
				});
		}
	});
}
