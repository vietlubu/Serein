use crate::{
	avatars::Avatars,
	composer_text, design, dialog,
	markdown::{FormatCache, Formatted},
	member_search, mentions, switcher,
};
use client_core::{Command, State};
use model::{Delivery, Id};

/// Destinations listed at once, like the official client; searching finds the rest.
const DESTINATIONS: usize = 16;

/// Prefer literal matches, then names with different separators or skipped characters.
fn destinations(state: &State, query: &str) -> Vec<Id> {
	let query = switcher::bounded(query).to_lowercase();
	let words: Vec<_> = query.split_whitespace().collect();
	let compact: String = query.chars().filter(|c| c.is_alphanumeric()).collect();
	let allow_subsequence = compact.chars().count() >= 3;
	let mut label = String::new();
	let mut matched = vec![false; words.len()];
	let mut found: Vec<_> = state
		.channels
		.iter()
		.filter_map(|channel| {
			if state.is_unjoined_private_thread(channel) {
				return None;
			}
			let rank = if words.is_empty()
				|| switcher::channel_matches(state, channel, &words, &mut label, &mut matched)
			{
				3
			} else if channel.guild.is_some() && !compact.is_empty() {
				label.clear();
				label.extend(
					channel
						.name
						.chars()
						.take(128)
						.flat_map(char::to_lowercase)
						.filter(|c| c.is_alphanumeric()),
				);
				if label.contains(&compact) {
					2
				} else {
					let mut characters = label.chars();
					(allow_subsequence && compact.chars().all(|c| characters.any(|next| next == c)))
						.then_some(1)?
				}
			} else {
				return None;
			};
			state.can_compose(channel.id).then_some((channel, rank))
		})
		.collect();
	switcher::recent_first(&mut found, DESTINATIONS, |(channel, rank)| {
		(*rank, switcher::activity(channel))
	});
	found.into_iter().map(|(channel, _)| channel.id).collect()
}

#[derive(Default)]
pub(super) struct ForwardDialog {
	source: Option<(u64, Id, Id)>,
	query: String,
	note: String,
	mentions: mentions::Menu,
	formats: FormatCache,
	layout: composer_text::Layout,
	lookup: member_search::Search,
	composing: bool,
	targets: Vec<Id>,
	/// Results for `searched`, rebuilt when the query changes and at most once a second otherwise.
	results: Vec<Id>,
	searched: Option<(String, f64)>,
	/// At most ten nonce strings: one forward and optional note per destination.
	sent: Vec<(Id, String)>,
	focus: bool,
	error: Option<&'static str>,
}
impl ForwardDialog {
	pub fn open(&mut self, state: &State, message: Id) {
		if state.can_forward(message)
			&& let Some(channel) = state.message(message).map(|m| m.channel)
		{
			*self = Self {
				source: Some((state.generation, channel, message)),
				focus: true,
				..Self::default()
			};
		}
	}
	pub fn show(
		&mut self,
		ctx: &egui::Context,
		state: &mut State,
		avatars: &mut Avatars,
		commands: &mut Vec<Command>,
	) {
		let Some((generation, channel, message)) = self.source else {
			state.set_forward_mention_target(Id(0), None);
			return;
		};
		if generation != state.generation
			|| !state.showing(channel)
			|| !state.can_read_history(channel)
		{
			state.set_forward_mention_target(message, None);
			*self = Self::default();
			return;
		}
		let mut submit = false;
		let mut close = false;
		let submitted = !self.sent.is_empty();
		let response = dialog::Dialog::new(
			"forward-message",
			crate::i18n::translate("forwarding-show-forward-to"),
		)
		.subtitle(crate::i18n::translate(
			"forwarding-show-select-where-you-want-to-share-this-message",
		))
		.width(480.0)
		.show(ctx, |d| {
			d.content(|ui| {
				let input = design::input(
					ui,
					egui::TextEdit::singleline(&mut self.query)
						.hint_text(crate::i18n::translate("forwarding-show-search"))
						.char_limit(256)
						.desired_width(f32::INFINITY),
				);
				if std::mem::take(&mut self.focus) {
					input.request_focus();
				}
				design::hint(
					ui,
					&format!(
						"{} / 5 {}",
						self.targets.len(),
						crate::i18n::translate("forwarding-show-destinations-selected")
					),
				);
				ui.add_space(8.0);
			});
			d.content(|ui| {
				egui::ScrollArea::vertical()
					.max_height((ctx.content_rect().height() - 340.0).clamp(80.0, 280.0))
					.auto_shrink([false, true])
					.show(ui, |ui| {
						let colors = design::palette(ui);
						let now = ui.input(|input| input.time);
						if self.searched.as_ref().is_none_or(|(query, at)| {
							*query != self.query || !(0.0..1.0).contains(&(now - at))
						}) {
							self.results = destinations(state, &self.query);
							self.searched = Some((self.query.clone(), now));
						}
						// Chosen destinations stay listed so they can be removed after searching.
						let rows = self
							.targets
							.iter()
							.filter(|id| !self.results.contains(id))
							.chain(&self.results)
							.copied()
							.collect::<Vec<_>>();
						let mut found = false;
						for target in rows.into_iter().filter_map(|id| state.channel(id)) {
							let guild = target.guild.and_then(|id| state.guild(id));
							let mut context = guild.map_or_else(
								|| crate::i18n::translate("forwarding-show-direct-messages"),
								|g| g.name.clone(),
							);
							if matches!(target.kind, 10..=12)
								&& let Some(parent) =
									target.parent_id.and_then(|id| state.channel(id))
							{
								context = format!("#{} · {context}", parent.name);
							}
							found = true;
							let selected = self.targets.contains(&target.id);
							let enabled = !submitted
								&& (selected || self.targets.len() < 5)
								&& state.can_compose(target.id);
							let response = ui
								.push_id(target.id.0, |ui| {
									ui.add_enabled_ui(enabled, |ui| {
										design::selection_row(
											ui,
											selected,
											&target.name,
											&context,
											|ui, rect| {
												if let Some(guild) = guild {
													avatars.paint_guild(
														ui, guild, rect, state.demo, 8,
													);
													let badge = egui::Rect::from_center_size(
														rect.right_bottom() - egui::vec2(2.0, 2.0),
														egui::Vec2::splat(16.0),
													);
													ui.painter().circle_filled(
														badge.center(),
														9.0,
														colors.raised,
													);
													crate::icons::paint(
														ui.painter(),
														crate::channel_pill::icon(
															target,
															&state.channels,
														),
														badge.shrink(2.0),
														colors.muted,
													);
												} else if let Some(user) = target
													.recipients
													.first()
													.filter(|_| target.kind == 1)
												{
													avatars.paint_user(
														ui, user, 32.0, rect, state.demo,
													);
												} else {
													design::paint_avatar(
														ui,
														&target.name,
														32.0,
														rect,
													);
												}
											},
										)
									})
									.inner
								})
								.inner;
							if response.clicked() {
								if selected {
									self.targets.retain(|id| *id != target.id);
								} else {
									self.targets.push(target.id);
								}
							}
						}
						if !found {
							ui.label(crate::i18n::translate(
								"forwarding-show-no-matching-destinations",
							));
						}
					});
			});
			d.content(|ui| {
				crate::design::card_divider(ui);
				ui.add_space(2.0);
				if let Some(source) = state.message(message) {
					show_preview(ui, state, &mut self.formats, source);
				} else {
					ui.label(crate::i18n::translate(
						"forwarding-show-source-message-is-no-longer-available",
					));
				}
				ui.add_space(8.0);
				self.note_input(ui, state, avatars, commands, !submitted);
				if let Some(error) = self.error {
					design::notice(ui, design::Level::Error, error);
				}
				if submitted {
					for target in &self.targets {
						let pending: Vec<_> = self
							.sent
							.iter()
							.filter(|(id, _)| id == target)
							.filter_map(|(_, nonce)| {
								state.pending.iter().find(|p| &p.nonce == nonce)
							})
							.collect();
						let status = crate::i18n::translate_if_key(
							if pending.iter().any(|p| p.delivery == Delivery::Ambiguous) {
								"forwarding-show-outcome-unknown-check-the-destination-before-resending"
							} else if pending.iter().any(|p| p.delivery == Delivery::Rejected) {
								"forwarding-show-a-message-failed-check-the-destination"
							} else if pending.is_empty() {
								"forwarding-show-sent"
							} else {
								"forwarding-show-sending"
							},
						);
						let conversation = state.channel(*target).map_or_else(
							|| crate::i18n::translate("forwarding-show-conversation"),
							|c| c.name.clone(),
						);
						ui.label(format!("{conversation}: {status}"));
					}
				}
			});
			d.footer(|ui| {
				if !submitted {
					submit = ui
						.add_enabled_ui(
							!self.targets.is_empty() && state.can_forward(message),
							|ui| {
								dialog::action(ui, "forwarding-show-send", dialog::Action::Primary)
							},
						)
						.inner
						.clicked();
				}
				close = dialog::action(
					ui,
					if submitted {
						"forwarding-show-done"
					} else {
						"forwarding-show-cancel"
					},
					dialog::Action::Neutral,
				)
				.clicked();
			});
		});
		if submit {
			let outgoing = state.prepare_forward(message, &self.targets, &self.note);
			self.error = outgoing.is_empty().then_some(state.status);
			for command in &outgoing {
				if let Command::Forward { channel, nonce, .. }
				| Command::Send { channel, nonce, .. } = command
				{
					self.sent.push((*channel, nonce.clone()));
				}
			}
			commands.extend(outgoing);
		}
		if close || response.close {
			state.set_forward_mention_target(message, None);
			*self = Self::default();
		}
	}

	fn note_input(
		&mut self,
		ui: &mut egui::Ui,
		state: &mut State,
		avatars: &mut Avatars,
		commands: &mut Vec<Command>,
		enabled: bool,
	) {
		// Mentions belong to the destination, even while the source channel stays selected.
		let Some(channel) = self
			.targets
			.first()
			.copied()
			.or(self.source.map(|(_, channel, _)| channel))
		else {
			return;
		};
		if let Some((_, _, message)) = self.source {
			state.set_forward_mention_target(message, enabled.then_some(channel));
		}
		let ctx = ui.ctx().clone();
		let id = ui.make_persistent_id("forward-note");
		let focused = ctx.memory(|m| m.has_focus(id));
		let mut ime = self.composing;
		ctx.input(|input| {
			for event in &input.events {
				if let egui::Event::Ime(event) = event {
					self.composing = focused
						&& matches!(event, egui::ImeEvent::Preedit { text, .. } if !text.is_empty());
					ime |= self.composing
						|| focused
							&& matches!(event, egui::ImeEvent::Commit(text) if !text.is_empty());
				}
			}
		});
		let interactive = enabled && !ime;
		let pointer = interactive && self.mentions.pointer_interacting(&ctx, channel);
		if pointer {
			ctx.memory_mut(|m| m.request_focus(id));
		}
		let focused = interactive && ctx.memory(|m| m.has_focus(id));
		let users = mentions::known_users(state, channel);
		let cursor = |editor: &egui::text_edit::TextEditState| {
			editor
				.cursor
				.char_range()
				.filter(|r| r.is_empty())
				.map(|r| r.primary.index.0)
		};
		let previous = egui::TextEdit::load_state(&ctx, id)
			.as_ref()
			.and_then(cursor);
		self.mentions.refresh(
			state,
			channel,
			&self.note,
			previous.filter(|_| focused),
			&users,
		);
		crate::emoji_picker::set_content_limit(state.content_limit());
		if focused && let Some(pick) = self.mentions.keys(&ctx) {
			self.accept_note(&ctx, id, pick, state.content_limit());
		}
		let char_limit = state.content_limit() + model::message_options::PREFIX_ALLOWANCE;
		let colors = design::palette(ui);
		let frame = egui::Frame::new()
			.fill(colors.base)
			.corner_radius(8)
			.inner_margin(egui::Margin::symmetric(12, 9))
			.show(ui, |ui| {
				self.layout.edit(
					ui,
					&mut self.note,
					composer_text::Editor {
						id,
						scroll_id: id.with("scroll"),
						hint: &crate::i18n::translate("forwarding-show-add-an-optional-message"),
						char_limit,
						interactive: enabled,
						escape: false,
						ime,
					},
					mentions::MentionSource { state, channel },
					&users,
					avatars,
					None,
				)
			});
		let (output, _) = frame.inner;
		let stroke = if output.response.has_focus() {
			egui::Stroke::new(2.0, colors.accent)
		} else {
			egui::Stroke::new(1.0, colors.border)
		};
		ui.painter()
			.rect_stroke(frame.response.rect, 8, stroke, egui::StrokeKind::Inside);

		self.mentions.refresh(
			state,
			channel,
			&self.note,
			cursor(&output.state)
				.or(previous.filter(|_| pointer))
				.filter(|_| interactive && (output.response.has_focus() || pointer)),
			&users,
		);
		if interactive && self.mentions.claims_tab() {
			ctx.memory_mut(|m| {
				m.set_focus_lock_filter(
					id,
					egui::EventFilter {
						tab: true,
						horizontal_arrows: true,
						vertical_arrows: true,
						..Default::default()
					},
				)
			});
		}
		if let Some(pick) = self
			.mentions
			.show(ui, output.response.rect, avatars, state.demo)
		{
			self.accept_note(&ctx, id, pick, state.content_limit());
		}
		self.lookup.text = self.mentions.member_query().to_owned();
		self.lookup.sync(&ctx, state, channel, 0, commands);
	}

	fn accept_note(
		&mut self,
		ctx: &egui::Context,
		id: egui::Id,
		pick: mentions::Pick,
		limit: usize,
	) {
		if let Some(cursor) = mentions::insert(&mut self.note, pick, false, limit) {
			let mut editor = egui::TextEdit::load_state(ctx, id).unwrap_or_default();
			editor
				.cursor
				.set_char_range(Some(egui::text::CCursorRange::one(
					egui::text::CCursor::new(cursor),
				)));
			editor.checkpoint_undo(&self.note);
			editor.store(ctx, id);
			ctx.memory_mut(|m| m.request_focus(id));
			ctx.request_repaint();
		}
	}
}

fn show_preview(
	ui: &mut egui::Ui,
	state: &State,
	formats: &mut FormatCache,
	source: &model::Message,
) {
	if crate::embeds::has_spoilers(source) {
		ui.label(crate::i18n::translate("composer-format-spoiler"));
		return;
	}
	let mut preview = egui::text::LayoutJob::default();
	let channel = source.channel;
	let emojis = formats
		.get(source.id, &source.content)
		.append_inline_preview(
			&mut preview,
			ui,
			&source.mentions,
			Some(&mentions::MentionSource { state, channel }),
			mentions::known_roles(state, channel),
			&state.channels,
		);
	if preview.text.trim().is_empty() && emojis.is_empty() {
		ui.label(crate::i18n::translate(
			"forwarding-show-attachment-or-embedded-content",
		));
		return;
	}
	let accessible = Formatted::inline_preview_text(&preview, &emojis);
	let (pos, galley, response) = egui::Label::new(preview).wrap().layout_in_ui(ui);
	response
		.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, ui.is_enabled(), &accessible));
	ui.painter()
		.galley(pos, galley.clone(), design::palette(ui).muted);
	Formatted::paint_inline_preview_emojis(ui, pos, &galley, &emojis);
}

/// Discord's source line under a forward: the server (or direct message) it came from and when
/// it was first sent. Only a joined server or a loaded conversation is named, and only then does
/// the line open that message; returns its link when clicked. The link is kept out of the
/// text-selection `surface` so a click opens it instead of starting a selection.
pub(super) fn origin(
	ui: &mut egui::Ui,
	state: &State,
	key: Id,
	origin: &model::ForwardOrigin,
	images: &mut Avatars,
	demo: bool,
	surface: &mut crate::select::Surface,
) -> Option<String> {
	let colors = design::palette(ui);
	let place = match origin.guild {
		Some(guild) => state
			.guild(guild)
			.map(|guild| (Some(guild), None, guild.name.as_str())),
		None => state
			.channel(origin.channel)
			.filter(|channel| channel.guild.is_none() && matches!(channel.kind, 1 | 3))
			.map(|channel| {
				let icon = crate::channel_pill::icon(channel, &state.channels);
				(None, Some(icon), state.conversation_name(channel))
			}),
	};
	// Fixture IDs do not encode a real creation timestamp.
	let time = (origin.message.0 >= 1 << 22)
		.then(|| {
			time::OffsetDateTime::from_unix_timestamp(
				model::threads::snowflake_ms(origin.message) / 1000,
			)
			.ok()
		})
		.flatten()
		.map(crate::local_time::calendar);
	if place.is_none() && time.is_none() {
		return None;
	}
	let id = ui.scope_id().with(("forward-origin", key));
	let hovered = place.is_some()
		&& ui
			.ctx()
			.read_response(id)
			.is_some_and(|response| response.hovered());
	let color = if hovered { colors.text } else { colors.muted };
	let text = |text: &str| {
		egui::Label::new(egui::RichText::new(text).size(13.0).color(color)).selectable(false)
	};
	let row = ui.horizontal(|ui| {
		let gap = 4.0;
		ui.spacing_mut().item_spacing.x = gap;
		if let Some((guild, icon, name)) = place {
			let (rect, _) = ui.allocate_exact_size(egui::Vec2::splat(16.0), egui::Sense::hover());
			match (guild, icon) {
				(Some(guild), _) => images.paint_guild(ui, guild, rect, demo, 4),
				(None, Some(icon)) => crate::icons::paint(ui.painter(), icon, rect, color),
				(None, None) => {}
			}
			// A long name truncates before the time and chevron, never pushing them out.
			let font = egui::FontId::proportional(13.0);
			let width = |text: &str| {
				ui.painter()
					.layout_no_wrap(text.to_owned(), font.clone(), color)
					.size()
					.x
			};
			let trailing = time
				.as_deref()
				.map_or(0.0, |time| width("•") + width(time) + 2.0 * gap)
				+ 12.0
				+ gap;
			ui.scope(|ui| {
				ui.set_max_width((ui.available_width() - trailing).max(0.0));
				ui.add(text(name).truncate());
			});
			if time.is_some() {
				ui.add(text("•"));
			}
		}
		if let Some(time) = &time {
			ui.add(text(time));
		}
		if place.is_some() {
			let (rect, _) = ui.allocate_exact_size(egui::Vec2::splat(12.0), egui::Sense::hover());
			crate::icons::paint(ui.painter(), crate::icons::Icon::ChevronRight, rect, color);
		}
	});
	let (_, _, name) = place?;
	let response = ui.interact(row.response.rect, id, egui::Sense::click());
	surface.keep(&response);
	let label = time.map_or_else(|| name.to_owned(), |time| format!("{name} • {time}"));
	response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Link, ui.is_enabled(), &label));
	let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
	response.clicked().then(|| {
		let scope = origin
			.guild
			.map_or_else(|| "@me".into(), |guild| guild.to_string());
		format!(
			"https://discord.com/channels/{scope}/{}/{}",
			origin.channel, origin.message
		)
	})
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn forward_search_finds_channel_and_thread_from_the_same_abbreviation() {
		let mut state = test_support::demo_state();
		let mut unjoined_private = state.channel(Id(28)).unwrap().clone();
		unjoined_private.id = Id(89);
		unjoined_private.kind = 12;
		unjoined_private.name = "B2B - Unjoined Private".into();
		let mut joined_private = unjoined_private.clone();
		joined_private.id = Id(90);
		joined_private.name = "B2B - Joined Private".into();
		state.channels.extend([unjoined_private, joined_private]);
		state.invalidate_navigation();
		for id in [Id(28), Id(90)] {
			state.thread_info.insert(
				id,
				model::threads::Info {
					member: Some(model::threads::Member {
						joined: 1,
						muted: false,
						mute_end: None,
					}),
					..Default::default()
				},
			);
		}
		for channel in &mut state.channels {
			channel.name = match channel.id {
				Id(20) => "oneplat-b2b-notification".into(),
				Id(26) => "b2b-in".into(), // A forum itself cannot receive a forward.
				Id(28) => "B2B - Internal".into(),
				_ => continue,
			};
		}
		let matches = destinations(&state, "b2b-in");
		assert_eq!(matches, vec![Id(28), Id(90), Id(20)]);
		assert_eq!(destinations(&state, "b2b-notification"), vec![Id(20)]);
	}

	#[test]
	fn forward_preview_paints_mention_names_from_the_source_message() {
		let state = test_support::demo_state();
		let mut source = state.timeline.iter().next().unwrap().clone();
		let mut user = source.author.clone();
		user.id = Id(88001);
		user.name = "Synthetic recipient".into();
		source.content = format!("<@{}> Hello", user.id);
		source.mentions = vec![user];
		let ctx = egui::Context::default();
		let output = ctx.run_ui(egui::RawInput::default(), |ui| {
			show_preview(ui, &state, &mut FormatCache::default(), &source);
		});
		assert!(output.shapes.iter().any(|shape| matches!(
			&shape.shape,
			egui::Shape::Text(text) if text.galley.text() == "@Synthetic recipient Hello"
		)));
		output.drop_without_applying_deltas();
	}

	#[test]
	fn forward_note_completes_mentions_in_the_destination_with_keys_and_pointer() {
		for key in [Some(egui::Key::Enter), Some(egui::Key::Tab), None] {
			let ctx = egui::Context::default();
			crate::design::apply(&ctx);
			let mut state = test_support::demo_state();
			let source = state.selected.unwrap();
			let mut target = state.channel(source).unwrap().clone();
			target.id = Id(88001);
			target.guild = None;
			target.kind = 1;
			let mut user = state.user.as_ref().unwrap().clone();
			user.id = Id(88002);
			user.name = "Destination member".into();
			target.recipients = vec![user.clone()];
			state.channels.push(target.clone());
			state.invalidate_navigation();
			let mut dialog = ForwardDialog {
				targets: vec![target.id],
				note: "Hello @Destination".into(),
				..Default::default()
			};
			let mut avatars = Avatars::default();
			let mut initialized = false;
			let mut frame = |dialog: &mut ForwardDialog, events| {
				ctx.run_ui(
					egui::RawInput {
						screen_rect: Some(egui::Rect::from_min_size(
							egui::Pos2::ZERO,
							egui::vec2(900.0, 700.0),
						)),
						events,
						..Default::default()
					},
					|_| {
						egui::Modal::new(egui::Id::unique("forward-test")).show(&ctx, |ui| {
							ui.set_width(480.0);
							ui.add_space(400.0);
							let id = ui.make_persistent_id("forward-note");
							if !initialized && !ui.is_sizing_pass() {
								initialized = true;
								ctx.memory_mut(|m| m.request_focus(id));
								let mut editor =
									egui::TextEdit::load_state(&ctx, id).unwrap_or_default();
								editor
									.cursor
									.set_char_range(Some(egui::text::CCursorRange::one(
										egui::text::CCursor::end_of_str(&dialog.note),
									)));
								editor.store(&ctx, id);
							}
							let mut commands = Vec::new();
							dialog.note_input(ui, &mut state, &mut avatars, &mut commands, true);
							assert!(!commands.iter().any(|c| matches!(
								c,
								Command::Send { .. } | Command::Forward { .. }
							)));
						});
					},
				)
				.drop_without_applying_deltas();
			};
			for _ in 0..3 {
				frame(&mut dialog, vec![]);
			}
			if let Some(key) = key {
				frame(
					&mut dialog,
					vec![egui::Event::Key {
						key,
						physical_key: None,
						pressed: true,
						repeat: false,
						modifiers: egui::Modifiers::NONE,
					}],
				);
			} else {
				let area = ctx
					.memory(|m| {
						m.area_rect(egui::Id::unique(("composer-autocomplete", Some(target.id))))
					})
					.unwrap();
				let pos = egui::pos2(area.center().x, area.top() + 53.0);
				frame(&mut dialog, vec![egui::Event::PointerMoved(pos)]);
				for pressed in [true, false] {
					frame(
						&mut dialog,
						vec![egui::Event::PointerButton {
							pos,
							button: egui::PointerButton::Primary,
							pressed,
							modifiers: egui::Modifiers::NONE,
						}],
					);
				}
			}
			assert_eq!(
				dialog.note,
				format!("Hello <@{}> ", user.id),
				"completion using {key:?}"
			);
			assert_eq!(state.selected, Some(source));
		}
	}
}

#[cfg(test)]
mod member_search_tests {
	use super::*;

	#[test]
	fn forward_member_lookup_is_scoped_and_rejects_results_after_closing() {
		let mut state = test_support::demo_state();
		state.auth = client_core::auth::AuthState::Authenticated;
		state.gateway_connected = true;
		let source = state.selected.unwrap();
		let message = state
			.timeline
			.iter()
			.find(|m| m.channel == source && m.kind == 0)
			.unwrap()
			.id;
		let mut target = state.channel(source).unwrap().clone();
		target.id = Id(88010);
		let mut permissions = state.permissions.channels.get(&source).unwrap().clone();
		permissions.id = target.id;
		state.permissions.channels.insert(target.id, permissions);
		assert!(state.can_forward(message));

		state.channels.push(target.clone());
		state.invalidate_navigation();
		assert!(state.search_members(target.id, "Remote", 0).is_none());
		state.set_forward_mention_target(message, Some(target.id));
		let Some(Command::MemberSearch(request)) = state.search_members(target.id, "Remote", 0)
		else {
			panic!("a forward destination must support remote member lookup");
		};
		state.apply(client_core::Envelope {
			generation: state.generation,
			event: client_core::Event::MemberSearch {
				request: request.clone(),
				result: Ok(vec![]),
			},
		});
		assert!(state.member_search[0].finished);
		state.set_forward_mention_target(message, None);
		state.apply(client_core::Envelope {
			generation: state.generation,
			event: client_core::Event::MemberSearch {
				request: request.clone(),
				result: Ok(vec![]),
			},
		});
		assert!(!state.member_search[0].finished);
		assert!(state.search_members(target.id, "Remote", 0).is_none());
		assert!(state.member_search[0].request.is_none());
		assert_eq!(state.selected, Some(source));
		assert_eq!(request.channel, target.id);
	}
}
