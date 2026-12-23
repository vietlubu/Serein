//! Bounded per-channel thread drafts in the right-hand pane.
use crate::{
	AttachmentScope, MessagingUi, composer_text, design, formatting, i18n::translate, icons,
	markdown, mentions, timestamp_picker,
};
use client_core::{Command, State, channel_actions::Action};
use model::Id;
use std::borrow::Cow;

struct Request {
	channel: Id,
	/// The message the thread hangs off, when it was started from one.
	message: Option<Id>,
	name: String,
	/// Starts a private thread (type 12); only offered when not starting from a message.
	private: bool,
	/// Optional opening message sent into the new thread once it opens.
	content: String,
	revealed: u32,
	submitted: Option<(u64, bool)>,
	open: bool,
	/// Moves keyboard focus to the opening-message composer on the next frame.
	focus: bool,
}

impl Request {
	fn name_for_submit(&self, ui: &egui::Ui, state: &State) -> Cow<'_, str> {
		let name = self.name.trim();
		if name.is_empty() && !self.content.trim().is_empty() {
			resolved_name(ui, state, self.channel, &self.content, &[]).into()
		} else {
			name.into()
		}
	}

	fn valid_with_name(&self, name: &str, limit: usize, files: bool) -> bool {
		client_core::channel_actions::valid_name(name)
			&& ((self.content.trim().is_empty() && !files)
				|| model::message_options::valid(&self.content, limit, files))
	}
}

fn first_line(text: &str) -> &str {
	text.lines()
		.map(str::trim)
		.find(|line| !line.is_empty())
		.unwrap_or_default()
}

/// First line of the starter message, collapsed whitespace, cut at a word boundary near 60 chars.
fn suggested_name(text: &str) -> String {
	let line = first_line(text);
	let mut out = String::new();
	for word in line.split_whitespace() {
		let next = out.chars().count() + word.chars().count() + usize::from(!out.is_empty());
		if next > 60 {
			break;
		}
		if !out.is_empty() {
			out.push(' ');
		}
		out.push_str(word);
	}
	if out.is_empty() {
		line.chars().take(60).collect()
	} else {
		out
	}
}

/// A title is plain text, so use the same resolved labels as inline message previews.
pub(crate) fn starter_name(ui: &egui::Ui, state: &State, message: &model::Message) -> String {
	let text = crate::i18n::message_text(message);
	resolved_name(ui, state, message.channel, &text, &message.mentions)
}

fn resolved_name(
	ui: &egui::Ui,
	state: &State,
	channel: Id,
	text: &str,
	users: &[model::User],
) -> String {
	let line = first_line(text);
	let formatted = markdown::Formatted::parse(line);
	// Thread names are visible without opening the starter's spoilers.
	if formatted.has_spoiler_text() {
		return String::new();
	}
	let source = mentions::MentionSource { state, channel };
	let mut job = egui::text::LayoutJob::default();
	let emojis = formatted.append_inline_preview(
		&mut job,
		ui,
		users,
		Some(&source),
		mentions::known_roles(state, channel),
		&state.channels,
	);
	let preview = markdown::Formatted::inline_preview_text(&job, &emojis);
	suggested_name(if preview.trim().is_empty() {
		line
	} else {
		&preview
	})
}

#[derive(Default)]
pub(crate) struct ThreadCreateUi {
	requests: Vec<Request>,
	generation: u64,
	shown: Option<Id>,
	composer: Composer,
	formats: markdown::FormatCache,
}

impl ThreadCreateUi {
	fn sync(&mut self, state: &State) {
		if self.generation != state.generation {
			*self = Self {
				generation: state.generation,
				..Self::default()
			};
		}
		self.requests.retain(|r| {
			r.submitted.is_some()
				|| (state.can_create_thread(r.channel)
					&& (r.message.is_none() || state.selected == Some(r.channel)))
		});
	}

	pub fn open(&mut self, state: &State, channel: Id, message: Option<Id>, name: String) {
		self.sync(state);
		if self
			.requests
			.iter()
			.any(|r| r.channel == channel && r.submitted.is_some())
		{
			return;
		}
		for draft in self.requests.iter_mut().filter(|r| r.channel == channel) {
			draft.open = false;
		}
		let existing = self
			.requests
			.iter()
			.position(|r| r.channel == channel && r.message == message);
		let mut request = existing
			.map(|index| self.requests.remove(index))
			.filter(|_| message.is_none())
			.unwrap_or_else(|| Request {
				channel,
				message,
				name: name.chars().take(100).collect(),
				private: false,
				content: String::new(),
				revealed: 0,
				submitted: None,
				open: true,
				focus: true,
			});
		request.open = true;
		request.focus = true;
		if self.requests.len() >= 32
			&& let Some(index) = self.requests.iter().position(|r| r.submitted.is_none())
		{
			self.requests.remove(index);
		}
		self.requests.push(request);
		self.composer = Composer::default();
		self.formats = markdown::FormatCache::default();
	}

	pub fn hide(&mut self) {
		self.shown = None;
	}

	pub fn is_open(&self, state: &State) -> bool {
		self.generation == state.generation
			&& self
				.requests
				.iter()
				.any(|r| r.open && Some(r.channel) == state.selected)
	}

	pub fn draft(&self, state: &State, channel: Id) -> Option<&str> {
		(self.generation == state.generation).then_some(())?;
		self.requests
			.iter()
			.find(|r| r.channel == channel && r.message.is_none())
			.map(|r| r.content.as_str())
	}

	pub fn is_new_draft_open(&self, state: &State, channel: Id) -> bool {
		self.generation == state.generation
			&& self
				.requests
				.iter()
				.any(|r| r.channel == channel && r.message.is_none() && r.open)
	}

	pub fn can_stage(&self, state: &State, channel: Id) -> bool {
		self.generation == state.generation
			&& self.requests.iter().any(|r| {
				r.channel == channel && r.message.is_none() && r.open && r.submitted.is_none()
			})
	}

	pub fn input_id(channel: Id) -> egui::Id {
		egui::Id::unique(("thread-create-input", channel))
	}

	pub fn poll(&mut self, state: &mut State) -> Option<crate::ThreadOpening> {
		self.sync(state);
		let index = self.requests.iter().position(|r| r.submitted.is_some())?;
		let draft = &mut self.requests[index];
		let (request, has_files) = draft.submitted?;
		if let Some(thread) = state.take_created_thread(draft.channel, request) {
			let draft = self.requests.remove(index);
			return Some(crate::ThreadOpening {
				parent: draft.channel,
				thread,
				content: draft.content,
				has_files,
			});
		}
		if !state.channel_action_pending() {
			draft.submitted = None;
		}
		None
	}
	/// Draws the draft inside the right panel: header, bottom-aligned form and opening composer.
	pub fn show(
		&mut self,
		ui: &mut egui::Ui,
		state: &mut State,
		commands: &mut Vec<Command>,
		host: &mut MessagingUi,
	) {
		let Some(index) = self
			.requests
			.iter()
			.position(|r| r.open && Some(r.channel) == state.selected)
		else {
			return;
		};
		let request = &mut self.requests[index];
		let channel = request.channel;
		if self.shown.replace(channel) != Some(channel) {
			self.composer = Composer::default();
			request.focus = true;
		}
		let colors = design::palette(ui);
		let mut close = false;
		egui::Panel::top("thread-create-header")
			.exact_size(48.0)
			.show_separator_line(false)
			.frame(egui::Frame::new().inner_margin(egui::Margin::symmetric(16, 0)))
			.show(ui, |ui| {
				let rect = ui.max_rect();
				ui.painter().hline(
					rect.x_range().expand(16.0),
					rect.bottom(),
					egui::Stroke::new(1.0, colors.border),
				);
				ui.horizontal_centered(|ui| {
					ui.spacing_mut().item_spacing.x = 8.0;
					icons::inline(ui, icons::Icon::Thread, 22.0, colors.muted);
					ui.label(
						design::semibold(ui, translate("thread-create-new-thread"), 16.0)
							.color(colors.text_strong),
					);
					ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
						close = icons::button(
							ui,
							icons::Icon::Close,
							28.0,
							&translate("thread-pane-close"),
						)
						.clicked();
					});
				});
			});
		self.composer.mentions.hide_nitro_emojis = host.hide_nitro_emojis;
		let ready = request.submitted.is_none()
			&& !state.channel_action_pending()
			&& (state.demo || state.gateway_connected);
		let scope = AttachmentScope::ThreadCreate(channel);
		let staged =
			request.message.is_none() && host.staged_attachment_scope(state) == Some(scope);
		let files = staged && !host.selected_files().is_empty();
		let ready = ready
			&& (request.message.is_some()
				|| (!host.upload_busy
					&& (!files
						|| (scope.can_attach(state)
							&& host.selected_files().iter().all(|(_, bytes)| {
								*bytes <= state.upload_limit_in(channel).bytes
							})))
					&& (staged || !host.parked_thread_creation_files.contains(&channel))));
		let submit = self
			.composer
			.show(ui, state, commands, host, request, ready, staged, files);
		crate::thread_pane::bottom_scroll(ui, egui::Id::unique(("thread-create", channel)), |ui| {
			ui.add_space(16.0);
			egui::Frame::new()
				.inner_margin(egui::Margin::symmetric(16, 0))
				.show(ui, |ui| {
					ui.set_width(ui.available_width());
					crate::timeline::badge(ui, icons::Icon::Thread);
					ui.add_space(16.0);
					let label = ui.label(
						design::semibold(ui, translate("thread-create-show-thread-name"), 15.0)
							.color(colors.text_strong),
					);
					ui.add_space(8.0);
					design::input(
						ui,
						egui::TextEdit::singleline(&mut request.name)
							.hint_text(translate("thread-create-new-thread"))
							.align(egui::Align2::LEFT_CENTER)
							.char_limit(100),
					)
					.labelled_by(label.id);
					request.name.shrink_to_fit();
					if request.message.is_none() && state.can_create_private_thread(channel) {
						ui.add_space(16.0);
						ui.label(
							design::semibold(
								ui,
								translate("thread-create-show-private-thread"),
								15.0,
							)
							.color(colors.text_strong),
						);
						ui.checkbox(
							&mut request.private,
							translate("thread-create-show-private-hint"),
						);
					} else {
						request.private = false;
					}
					if let Some(message) = request.message.and_then(|id| state.timeline.get(id)) {
						ui.add_space(16.0);
						ui.label(
							design::semibold(ui, state.message_author_name(message), 14.0)
								.color(colors.text_strong),
						);
						let mut surface =
							crate::select::Surface::new(ui, ("thread-create-starter", message.id));
						self.formats
							.get(message.id, &crate::i18n::message_text(message))
							.show_references(
								ui,
								&mut host.timeline.opening,
								&message.mentions,
								Some(&mentions::MentionSource { state, channel }),
								&mut host.profile,
								(
									&state.channels,
									&mut host.timeline.channel_reference,
									&state.guilds,
									mentions::known_roles(state, channel),
								),
								(&mut host.avatars, state.demo, &mut request.revealed),
								&mut surface,
								design::MessageCardSurface::Opaque,
							);
						surface.finish(ui);
					}
					if let Some(error) = state
						.channel_action_status(channel)
						.filter(|_| !state.channel_action_succeeded(channel))
					{
						ui.add_space(12.0);
						design::notice(ui, design::Level::Error, error);
					}
					ui.add_space(12.0);
				});
		});
		if submit
			&& ready
			&& (request.message.is_some()
				|| (!host.attach_requested && host.attachment_paste_requested.is_none()))
		{
			let name = request.name_for_submit(ui, state);
			if request.valid_with_name(&name, state.content_limit(), files) {
				let action = Action::CreateThread {
					name: name.to_string(),
					message: request.message,
					private: request.private && request.message.is_none(),
				};
				if let Some(
					command @ Command::ChannelAction {
						request: sequence, ..
					},
				) = state.request_channel_action(channel, action)
				{
					commands.push(command);
					request.name = name.into_owned();
					request.submitted = Some((sequence, files));
				}
			}
		}
		if close {
			request.open = false;
			request.focus = true;
			if request.message.is_some() && request.submitted.is_none() {
				self.requests.remove(index);
			}
		}
	}
}

#[derive(Default)]
struct Composer {
	layout: composer_text::Layout,
	mentions: mentions::Menu,
	lookup: crate::member_search::Search,
	timestamp: timestamp_picker::Picker,
	composing: bool,
}

impl Composer {
	#[allow(clippy::too_many_arguments)]
	fn show(
		&mut self,
		ui: &mut egui::Ui,
		state: &mut State,
		commands: &mut Vec<Command>,
		host: &mut MessagingUi,
		request: &mut Request,
		ready: bool,
		staged: bool,
		files: bool,
	) -> bool {
		let channel = request.channel;
		let limit = state.content_limit();
		let char_limit = limit + model::message_options::PREFIX_ALLOWANCE;
		crate::emoji_picker::set_content_limit(limit);
		let remaining = char_limit * 4;
		let ctx = ui.ctx().clone();
		let id = ThreadCreateUi::input_id(channel);
		let target = timestamp_picker::Target {
			generation: state.generation,
			channel,
			editing: None,
		};
		let timestamp_open = self.timestamp.is_open();
		let timestamp_pick = self.timestamp.show(&ctx, target);
		if std::mem::take(&mut request.focus) {
			egui::text_edit::TextEditState::default().store(&ctx, id);
			ctx.memory_mut(|m| m.request_focus(id));
		}
		let interactive = request.submitted.is_none()
			&& !timestamp_open
			&& ctx.memory(|m| m.top_modal_layer().is_none());
		let has_focus = ctx.memory(|m| m.has_focus(id));
		let mut ime = self.composing;
		ctx.input(|input| {
			for event in &input.events {
				if let egui::Event::Ime(event) = event {
					self.composing = has_focus
						&& matches!(event, egui::ImeEvent::Preedit { text, .. } if !text.is_empty());
					ime |= self.composing
						|| has_focus
							&& matches!(event, egui::ImeEvent::Commit(text) if !text.is_empty());
				}
			}
		});
		let pointer = interactive && !ime && self.mentions.pointer_interacting(&ctx, channel);
		if pointer {
			ctx.memory_mut(|m| m.request_focus(id));
		}
		let focused = interactive && !ime && ctx.memory(|m| m.has_focus(id));
		let users = if focused || request.content.contains("<@") {
			mentions::known_users(state, channel)
		} else {
			Vec::new()
		};
		let cursor = |state: &egui::text_edit::TextEditState| {
			state
				.cursor
				.char_range()
				.filter(|r| r.is_empty())
				.map(|r| r.primary.index.0)
		};
		let previous_cursor = egui::TextEdit::load_state(&ctx, id)
			.as_ref()
			.and_then(cursor);
		self.mentions.refresh(
			state,
			channel,
			&request.content,
			previous_cursor.filter(|_| focused),
			&users,
		);
		if std::mem::take(&mut self.mentions.retry_games) {
			state.game_mentions.status = client_core::game_mentions::Status::Idle;
		}
		if self.mentions.needs_games() || request.content.contains("<@$") {
			state.game_mentions.request();
		}
		let mut changed = false;
		let keys_pick = if focused {
			self.mentions.keys(&ctx)
		} else {
			None
		};
		if let Some(pick) = timestamp_pick.or(keys_pick) {
			changed = Self::accept(
				&mut self.timestamp,
				&ctx,
				id,
				&mut request.content,
				pick,
				target,
				remaining,
			);
		}
		let shortcuts = focused && !self.timestamp.is_open();
		let enter = shortcuts
			&& ctx.input_mut(|i| {
				host.keybinds
					.chords(model::KeybindAction::SendMessage)
					.any(|chord| crate::keybinds::pressed_exact(i, chord))
			});
		if shortcuts
			&& let Some(applied) = formatting::shortcut(
				&ctx,
				id,
				&host.keybinds,
				&mut request.content,
				remaining,
				false,
			) {
			changed |= applied;
			if !applied {
				state.status = formatting::DID_NOT_FIT;
			}
		}
		let paste_allowed =
			interactive && !ime && !ctx.any_popup_open() && !self.timestamp.is_open();
		if request.message.is_none() {
			host.clipboard_paste(&ctx, state, channel, id, paste_allowed);
		}
		if shortcuts {
			composer_text::paste_link_on_selection(&ctx, id, &request.content, char_limit);
		}
		let selection = crate::text_menu::selection_for_menu(&ctx, id);
		let colors = design::palette(ui);
		egui::Panel::bottom("thread-create-composer")
			.show_separator_line(false)
			.frame(egui::Frame::new().inner_margin(egui::Margin {
				left: 16,
				right: 16,
				top: 2,
				bottom: 8,
			}))
			.show(ui, |ui| {
				let mut submit = enter;
				let frame = design::glass_frame(ui, colors.raised, egui::Margin::symmetric(10, 6))
					.corner_radius(8)
					.show(ui, |ui| {
						if staged && (files || host.attachment_loading != 0) {
							ui.add_enabled_ui(request.submitted.is_none(), |ui| {
								host.attachment_tray(
									ui,
									state,
									false,
									state.upload_limit_in(request.channel),
								);
							});
						}
						ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
							ui.spacing_mut().item_spacing.x = 8.0;
							if request.submitted.is_some() {
								ui.spinner();
							} else {
								let name = request.name_for_submit(ui, state);
								submit |= ui
									.add_enabled_ui(
										ready && request.valid_with_name(&name, limit, files),
										|ui| {
											icons::button(
												ui,
												icons::Icon::Send,
												28.0,
												&translate("lib-ime-updates-text-send-message"),
											)
										},
									)
									.inner
									.clicked();
							}
							ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
								if request.message.is_none()
									&& ui
										.add_enabled_ui(
											interactive
												&& host.can_stage_thread_files(state, channel),
											|ui| {
												icons::button(
													ui,
													icons::Icon::Attach,
													28.0,
													&translate("lib-ime-updates-text-attach-files"),
												)
											},
										)
										.inner
										.clicked()
								{
									host.attach_requested = true;
									host.thread_creation_target = Some(channel);
									ctx.memory_mut(|m| m.request_focus(id));
								}
								ui.vertical(|ui| {
									ui.set_width(ui.available_width());
									self.layout.edit(
										ui,
										&mut request.content,
										composer_text::Editor {
											id,
											scroll_id: id.with("scroll"),
											hint: &translate(
												"thread-create-show-enter-a-message-to-start-the-conversation",
											),
											char_limit,
											interactive: interactive && !self.timestamp.is_open(),
											escape: false,
											ime,
										},
										mentions::MentionSource { state, channel },
										&users,
										&mut host.avatars,
										None,
									)
								})
								.inner
							})
							.inner
						})
						.inner
					});
				let (mut output, clip) = frame.inner;
				if request.message.is_none() {
					if output.response.has_focus() {
						host.thread_creation_target = Some(channel);
					}
					let menu_caret = self.layout.bidi_caret_anchor(&output);
					if crate::text_menu::show(
						&mut output.response,
						id,
						&mut request.content,
						paste_allowed,
						selection,
						menu_caret,
						None,
					) {
						host.menu_paste = Some(id);
					}
				}
				let enabled = interactive && !ime && !self.timestamp.is_open();
				self.mentions.refresh(
					state,
					channel,
					&request.content,
					cursor(&output.state)
						.or(previous_cursor.filter(|_| pointer))
						.filter(|_| enabled && (output.response.has_focus() || pointer)),
					&users,
				);
				if enabled && self.mentions.claims_tab() {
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
				if let Some(pick) =
					self.mentions
						.show(ui, frame.response.rect, &mut host.avatars, state.demo)
				{
					changed |= Self::accept(
						&mut self.timestamp,
						&ctx,
						id,
						&mut request.content,
						pick,
						target,
						remaining,
					);
				}
				if interactive
					&& let Some(applied) = formatting::selection(
						ui,
						&mut request.content,
						remaining,
						false,
						&self.layout,
						&mut output,
						clip,
						ime || changed || self.timestamp.is_open(),
					) {
					changed |= applied;
					if !applied {
						state.status = formatting::DID_NOT_FIT;
					}
				}
				if !self.composing
					&& (changed || output.response.changed())
					&& let Some(editor) = egui::TextEdit::load_state(&ctx, id)
				{
					editor.checkpoint_undo(&request.content);
				}
				request.content.shrink_to_fit();
				self.lookup.text = self.mentions.member_query().to_owned();
				self.lookup.sync(&ctx, state, channel, 0, commands);
				submit && !ime && !self.timestamp.is_open()
			})
			.inner
	}

	#[allow(clippy::too_many_arguments)]
	fn accept(
		timestamp: &mut timestamp_picker::Picker,
		ctx: &egui::Context,
		id: egui::Id,
		content: &mut String,
		pick: mentions::Pick,
		target: timestamp_picker::Target,
		remaining: usize,
	) -> bool {
		let Some(cursor) = timestamp.accept(content, pick, target, remaining) else {
			return false;
		};
		let mut editor = egui::TextEdit::load_state(ctx, id).unwrap_or_default();
		editor
			.cursor
			.set_char_range(Some(egui::text::CCursorRange::one(
				egui::text::CCursor::new(cursor),
			)));
		editor.store(ctx, id);
		ctx.memory_mut(|m| m.request_focus(id));
		ctx.request_repaint();
		true
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn thread_creation_paste_and_navigation_keep_drafts_separate() {
		let ctx = egui::Context::default();
		let mut state = test_support::demo_state();
		let mut view = MessagingUi::default();
		let parent = state.selected.unwrap();
		let other = state
			.channels
			.iter()
			.find(|c| c.id != parent && state.can_create_thread(c.id))
			.unwrap()
			.id;
		let thread = state
			.channels
			.iter()
			.find(|c| c.parent_id == Some(parent) && matches!(c.kind, 10..=12))
			.unwrap()
			.id;
		state.drafts.insert(parent, "Main composer".into());

		let frame = |view: &mut MessagingUi, state: &mut State, events| {
			ctx.run_ui(
				egui::RawInput {
					screen_rect: Some(egui::Rect::from_min_size(
						egui::Pos2::ZERO,
						egui::vec2(1440.0, 900.0),
					)),
					events,
					..Default::default()
				},
				|ui| {
					view.show(ui, state);
				},
			)
			.drop_without_applying_deltas();
		};

		view.thread_create
			.open(&state, parent, None, "First title".into());
		view.thread_create.requests.last_mut().unwrap().content = "Opening message".into();
		frame(&mut view, &mut state, vec![]);
		frame(
			&mut view,
			&mut state,
			vec![egui::Event::PasteImage(std::sync::Arc::new(
				egui::ColorImage::filled([1, 1], egui::Color32::WHITE),
			))],
		);
		let paste = view
			.attachment_paste_requested
			.take()
			.expect("creation composer accepts image paste");
		assert!(paste.image.is_some());
		assert_eq!(
			MessagingUi::attachment_paste_scope(paste.channel, paste.target),
			AttachmentScope::ThreadCreate(parent)
		);

		view.timeline.thread_open = Some((thread, thread));
		frame(&mut view, &mut state, vec![]);
		assert_eq!(state.selected, Some(thread));
		frame(&mut view, &mut state, vec![]);
		assert_eq!(
			view.split.pair().map(|pair| (pair.parent, pair.thread)),
			Some((parent, thread))
		);
		assert!(!view.show_thread_creation(&state));
		state.select(parent);
		frame(&mut view, &mut state, vec![]);
		assert!(view.show_thread_creation(&state));
		assert_eq!(
			view.thread_creation_draft(&state, parent),
			Some("Opening message")
		);
		assert_eq!(
			view.attachment_target(&state, None),
			Some(AttachmentScope::ThreadCreate(parent))
		);

		state.select(other);
		view.thread_create
			.open(&state, other, None, "Second title".into());
		assert_eq!(view.thread_creation_draft(&state, other), Some(""));
		state.select(parent);
		view.thread_create.open(&state, parent, None, String::new());
		assert_eq!(
			view.thread_creation_draft(&state, parent),
			Some("Opening message")
		);
		assert_eq!(
			view.thread_create.requests.last().unwrap().name,
			"First title"
		);
		assert_eq!(state.drafts[&parent], "Main composer");
	}

	#[test]
	fn thread_create_title_resolves_starter_mentions_before_truncating() {
		let state = State::default();
		let mut message = test_support::message(1, Id(20));
		let mut mentioned = test_support::message(2, Id(20)).author;
		mentioned.id = Id(332479739983953922);
		mentioned.name = "Robin".into();
		message.content = format!(
			"\n<@!{}> **please review the new desktop build** before Monday\nLater.",
			mentioned.id
		);
		message.mentions = vec![mentioned];
		egui::Context::default()
			.run_ui(egui::RawInput::default(), |ui| {
				assert_eq!(
					starter_name(ui, &state, &message),
					"@Robin please review the new desktop build before Monday"
				);
			})
			.drop_without_applying_deltas();
	}

	#[test]
	fn thread_create_suggested_name_bounds_length_and_cuts_words() {
		let text = "This is a very long first line of a message that will exceed sixty characters easily when words are counted";
		let suggested = suggested_name(text);
		assert!(suggested.len() <= 60);
		assert_eq!(
			suggested,
			"This is a very long first line of a message that will exceed"
		);
	}

	#[test]
	fn thread_create_suggested_name_handles_short_and_empty_text() {
		assert_eq!(
			suggested_name("   Hello world!  \nSecond line"),
			"Hello world!"
		);
		assert_eq!(suggested_name(""), "");
	}
}
