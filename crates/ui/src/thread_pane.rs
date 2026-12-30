//! Discord-style thread peek beside the parent channel: message rows with the main chat's actions and a composer with replies, edits, `@` suggestions, a multi-line input and the emoji/GIF picker.
use crate::{
	composer_text, design, formatting, icons, shortcuts::ShortcutView, timeline::TimelineView,
	timestamp_picker,
};
use client_core::{Command, State};
use egui::RichText;
use model::{Id, Message};

#[derive(Default)]
pub(super) struct ThreadPaneUi {
	thread: Option<Id>,
	/// The row the peek was opened from; a message-started thread shares its id.
	origin: Option<Id>,
	draft: String,
	composing: bool,
	formats: crate::markdown::FormatCache,
	mentions: crate::mentions::Menu,
	lookup: crate::member_search::Search,
	layout: crate::composer_text::Layout,
	emoji: crate::emoji_picker::Picker,
	timestamp: timestamp_picker::Picker,
	slash: crate::slash_commands::Menu,
	slash_lookup: crate::member_search::Search,
	/// Returns focus to the input after a pick closes the picker.
	refocus: bool,
	/// The message the composer edits: channel and id.
	editing: Option<(Id, Id)>,
	/// The draft set aside while editing.
	saved_draft: Option<String>,
	reply: Option<client_core::Reply>,
	viewing: Option<(Id, Id)>,
	/// A reply target to scroll to.
	jump: Option<Id>,
	/// The row whose hover toolbar was painted last frame, and the toolbar.
	toolbar: Option<(Id, egui::Rect)>,
	edit_request: Option<(Id, Id, String)>,
	reply_request: Option<Id>,
	pub opening: Option<String>,
	pub channel_reference: Option<Id>,
	/// The thread whose name or "Open in Full View" was chosen.
	pub full_view: Option<Id>,
	/// A delete for the host's confirmation dialog: channel and message.
	pub deleting: Option<(Id, Id)>,
	/// The unsent draft changed since the host last looked; edits to a message being edited do not count.
	pub draft_edited: bool,
}

impl ThreadPaneUi {
	fn open(&mut self, thread: Id, origin: Id) {
		if self.thread != Some(thread) {
			self.draft.clear();
			self.formats = Default::default();
			self.mentions = Default::default();
			self.layout = Default::default();
			self.timestamp = Default::default();
			self.slash = Default::default();
			self.editing = None;
			self.saved_draft = None;
			self.reply = None;
			self.viewing = None;
			self.jump = None;
			self.toolbar = None;
			self.deleting = None;
		}
		self.thread = Some(thread);
		self.origin = Some(origin);
	}

	pub fn restore_opening(&mut self, thread: Id, content: String) {
		if self.thread == Some(thread) && self.draft.is_empty() {
			self.draft = content;
		}
	}

	/// The peeked thread and its unsent text (set aside while editing a message), if any.
	pub fn unsent(&self) -> Option<(Id, &str)> {
		let text = if self.editing.is_some() {
			self.saved_draft.as_deref()?
		} else {
			self.draft.as_str()
		};
		Some((self.thread?, text)).filter(|(_, text)| !text.trim().is_empty())
	}

	pub fn append_link(&mut self, state: &State, thread: Id, link: &str) -> bool {
		if self.thread != Some(thread) {
			return false;
		}
		let draft = self.saved_draft.as_mut().unwrap_or(&mut self.draft);
		let Some(updated) = crate::external_upload::link_draft(state, draft, link) else {
			return false;
		};
		*draft = updated;
		self.draft_edited = true;
		true
	}

	pub fn clear_unsent(&mut self, thread: Id, source: &str) {
		if self.unsent() == Some((thread, source)) {
			if let Some(saved) = &mut self.saved_draft {
				saved.clear();
			} else {
				self.draft.clear();
			}
		}
	}

	pub fn origin(&self) -> Option<Id> {
		self.origin
	}

	fn cancel_edit(&mut self) {
		self.editing = None;
		self.draft = self.saved_draft.take().unwrap_or_default();
	}

	pub fn show(
		&mut self,
		ui: &mut egui::Ui,
		state: &mut State,
		commands: &mut Vec<Command>,
		host: &mut crate::MessagingUi,
	) {
		let Some(thread) = state.thread_pane().map(|pane| pane.thread) else {
			return;
		};
		let Some(channel) = state.channel(thread).cloned() else {
			return;
		};
		if self.thread != Some(thread) {
			self.open(thread, thread);
		}
		if self
			.editing
			.is_some_and(|(c, id)| state.message(id).is_none_or(|m| m.channel != c))
		{
			self.cancel_edit();
		}
		if self
			.reply
			.is_some_and(|reply| state.message(reply.target()).is_none())
		{
			self.reply = None;
		}
		// A rejected edit returns to this composer so its text is not lost.
		if self.editing.is_none()
			&& let Some(index) = state
				.message_actions
				.failed_edits
				.iter()
				.position(|(c, _, _)| *c == thread)
		{
			let (channel, id, content) = state.message_actions.failed_edits.remove(index);
			self.saved_draft = Some(std::mem::replace(&mut self.draft, content));
			self.editing = Some((channel, id));
			self.reply = None;
		}
		let colors = design::palette(ui);
		let mut close = false;
		let mut retry = false;
		let mut submit = None;
		let mut cancel = false;
		egui::Panel::top("thread-pane-header")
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
					ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
						ui.spacing_mut().item_spacing.x = 4.0;
						close = icons::button(
							ui,
							if host.thread_create.is_open(state) {
								icons::Icon::ArrowLeft
							} else {
								icons::Icon::Close
							},
							28.0,
							&crate::i18n::translate(if host.thread_create.is_open(state) {
								"setup-back"
							} else {
								"thread-pane-close"
							}),
						)
						.clicked();
						let shortcuts = host.shortcuts_available(state);
						let more = icons::button(ui, icons::Icon::More, 28.0, "split-more");
						host.channel_menu.thread_dropdown(
							&more,
							state,
							&channel,
							ShortcutView::new(&host.channel_preferences, shortcuts),
							|ui| {
								if crate::menu::Item::key("split-open-full-view")
									.icon(icons::Icon::External)
									.pick(ui)
								{
									self.full_view = Some(thread);
								}
								crate::menu::separator(ui);
							},
						);
						ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
							let name = ui
								.add(
									egui::Label::new(
										design::semibold(ui, &channel.name, 16.0)
											.color(colors.text_strong),
									)
									.truncate()
									.sense(egui::Sense::click()),
								)
								.on_hover_cursor(egui::CursorIcon::PointingHand)
								.on_hover_text(crate::i18n::translate(
									"post-menu-context-open-in-full-view",
								));
							if name.clicked() {
								self.full_view = Some(thread);
							}
						});
					});
				});
			});
		let input_id = egui::Id::unique(("thread-pane-input", thread));
		let files = if self.editing.is_none() && host.has_staged_files(state, thread) {
			host.selected_files()
		} else {
			Vec::new()
		};
		egui::Panel::bottom("thread-pane-composer")
			.show_separator_line(false)
			.frame(egui::Frame::new().inner_margin(egui::Margin {
				left: 16,
				right: 16,
				top: 2,
				bottom: 8,
			}))
			.show(ui, |ui| {
				if let Some(action) = crate::agent_control::show_channel_drafts(
					ui,
					state,
					thread,
					&mut host.agent_staged_drafts,
				) {
					match action {
						crate::agent_control::AgentDraftAction::JumpToMessage(target) => {
							self.jump = Some(target);
						}
						crate::agent_control::AgentDraftAction::OpenChannel(target) => {
							host.close_settings();
							commands.extend(state.select(target));
						}
						other => host.agent_draft_action = Some(other),
					}
				}
				let result = self.composer(ui, state, commands, host, &channel, input_id, &files);
				submit = result.0;
				cancel = result.1;
			});
		let mut rendered = Vec::new();
		let (mut restore, mut dismiss) = (None, None);
		let last_toolbar = self.toolbar.take();
		// An open menu keeps its row's toolbar and highlight until it closes.
		let retained = last_toolbar
			.filter(|_| egui::Popup::is_any_open(ui.ctx()))
			.map(|(id, _)| id);
		bottom_scroll(ui, egui::Id::unique(("thread-pane", thread)), |ui| {
			ui.add_space(16.0);
			egui::Frame::new()
				.inner_margin(egui::Margin::symmetric(16, 0))
				.show(ui, |ui| {
					ui.set_width(ui.available_width());
					ui.label(design::semibold(ui, &channel.name, 22.0).color(colors.text_strong));
					let origin = self.origin.and_then(|id| state.timeline.get(id));
					if let Some(origin) = origin {
						ui.label(
							RichText::new(crate::i18n::translate_args(
								"thread-pane-started-by",
								&[("name", state.message_author_name(origin))],
							))
							.color(colors.muted),
						);
					}
					ui.separator();
					let Some(pane) = state.thread_pane() else {
						return;
					};
					// A message-started thread shares its starter's id; Discord shows it first.
					let starter = origin.filter(|m| m.id == thread);
					let mut previous: Option<&Message> = None;
					for message in starter
						.into_iter()
						.chain(pane.messages.iter().filter(|m| m.kind != 21))
						.chain(
							state
								.interactions
								.ephemeral
								.iter()
								.chain(state.summary_replies())
								.filter(|m| m.channel == thread),
						) {
						self.row(
							ui,
							state,
							&mut host.avatars,
							&mut host.profile,
							&mut host.timeline,
							message,
							previous,
							thread,
							(last_toolbar, retained),
						);
						rendered.push(message.id);
						previous = Some(message);
					}
					for (index, pending) in state
						.pending
						.iter()
						.filter(|pending| {
							pending.channel == thread
								&& pending.delivery != model::Delivery::Confirmed
						})
						.enumerate()
					{
						ui.push_id(&pending.nonce, |ui| {
							crate::pending::show(
								ui,
								pending,
								(
									true,
									8,
									false,
									u64::MAX - 64 + index as u64,
									false,
									host.timeline.hide_server_tags,
								),
								state,
								(
									&mut host.avatars,
									&mut self.opening,
									&mut host.profile,
									&mut self.channel_reference,
									&mut self.formats,
								),
								host.pending_upload.as_ref(),
								(
									&mut restore,
									&mut dismiss,
									&mut host.cancel_upload_requested,
								),
								&mut host.timeline.user_action,
							);
						});
					}
					if pane.loading {
						ui.horizontal(|ui| {
							ui.spinner();
							ui.label(
								RichText::new(crate::i18n::translate("thread-pane-loading"))
									.color(colors.muted),
							);
						});
					} else if pane.failed {
						ui.label(
							RichText::new(crate::i18n::translate("thread-pane-failed"))
								.color(colors.muted),
						);
						retry = ui
							.button(crate::i18n::translate("post-menu-context-retry"))
							.clicked();
					} else if rendered.is_empty() {
						ui.label(
							RichText::new(crate::i18n::translate("thread-pane-empty"))
								.color(colors.muted),
						);
					}
					ui.add_space(12.0);
				});
		});
		self.formats.retain(|id| rendered.contains(&id));
		if let Some((message, attachment)) = self.viewing {
			self.viewing = state.message(message).and_then(|m| {
				crate::attachments::viewer(
					ui,
					&m.attachments,
					attachment,
					crate::attachments::Floor::Fit,
					&mut host.avatars,
					&mut host.timeline.download,
					&mut self.opening,
					state.demo,
				)
				.map(|id| (message, id))
			});
		}
		let ctx = ui.ctx().clone();
		if let Some(id) = self.reply_request.take() {
			if self.editing.is_some() {
				self.cancel_edit();
			}
			self.reply = Some(client_core::Reply::to(id));
			place_caret(&ctx, input_id, self.draft.chars().count());
		}
		if let Some((channel, id, content)) = self.edit_request.take() {
			if self.editing.is_none() {
				self.saved_draft = Some(std::mem::replace(&mut self.draft, content));
			} else {
				self.draft = content;
			}
			self.editing = Some((channel, id));
			self.reply = None;
			place_caret(&ctx, input_id, self.draft.chars().count());
		}
		if cancel {
			if self.editing.is_some() {
				self.cancel_edit();
			} else {
				self.reply = None;
			}
		}
		if let Some(content) = submit {
			if let Some((channel, id)) = self.editing {
				if content.is_empty() {
					self.deleting = Some((channel, id));
				} else if let Some(command) = state.prepare_edit(channel, id, content) {
					commands.push(command);
					self.cancel_edit();
				}
			} else {
				let names: Vec<&str> = files.iter().map(|(name, _)| name.as_str()).collect();
				if let Some(command) =
					state.prepare_thread_send(thread, &content, &names, self.reply)
				{
					if !files.is_empty() {
						host.stage_pending_upload(&ctx, &command);
					}
					commands.push(command);
					self.draft.clear();
					self.reply = None;
					place_caret(&ctx, input_id, 0);
					if let Some(editor) = egui::TextEdit::load_state(&ctx, input_id) {
						editor.checkpoint_undo("");
					}
				}
			}
		}
		if let Some(nonce) = dismiss {
			state
				.pending
				.retain(|pending| pending.channel != thread || pending.nonce != nonce);
		}
		if let Some(nonce) = restore
			&& let Some(index) = state.pending.iter().position(|pending| {
				pending.channel == thread
					&& pending.nonce == nonce
					&& pending.delivery != model::Delivery::Sending
			}) {
			if self.editing.is_some()
				|| !self.draft.is_empty()
				|| state.pending[index].reply_conflicts(self.reply)
			{
				state.status =
					"Keep or clear the existing draft and reply before restoring pending text";
			} else {
				let pending = state.pending.remove(index);
				self.draft = pending.content;
				self.reply = pending.reply;
				self.refocus = true;
				self.draft_edited = true;
				if !pending.attachments.is_empty() {
					state.status = "Text restored; reselect the attachment before sending again";
				}
			}
		}
		if retry && let Some(command) = state.open_thread_pane(thread) {
			commands.push(command);
		}
		if close {
			state.close_thread_pane();
		}
	}

	#[allow(clippy::too_many_arguments)]
	fn composer(
		&mut self,
		ui: &mut egui::Ui,
		state: &mut State,
		commands: &mut Vec<Command>,
		host: &mut crate::MessagingUi,
		channel: &model::Channel,
		id: egui::Id,
		files: &[(String, u64)],
	) -> (Option<String>, bool) {
		let thread = channel.id;
		let ctx = ui.ctx().clone();
		let colors = design::palette(ui);
		let editing = self.editing.is_some();
		let limit = state.content_limit();
		crate::emoji_picker::set_content_limit(limit);
		let char_limit = limit
			+ if editing {
				0
			} else {
				model::message_options::PREFIX_ALLOWANCE
			};
		let remaining = client_core::MAX_DRAFT_BYTES.saturating_sub(state.draft_bytes());
		let target = timestamp_picker::Target {
			generation: state.generation,
			channel: thread,
			editing: self.editing.map(|(_, message)| message),
		};
		let timestamp_open = self.timestamp.is_open();
		let timestamp_pick = self.timestamp.show(&ctx, target);
		let interactive = state.can_compose(thread)
			&& !timestamp_open
			&& !host.switcher_frame
			&& !host.switcher.is_open()
			&& ctx.memory(|m| m.top_modal_layer().is_none());
		if std::mem::take(&mut self.refocus) {
			ctx.memory_mut(|m| m.request_focus(id));
		}
		let pointer = self.mentions.pointer_interacting(&ctx, thread)
			|| self.slash.pointer_interacting(&ctx, thread);
		if interactive && pointer && !self.composing {
			ctx.memory_mut(|m| m.request_focus(id));
		}
		let focused = ctx.memory(|m| m.has_focus(id));
		let mut ime = self.composing;
		ctx.input(|i| {
			for event in &i.events {
				if let egui::Event::Ime(event) = event {
					self.composing = focused
						&& matches!(event, egui::ImeEvent::Preedit { text, .. } if !text.is_empty());
					ime |= self.composing
						|| focused
							&& matches!(event, egui::ImeEvent::Commit(text) if !text.is_empty());
				}
			}
		});
		let enabled = interactive && !ime && focused;
		if !editing && self.draft.starts_with('/') {
			commands.extend(state.request_application_commands(thread, false));
		}
		self.slash.refresh(
			state,
			thread,
			&self.draft,
			interactive && !ime && !editing && (focused || self.slash.active.is_some()),
		);
		let slash_pick = if enabled || self.slash.form_has_focus(&ctx) {
			self.slash.keys(&ctx)
		} else {
			None
		};
		let slash_changed = slash_pick
			.and_then(|pick| self.slash.accept(pick, &mut self.draft, remaining))
			.is_some_and(|cursor| {
				place_caret(&ctx, id, cursor);
				true
			});
		let application = !editing && self.slash.active.is_some();

		let users = if enabled || self.draft.contains("<@") {
			crate::mentions::known_users(state, thread)
		} else {
			Vec::new()
		};
		let caret = |editor: &egui::text_edit::TextEditState| {
			editor
				.cursor
				.char_range()
				.filter(|r| r.is_empty())
				.map(|r| r.primary.index.0)
		};
		let cursor = egui::TextEdit::load_state(&ctx, id)
			.as_ref()
			.and_then(caret);
		self.mentions.hide_nitro_emojis = host.hide_nitro_emojis;
		self.mentions.editing = editing;
		self.mentions.refresh(
			state,
			thread,
			&self.draft,
			cursor.filter(|_| enabled),
			&users,
		);
		if std::mem::take(&mut self.mentions.retry_games) {
			state.game_mentions.status = client_core::game_mentions::Status::Idle;
		}
		if self.mentions.needs_games() || self.draft.contains("<@$") {
			state.game_mentions.request();
		}
		let picked = if enabled {
			self.mentions.keys(&ctx)
		} else {
			None
		};
		let mut changed = timestamp_pick
			.or(picked)
			.is_some_and(|pick| self.accept(&ctx, id, pick, target, remaining));
		changed |= slash_changed;
		if enabled
			&& let Some(applied) = formatting::shortcut(
				&ctx,
				id,
				&host.keybinds,
				&mut self.draft,
				remaining,
				editing,
			) {
			changed |= applied;
			if !applied {
				state.status = formatting::DID_NOT_FIT;
			}
		}
		let paste_allowed =
			interactive && !ime && !ctx.any_popup_open() && !self.timestamp.is_open();
		host.clipboard_paste(&ctx, state, thread, id, paste_allowed);
		let selection = crate::text_menu::selection_for_menu(&ctx, id);
		if enabled {
			composer_text::paste_link_on_selection(&ctx, id, &self.draft, char_limit);
		}
		let mut send = enabled
			&& !self.timestamp.is_open()
			&& ctx.input_mut(|i| {
				host.keybinds
					.chords(model::KeybindAction::SendMessage)
					.any(|chord| crate::keybinds::pressed_exact(i, chord))
			});
		let mut cancel = false;
		let hint =
			crate::i18n::translate_args("thread-pane-message-hint", &[("thread", &channel.name)]);
		let staged = !editing && host.has_staged_files(state, thread);
		let upload_limit = state.upload_limit_in(thread);
		let oversized = files.iter().any(|(_, bytes)| *bytes > upload_limit.bytes);
		let attachments_ready = !staged
			|| (!host.upload_busy
				&& state.can_attach_to(thread)
				&& !oversized
				&& (!state.demo || files.is_empty()));
		let can_send = if application {
			self.slash.can_submit(state, thread)
		} else {
			state.can_send_to(thread)
				&& attachments_ready
				&& (editing || !host.parked_attachment_channels.contains(&thread))
				&& (editing || model::message_options::valid(&self.draft, limit, !files.is_empty()))
		};
		let frame = ui
			.scope(|ui| {
				ui.spacing_mut().item_spacing.y = 0.0;
				let caption = if editing {
					Some(crate::i18n::translate(
						"lib-ime-updates-text-editing-message",
					))
				} else if self.reply.is_some() {
					Some(crate::i18n::translate("lib-ime-updates-text-replying-to"))
				} else {
					None
				};
				if let Some(ref caption) = caption {
					crate::composer_cap(ui, &colors, |ui| {
						ui.label(RichText::new(caption).size(13.0).color(colors.muted));
						if let Some(author) =
							self.reply.and_then(|reply| state.message(reply.target()))
						{
							ui.label(
								design::semibold(ui, state.message_author_name(author), 13.0)
									.color(colors.text_strong),
							);
						}
						ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
							cancel = icons::button(
								ui,
								icons::Icon::Close,
								22.0,
								&crate::i18n::translate(if editing {
									"lib-ime-updates-text-cancel-edit"
								} else {
									"lib-ime-updates-text-cancel-reply"
								}),
							)
							.clicked();
							if let Some(reply) = self.reply.as_mut() {
								crate::mention_switch(ui, &colors, &mut reply.mention);
							}
						});
					});
				}
				design::glass_frame(ui, colors.raised, egui::Margin::symmetric(10, 6))
					.corner_radius(if caption.is_some() {
						egui::CornerRadius {
							nw: 0,
							ne: 0,
							sw: 8,
							se: 8,
						}
					} else {
						egui::CornerRadius::same(8)
					})
					.show(ui, |ui| {
						if staged {
							host.attachment_tray(
								ui,
								state,
								state.can_send_to(thread),
								upload_limit,
							);
						}
						ui.horizontal(|ui| {
							ui.spacing_mut().item_spacing.x = 6.0;
							if !editing && !self.slash.composer_badge(ui, state, &mut host.avatars)
							{
								let can_attach = host.can_stage_files(state, thread);
								let can_poll = state.can_create_poll(thread);
								let attach = ui
									.add_enabled_ui(can_attach || can_poll, |ui| {
										icons::button(
											ui,
											icons::Icon::Attach,
											28.0,
											&crate::i18n::translate(
												"lib-ime-updates-text-attach-files",
											),
										)
									})
									.inner;
								host.composer_add_menu(
									&attach, state, thread, can_attach, can_poll,
								);
							}
							ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
								ui.spacing_mut().item_spacing.x = 4.0;
								send |= ui
									.add_enabled_ui(can_send, |ui| {
										icons::button(
											ui,
											icons::Icon::Send,
											28.0,
											&crate::i18n::translate(if editing {
												"lib-ime-updates-text-save-edit"
											} else {
												"lib-ime-updates-text-send-message"
											}),
										)
									})
									.inner
									.clicked();
								let count = model::message_options::content(&self.draft)
									.0
									.chars()
									.count();
								if count + 200 >= limit {
									ui.label(
										RichText::new(limit.saturating_sub(count).to_string())
											.size(11.0)
											.color(if count >= limit {
												colors.danger
											} else {
												colors.muted
											}),
									);
								}
								self.emoji.hide_nitro_emojis = host.hide_nitro_emojis;
								let pick = ui
									.add_enabled_ui(interactive && !ime && !application, |ui| {
										self.emoji.show(
											ui,
											state,
											thread,
											&mut host.avatars,
											commands,
										)
									})
									.inner;
								if pick.is_some() && !self.emoji.is_open() {
									self.refocus = true;
									ctx.request_repaint();
								}
								match pick {
									Some(crate::emoji_picker::Pick::Insert(text)) => {
										let range = egui::TextEdit::load_state(&ctx, id)
											.and_then(|s| s.cursor.char_range());
										if let Some(cursor) = crate::emoji_picker::insert(
											&mut self.draft,
											&text,
											range,
											remaining,
											editing,
										) {
											changed = true;
											place_caret(&ctx, id, cursor);
										} else {
											state.status = "Emoji will not fit. Shorten this message or free draft space.";
										}
									}
									Some(crate::emoji_picker::Pick::Send(url))
										if !editing && !host.upload_busy =>
									{
										commands.extend(state.prepare_text_send_to(thread, &url));
									}
									Some(crate::emoji_picker::Pick::Sticker(sticker))
										if !editing && !host.upload_busy =>
									{
										commands.extend(
											state.prepare_sticker_send_to(thread, &sticker),
										);
									}
									_ => {}
								}
								ui.with_layout(
									egui::Layout::left_to_right(egui::Align::Center),
									|ui| {
										ui.vertical(|ui| {
											ui.set_width(ui.available_width());
											if application {
												let query = self.slash.composer(
													ui,
													state,
													thread,
													&host.keybinds,
												);
												self.slash_lookup.text = query;
												self.slash_lookup
													.sync(&ctx, state, thread, 0, commands);
												return None;
											}
											Some(self.layout.edit(
												ui,
												&mut self.draft,
												composer_text::Editor {
													id,
													scroll_id: id.with("scroll"),
													hint: &hint,
													char_limit,
													interactive: interactive
														&& !self.timestamp.is_open(),
													escape: editing,
													ime,
												},
												crate::mentions::MentionSource {
													state,
													channel: thread,
												},
												&users,
												&mut host.avatars,
												Some(&mut host.spelling),
											))
										})
										.inner
									},
								)
								.inner
							})
							.inner
						})
						.inner
					})
			})
			.inner;
		let mut editor = frame.inner;
		let menu_caret = editor
			.as_ref()
			.and_then(|(output, _)| self.layout.bidi_caret_anchor(output));
		if let Some((output, _)) = &mut editor
			&& crate::text_menu::show(
				&mut output.response,
				id,
				&mut self.draft,
				paste_allowed,
				selection,
				menu_caret,
				Some(crate::text_menu::ComposerSpelling {
					spelling: &mut host.spelling,
					content_limit: limit,
					allow_silent: !editing,
				}),
			) {
			host.menu_paste = Some(id);
		}
		let focused = editor
			.as_ref()
			.is_some_and(|(output, _)| output.response.has_focus());
		if host.attach_requested && host.attachment_target == Some(thread) {
			self.refocus = true;
		}
		if focused && !host.attach_requested {
			host.attachment_target = Some(thread);
		}
		self.mentions.refresh(
			state,
			thread,
			&self.draft,
			editor
				.as_ref()
				.and_then(|(output, _)| caret(&output.state))
				.or(cursor.filter(|_| pointer && !application))
				.filter(|_| interactive && !ime && (focused || pointer)),
			&users,
		);
		if let Some(pick) =
			self.mentions
				.show(ui, frame.response.rect, &mut host.avatars, state.demo)
		{
			changed |= self.accept(&ctx, id, pick, target, remaining);
		}
		self.slash.refresh(
			state,
			thread,
			&self.draft,
			interactive
				&& !ime
				&& !editing
				&& (focused
					|| self.slash.active.is_some()
					|| self.slash.pointer_interacting(&ctx, thread)),
		);
		if let Some(pick) =
			self.slash
				.show(ui, frame.response.rect, state, thread, &mut host.avatars)
			&& let Some(cursor) = self.slash.accept(pick, &mut self.draft, remaining)
		{
			place_caret(&ctx, id, cursor);
			changed = true;
		}
		if std::mem::take(&mut self.slash.retry) {
			commands.extend(state.request_application_commands(thread, true));
		}

		if (self.mentions.claims_tab() || self.slash.claims_tab(&ctx)) && focused {
			ctx.memory_mut(|m| {
				m.set_focus_lock_filter(
					id,
					egui::EventFilter {
						tab: true,
						horizontal_arrows: true,
						vertical_arrows: true,
						escape: editing,
					},
				)
			});
		}
		if interactive
			&& let Some((output, clip)) = &mut editor
			&& let Some(applied) = formatting::selection(
				ui,
				&mut self.draft,
				remaining,
				editing,
				&self.layout,
				output,
				*clip,
				ime || changed || self.timestamp.is_open(),
			) {
			changed |= applied;
			if !applied {
				state.status = formatting::DID_NOT_FIT;
			}
		}
		if changed
			|| editor
				.as_ref()
				.is_some_and(|(output, _)| output.response.changed())
		{
			self.draft_edited |= !editing;
			if !ime && let Some(editor) = egui::TextEdit::load_state(&ctx, id) {
				editor.checkpoint_undo(&self.draft);
			}
		}
		self.lookup.text = self.mentions.member_query().to_owned();
		self.lookup.sync(&ctx, state, thread, 0, commands);
		if !editing && model::message_options::content(&self.draft).1 {
			timestamp_picker::silent_indicator(ui);
		}
		if editing
			&& !ime
			&& (focused
				|| editor
					.as_ref()
					.is_some_and(|(output, _)| output.response.lost_focus()))
		{
			cancel |= ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
		}
		let slash_run = std::mem::take(&mut self.slash.run);
		if application
			&& (send || slash_run)
			&& !cancel
			&& !ime
			&& can_send
			&& let Some(active) = &self.slash.active
		{
			match state.prepare_application_command_in(
				thread,
				active.id,
				&active.path,
				&active.values,
			) {
				Ok(command) => {
					commands.push(command);
					self.slash = Default::default();
					self.draft.clear();
					self.refocus = true;
				}
				Err(error) => {
					self.slash.error = Some(error);
					state.status = error;
				}
			}
		}

		let can_submit =
			!application && send && !cancel && !ime && can_send && !self.timestamp.is_open();
		if can_submit && let Some((output, _)) = &editor {
			output.response.request_focus();
		}
		let mut content = can_submit.then(|| self.draft.clone());
		if !editing && let Some(draft) = &mut content {
			content = self.builtin(draft, state, host, thread, commands);
		}
		(content, cancel)
	}

	fn builtin(
		&mut self,
		draft: &str,
		state: &mut State,
		host: &mut crate::MessagingUi,
		thread: Id,
		commands: &mut Vec<Command>,
	) -> Option<String> {
		use crate::slash_builtin::{self, Action};
		let Some(invocation) = slash_builtin::parse(draft) else {
			return Some(draft.to_owned());
		};
		match invocation.action() {
			Ok(Action::Text(content)) => return Some(content),
			Ok(Action::Gifs(query)) => self.emoji.open_gifs(query),
			Ok(Action::Stickers(query)) => self.emoji.search_stickers(query),
			Ok(Action::Summary { count, instruction }) => {
				match state.request_summary(thread, count, instruction) {
					Ok(command) => commands.push(command),
					Err(error) => {
						state.status = error;
						return None;
					}
				}
			}
			Ok(Action::Export(scope)) => match state.request_export(thread, scope) {
				Ok(command) => commands.push(command),
				Err(error) => {
					state.status = error;
					host.toasts.push(
						crate::design::Level::Error,
						crate::i18n::translate_if_key(error),
					);
					return None;
				}
			},
			Ok(Action::Message { recipient, text }) => {
				if !host.open_slash_direct(state, thread, draft, recipient, text, true, commands) {
					return None;
				}
			}
			Err(error) => {
				state.status = error;
				if invocation.command == slash_builtin::Builtin::Export {
					host.toasts.push(
						crate::design::Level::Error,
						crate::i18n::translate_if_key(error),
					);
				}
				return None;
			}
		}
		self.draft.clear();
		None
	}

	fn accept(
		&mut self,
		ctx: &egui::Context,
		id: egui::Id,
		pick: crate::mentions::Pick,
		target: timestamp_picker::Target,
		remaining: usize,
	) -> bool {
		let Some(cursor) = self
			.timestamp
			.accept(&mut self.draft, pick, target, remaining)
		else {
			return false;
		};
		place_caret(ctx, id, cursor);
		true
	}

	/// One row: avatar and header unless grouped with the previous author's row, plus the
	/// main chat's hover toolbar and context menu.
	#[allow(clippy::too_many_arguments)]
	fn row(
		&mut self,
		ui: &mut egui::Ui,
		state: &State,
		avatars: &mut crate::avatars::Avatars,
		profile: &mut crate::profiles::ProfileSession,
		timeline: &mut TimelineView,
		message: &Message,
		previous: Option<&Message>,
		thread: Id,
		hover: (Option<(Id, egui::Rect)>, Option<Id>),
	) {
		let colors = design::palette(ui);
		// The add-reaction pill shows on the row whose toolbar was up last pass.
		let hovered = hover.0.is_some_and(|(active, _)| active == message.id);
		let grouped = message.reply_to.is_none()
			&& previous.is_some_and(|previous| {
				previous.author.id == message.author.id
					&& !previous.is_system()
					&& !message.is_system()
					&& (message.id.0 >> 22).saturating_sub(previous.id.0 >> 22) < 420_000
			});
		ui.push_id(message.id, |ui| {
			if !grouped {
				ui.add_space(8.0);
			}
			let background = ui.painter().add(egui::Shape::Noop);
			let row = egui::Frame::NONE.show(ui, |ui| {
				if grouped {
					egui::Frame::new()
						.inner_margin(egui::Margin {
							left: 52,
							..Default::default()
						})
						.show(ui, |ui| {
							self.content(
								ui, state, avatars, profile, timeline, message, thread, hovered,
							)
						});
					return;
				}
				self.reply_preview(ui, state, avatars, timeline, message, thread);
				ui.horizontal_top(|ui| {
					ui.spacing_mut().item_spacing.x = 12.0;
					avatars.show_plain(ui, &message.author, 40.0, state.demo);
					ui.vertical(|ui| {
						ui.set_width(ui.available_width());
						ui.horizontal(|ui| {
							ui.spacing_mut().item_spacing.x = 8.0;
							crate::account_badge::name(
								ui,
								&message.author,
								state.message_author_name(message),
								15.5,
								(
									colors.text_strong,
									state.message_author_colors(message),
									colors.chat,
								),
								egui::Sense::hover(),
								0.0,
							);
							// Fixture IDs do not encode a real creation timestamp.
							if message.id.0 >= (1 << 22) {
								let seconds = ((message.id.0 >> 22) + 1_420_070_400_000) / 1000;
								if let Ok(utc) =
									time::OffsetDateTime::from_unix_timestamp(seconds as i64)
								{
									ui.label(
										RichText::new(crate::local_time::calendar(utc))
											.size(12.0)
											.color(colors.muted),
									);
								}
							}
						});
						self.content(
							ui, state, avatars, profile, timeline, message, thread, hovered,
						);
					});
				});
			});
			// The highlight spans the pane, past the content margin.
			let rect =
				egui::Rect::from_x_y_ranges(ui.max_rect().x_range(), row.response.rect.y_range())
					.expand2(egui::vec2(16.0, 0.0));
			if self.jump == Some(message.id) {
				ui.scroll_to_rect(rect, Some(egui::Align::Center));
				self.jump = None;
			}
			self.actions(
				ui, state, timeline, message, thread, rect, background, hover,
			);
		});
	}

	/// The reply header above a row; a loaded original can be jumped to.
	fn reply_preview(
		&mut self,
		ui: &mut egui::Ui,
		state: &State,
		avatars: &mut crate::avatars::Avatars,
		timeline: &mut TimelineView,
		message: &Message,
		thread: Id,
	) {
		let Some(reply) = message
			.reply_to
			.filter(|reply| message.kind != 46 && *reply != message.id)
		else {
			return;
		};
		let colors = design::palette(ui);
		crate::timeline::reference_row(ui, |ui| {
			if message.reply_deleted {
				ui.add(
					egui::Label::new(
						RichText::new(crate::i18n::translate(
							"timeline-show-with-scroll-message-deleted",
						))
						.size(13.0)
						.italics()
						.color(colors.muted),
					)
					.truncate(),
				);
			} else if let Some(original) = state.message(reply) {
				let avatar = avatars
					.show_plain(ui, &original.author, 16.0, state.demo)
					.interact(egui::Sense::click());
				ui.label(
					design::semibold(
						ui,
						format!("@{}", state.message_author_name(original)),
						13.0,
					)
					.color(colors.muted),
				);
				let mut preview = egui::text::LayoutJob::default();
				let text = if crate::embeds::has_spoilers(original) {
					Some(RichText::new("Spoiler"))
				} else if !original.attachments.is_empty() && original.content.trim().is_empty() {
					Some(
						RichText::new(crate::i18n::translate(
							"timeline-show-with-scroll-click-to-see-attachment",
						))
						.italics(),
					)
				} else if original.is_system() {
					Some(RichText::new(
						crate::i18n::message_text(original).replace('\n', " "),
					))
				} else {
					None
				};
				let label = if let Some(text) = text {
					ui.add(
						egui::Label::new(text.size(13.0).color(colors.muted))
							.truncate()
							.sense(egui::Sense::click()),
					)
				} else {
					let emojis = timeline.append_reply_preview(ui, state, original, &mut preview);
					let accessible =
						crate::markdown::Formatted::inline_preview_text(&preview, &emojis);
					let (pos, galley, response) = egui::Label::new(preview)
						.truncate()
						.sense(egui::Sense::click())
						.layout_in_ui(ui);
					response.widget_info(|| {
						egui::WidgetInfo::labeled(egui::Role::Link, ui.is_enabled(), &accessible)
					});
					ui.painter().galley(pos, galley.clone(), colors.muted);
					crate::markdown::Formatted::paint_inline_preview_emojis(
						ui, pos, &galley, &emojis,
					);
					response
				}
				.on_hover_cursor(egui::CursorIcon::PointingHand);
				if label.clicked() || avatar.clicked() {
					self.jump = Some(reply);
				}
			} else if ui
				.add(
					egui::Label::new(
						RichText::new(crate::i18n::translate(
							"timeline-show-with-scroll-view-original-message",
						))
						.size(13.0)
						.color(colors.muted),
					)
					.sense(egui::Sense::click()),
				)
				.on_hover_cursor(egui::CursorIcon::PointingHand)
				.clicked()
			{
				self.full_view = Some(thread);
			}
		});
	}

	/// The main chat's normal-mode hover toolbar and message menu for one row.
	#[allow(clippy::too_many_arguments)]
	fn actions(
		&mut self,
		ui: &mut egui::Ui,
		state: &State,
		timeline: &mut TimelineView,
		message: &Message,
		thread: Id,
		rect: egui::Rect,
		background: egui::layers::ShapeIdx,
		(last_toolbar, retained): (Option<(Id, egui::Rect)>, Option<Id>),
	) {
		let id = message.id;
		let allow_hover = !ui.input(|i| i.is_scrolling()) && ui.ctx().dragged_id().is_none();
		// The floating toolbar overlaps the row above; pointer inside it keeps this row active.
		let toolbar_hover = last_toolbar
			.is_some_and(|(active, toolbar)| active == id && ui.rect_contains_pointer(toolbar));
		let other_toolbar_hover = last_toolbar
			.is_some_and(|(active, toolbar)| active != id && ui.rect_contains_pointer(toolbar));
		let pointed = (ui.rect_contains_pointer(rect) || toolbar_hover)
			&& !other_toolbar_hover
			&& !egui::Popup::is_any_open(ui.ctx());
		let hovered = allow_hover && pointed && retained.is_none_or(|active| active == id);
		let pointer_menu = pointed
			&& (ui.input(|i| i.pointer.secondary_clicked()) || crate::select::open_menu(ui.ctx()));
		if !(hovered || pointer_menu || retained == Some(id)) {
			return;
		}
		let colors = design::palette(ui);
		ui.painter().set(
			background,
			egui::Shape::rect_filled(rect, 0.0, design::row_highlight(ui, colors.hover, 0.7)),
		);
		let react = state.can_react(id, None, true)
			|| message.reactions.as_ref().is_some_and(|items| {
				items
					.iter()
					.any(|r| state.can_react(id, Some(&r.emoji), true))
			});
		let own = state
			.user
			.as_ref()
			.is_some_and(|u| u.id == message.author.id);
		let can_edit = !message.unsupported && state.can_edit(message.channel, id);
		// The starter row lives in the parent channel; the pane composer only sends to the thread.
		let can_reply =
			message.channel == thread && state.can_send_to(thread) && !message.ephemeral;
		let can_delete = state.can_delete(message.channel, id);
		let can_pin = state.can_pin(message.channel, id);
		let link = state
			.channel(message.channel)
			.and_then(|channel| crate::markdown::discord_url(channel, Some(id)));
		let translate = crate::timeline::translatable(message);
		let buttons = (if react { 4 } else { 1 }) + 2 + usize::from(translate) + usize::from(own);
		let width = buttons as f32 * 30.0;
		let toolbar_rect = egui::Rect::from_min_size(
			egui::pos2(
				(rect.right() - 16.0 - width).max(rect.left()),
				rect.top() - 12.0,
			),
			egui::vec2(width, 28.0),
		);
		// A child overlay keeps hover from changing wrapping or row heights.
		let mut toolbar = ui.new_child(
			egui::UiBuilder::new()
				.id_salt("thread-pane-hover-actions")
				.max_rect(toolbar_rect)
				.layout(egui::Layout::left_to_right(egui::Align::Center)),
		);
		toolbar.spacing_mut().item_spacing = egui::vec2(2.0, 0.0);
		toolbar.spacing_mut().button_padding = egui::vec2(4.0, 2.0);
		toolbar.spacing_mut().interact_size.y = 28.0;
		crate::timeline::toolbar_backdrop(&toolbar, toolbar_rect);
		if react {
			let quick = timeline
				.quick_reactions
				.unwrap_or(crate::reactions::QUICK_DEFAULTS);
			let mut last = egui::Rect::NOTHING;
			for (index, text) in quick.into_iter().enumerate() {
				let (emoji, reacted, enabled) =
					crate::timeline::quick_reaction(state, message, text);
				let response = toolbar
					.push_id(("quick-reaction", index), |ui| {
						ui.add_enabled_ui(enabled, |ui| {
							crate::reactions::quick_button(ui, text, reacted)
						})
						.inner
					})
					.inner;
				last = response.rect;
				if response.clicked() {
					timeline.reaction = Some((id, Some(emoji)));
					if !reacted {
						timeline.quick_reaction_used = Some(text);
					}
				}
			}
			toolbar.painter().vline(
				last.right() + 1.0,
				last.y_range().shrink(6.0),
				egui::Stroke::new(1.0, colors.border),
			);
		}
		if translate
			&& crate::timeline::globe_button(
				&mut toolbar,
				crate::translation::shown(&timeline.translations, message).is_some(),
				timeline.translating.is_none(),
			) {
			timeline.toggle_translation(message);
		}
		if let Some((anchor, trigger)) =
			crate::reactions::add_button(&mut toolbar, react, state.reactions.busy())
		{
			timeline.reaction_picker = Some((id, anchor, trigger));
		}
		if own
			&& toolbar
				.add_enabled_ui(can_edit, |ui| {
					crate::timeline::action_button(
						ui,
						icons::Icon::Pencil,
						"timeline-message-actions-edit-message",
					)
				})
				.inner
				.clicked()
		{
			self.edit_request = Some((message.channel, id, message.content.clone()));
		}
		if toolbar
			.add_enabled_ui(can_reply, |ui| {
				crate::timeline::action_button(
					ui,
					icons::Icon::Reply,
					"timeline-message-actions-reply",
				)
			})
			.inner
			.clicked()
		{
			self.reply_request = Some(id);
		}
		let more =
			crate::timeline::action_button(&mut toolbar, icons::Icon::More, "profiles-show-more");
		more.widget_info(|| {
			egui::WidgetInfo::labeled(
				egui::Role::Button,
				toolbar.is_enabled(),
				crate::i18n::translate_args(
					"timeline-message-actions-for",
					&[("user", &message.author.name)],
				),
			)
		});
		let popup_id = egui::Id::unique(("thread-pane-message-menu", state.generation, id));
		let mut popup = egui::Popup::menu(&more).id(popup_id);
		if pointer_menu {
			popup = popup
				.open_memory(Some(egui::SetOpenCommand::Bool(true)))
				.at_pointer_fixed();
		} else if !more.clicked() && egui::Popup::position_of_id(ui.ctx(), popup_id).is_some() {
			popup = popup.at_pointer_fixed();
		}
		use crate::message_menu::{self, Choice, Offer};
		let choice = message_menu::show(
			popup,
			message,
			Offer {
				link: link.as_deref(),
				extensions: &timeline.extension_actions,
				reactions: message
					.reactions
					.as_ref()
					.filter(|_| state.can_read_history(message.channel))
					.and_then(|items| items.first())
					.map(|reaction| reaction.emoji.clone()),
				own,
				can_edit,
				can_delete,
				can_reply,
				can_forward: state.can_forward(id),
				can_save: state.can_inbox(),
				pin: (can_pin, state.is_pinned(message.channel, id)),
				..Offer::default()
			},
		);
		match choice {
			Some(Choice::Edit) => {
				self.edit_request = Some((message.channel, id, message.content.clone()));
			}
			Some(Choice::Reply) => self.reply_request = Some(id),
			Some(Choice::Delete) => self.deleting = Some((message.channel, id)),
			Some(Choice::Forward) => timeline.forward_request = Some(id),
			Some(Choice::Pin(pin)) => timeline.pin_request = Some((message.channel, id, pin)),
			Some(Choice::Save(due)) => timeline.save_request = Some((message.channel, id, due)),
			Some(Choice::CustomReminder) => timeline.reminder_custom = Some((message.channel, id)),
			Some(Choice::Reactions(emoji)) => timeline.reaction_users = Some((id, emoji, true)),
			Some(Choice::Extension(action)) => {
				timeline.extension_request = Some((
					action,
					message.display_text().into_owned(),
					crate::extensions_ui::MessageTarget {
						channel: message.channel,
						message: id,
						author: message.author.id,
					},
				));
			}
			_ => {}
		}
		self.toolbar = Some((id, toolbar_rect));
	}

	#[allow(clippy::too_many_arguments)]
	fn content(
		&mut self,
		ui: &mut egui::Ui,
		state: &State,
		avatars: &mut crate::avatars::Avatars,
		profile: &mut crate::profiles::ProfileSession,
		timeline: &mut TimelineView,
		message: &Message,
		thread: Id,
		hovered: bool,
	) {
		let colors = design::palette(ui);
		if message.is_system() {
			ui.label(RichText::new(crate::i18n::message_text(message)).color(colors.muted));
			return;
		}
		let mut surface = crate::select::Surface::new(ui, "thread-pane");
		let mut revealed = 0u32;
		self.formats
			.get(
				message.id,
				crate::translation::shown(&timeline.translations, message)
					.unwrap_or(&message.content),
			)
			.show_references(
				ui,
				&mut self.opening,
				&message.mentions,
				Some(&crate::mentions::MentionSource {
					state,
					channel: thread,
				}),
				profile,
				(
					&state.channels,
					&mut self.channel_reference,
					&state.guilds,
					crate::mentions::known_roles(state, thread),
				),
				(avatars, state.demo, &mut revealed),
				&mut surface,
				design::MessageCardSurface::Opaque,
			);
		let reveal = ui.scope_id().with(("thread-pane-media", message.id));
		let concealed = crate::embeds::has_media_spoilers(message)
			&& !ui.data(|d| d.get_temp::<bool>(reveal).unwrap_or(false));
		if concealed {
			if ui
				.button(crate::i18n::translate(
					"timeline-show-with-scroll-reveal-spoiler-media",
				))
				.clicked()
			{
				ui.data_mut(|d| d.insert_temp(reveal, true));
			}
		} else {
			if !message.attachments.is_empty() {
				crate::attachments::show(
					ui,
					message,
					avatars,
					&mut self.viewing,
					&mut self.opening,
					&mut timeline.download,
					&mut timeline.audio,
					&mut timeline.video,
					state.demo,
					&mut surface,
					design::MessageCardSurface::Opaque,
				);
			}
			if let Some(gif) = crate::embeds::show(
				ui,
				message,
				&mut self.formats,
				avatars,
				&mut self.opening,
				&mut self.channel_reference,
				&mut timeline.download,
				&mut timeline.audio,
				None,
				profile,
				state,
				design::MessageCardSurface::Opaque,
				Some(revealed),
				None,
			)
			.0
			{
				timeline.gif_favorite = Some(gif);
			}
		}
		for sticker in &message.sticker_items {
			let response = ui
				.push_id(sticker.id, |ui| {
					crate::stickers::message(
						ui,
						sticker,
						state,
						avatars,
						&mut timeline.sticker_request,
						&mut timeline.browse_sticker,
					)
				})
				.inner;
			surface.keep(&response);
		}
		if message.edited {
			ui.label(
				RichText::new(crate::i18n::translate("timeline-show-with-scroll-edited"))
					.small()
					.color(colors.muted),
			);
		}
		if timeline.translating == Some(message.id) {
			ui.label(
				RichText::new(crate::i18n::translate("timeline-message-translating"))
					.small()
					.color(colors.muted),
			);
		} else if crate::translation::shown(&timeline.translations, message).is_some() {
			ui.label(
				RichText::new(crate::i18n::translate("timeline-message-translated"))
					.small()
					.color(colors.muted),
			);
		}
		if let Some(action) = crate::reactions::show(
			ui,
			state.reactions.display(message),
			state.gateway_connected
				&& state.freshness == model::Freshness::Fresh
				&& state.can_read_history(message.channel),
			state.reactions.busy(),
			state.reactions.invalidated(message.id),
			(avatars, state.demo),
			message.id,
			state.reactions.users.as_ref(),
			|emoji, add| state.can_react(message.id, Some(emoji), add),
			state.can_react(message.id, None, true),
			hovered || timeline.reaction_picker_open == Some(message.id),
		) {
			match action {
				crate::reactions::Action::Reload => timeline.reaction = Some((message.id, None)),
				crate::reactions::Action::Toggle(emoji) => {
					timeline.reaction = Some((message.id, Some(emoji)))
				}
				crate::reactions::Action::Inspect(emoji, open) => {
					timeline.reaction_users = Some((message.id, emoji, open))
				}
				crate::reactions::Action::Add(anchor, trigger) => {
					timeline.reaction_picker = Some((message.id, anchor, trigger))
				}
			}
		}
		surface.finish(ui);
	}
}

/// A vertical scroll area whose short content sits on its bottom edge, like Discord's thread pane.
/// Scroll contents have unbounded height, so the previous frame's measured height sizes the spacer.
pub(crate) fn bottom_scroll<R>(
	ui: &mut egui::Ui,
	id: egui::Id,
	add: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
	let viewport = ui.available_height();
	let key = id.with("content-height");
	let last = ui.data(|d| d.get_temp::<f32>(key)).unwrap_or(0.0);
	egui::ScrollArea::vertical()
		.id_salt(id)
		.stick_to_bottom(true)
		.auto_shrink([false; 2])
		.show(ui, |ui| {
			// The spacer's trailing item spacing would otherwise overflow by a few pixels.
			ui.add_space((viewport - last - ui.spacing().item_spacing.y).max(0.0));
			let inner = ui.scope(add);
			let height = inner.response.rect.height();
			if (height - last).abs() > 0.5 {
				ui.data_mut(|d| d.insert_temp(key, height));
				ui.ctx().request_repaint();
			}
			inner.inner
		})
		.inner
}

/// Moves the composer caret to `cursor` (in chars) and focuses it.
fn place_caret(ctx: &egui::Context, id: egui::Id, cursor: usize) {
	let mut edit = egui::text_edit::TextEditState::load(ctx, id).unwrap_or_default();
	edit.cursor
		.set_char_range(Some(egui::text::CCursorRange::one(
			egui::text::CCursor::new(cursor),
		)));
	edit.store(ctx, id);
	ctx.memory_mut(|memory| memory.request_focus(id));
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn reply_preview_names_a_user_mentioned_in_the_thread_original() {
		let mut state = test_support::demo_state();
		let thread = state
			.channels
			.iter()
			.find(|channel| channel.kind == 11 && channel.parent_id == state.selected)
			.unwrap()
			.id;
		let Some(Command::ThreadPane { request, .. }) = state.open_thread_pane(thread) else {
			panic!("fixture thread should open in the pane");
		};
		let mut original = test_support::message(81_000, thread);
		let mut mentioned = original.author.clone();
		mentioned.id = Id(81_001);
		mentioned.name = "Synthetic Mention".into();
		let mut participant = test_support::message(81_003, thread);
		participant.author.id = Id(81_004);
		participant.author.name = "Account Name".into();
		participant.author_nick = Some("Thread Nick".into());
		original.content = "Hi <@81001> and <@81004>".into();
		original.mentions = vec![mentioned];
		let mut reply = test_support::message(81_002, thread);
		reply.reply_to = Some(original.id);
		state.apply(client_core::Envelope {
			generation: state.generation,
			event: client_core::Event::ThreadPane {
				thread,
				request,
				result: Ok(vec![original, participant]),
			},
		});
		let ctx = egui::Context::default();
		let mut pane = ThreadPaneUi::default();
		let mut avatars = crate::avatars::Avatars::default();
		let mut timeline = TimelineView::default();
		let output = ctx.run_ui(
			egui::RawInput {
				screen_rect: Some(egui::Rect::from_min_size(
					egui::Pos2::ZERO,
					egui::vec2(400.0, 200.0),
				)),
				..Default::default()
			},
			|ui| pane.reply_preview(ui, &state, &mut avatars, &mut timeline, &reply, thread),
		);
		let labels: Vec<_> = output
			.shapes
			.iter()
			.filter_map(|shape| match &shape.shape {
				egui::Shape::Text(text) => Some(text.galley.text()),
				_ => None,
			})
			.collect();
		assert!(
			labels.contains(&"Hi @Synthetic Mention and @Thread Nick"),
			"{labels:?}"
		);
		output.drop_without_applying_deltas();
	}
}
