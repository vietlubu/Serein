//! Forum post menus share the bounded channel action worker and local favorites.
use crate::{channel_menu::row, design, dialog, shortcuts::ShortcutView, user_menu};
use client_core::{
	Command, State,
	channel_actions::{Action, Mute, PostSettings},
};
use model::{Channel, Id, Shortcut};

enum Intent {
	Read,
	Write(Action),
	Edit,
	Delete,
}

struct Editor {
	channel: Id,
	before: PostSettings,
	draft: PostSettings,
	delete: bool,
	/// Opened as the settings layer; cancelling a delete returns there.
	settings: bool,
	submitted: bool,
}

#[derive(Default)]
pub(super) struct PostMenu {
	pub shortcut_requested: Option<crate::shortcuts::Intent>,
	/// The thread whose "Open in Full View" was chosen.
	pub full_view_requested: Option<Id>,
	/// The thread whose Search (false) or Pins (true) was chosen.
	pub search_requested: Option<(Id, bool)>,
	requested: Option<(Id, Intent)>,
	load: Option<Id>,
	opened: Option<egui::Id>,
	editor: Option<Editor>,
	feedback: Option<Id>,
	failure: Option<Id>,
	/// A post whose tag change is in flight; its details reload if the change cleared them.
	retagged: Option<Id>,
	generation: u64,
}

impl PostMenu {
	/// Shows the context menu of a forum post or thread, including plugin channel actions.
	pub fn context(
		&mut self,
		response: &egui::Response,
		state: &State,
		post: &Channel,
		view: ShortcutView<'_>,
	) {
		self.sync_generation(state);
		let id = response.id.with(("post-menu", state.generation));
		let shown = user_menu::popup(response, id)
			.frame(frame(&response.ctx))
			.show(|ui| self.menu(ui, state, post, view, id, false));
		if shown.is_none() && self.opened == Some(id) {
			self.opened = None;
		}
	}

	/// The `…` button of a thread header; `pane` adds "Open in Full View" for the peek.
	pub fn dropdown(
		&mut self,
		ui: &mut egui::Ui,
		state: &State,
		post: &Channel,
		view: ShortcutView<'_>,
		pane: bool,
	) {
		self.sync_generation(state);
		let response = crate::icons::button(
			ui,
			crate::icons::Icon::More,
			28.0,
			&crate::i18n::translate("profiles-show-more"),
		);
		let id = response.id.with(("post-menu", state.generation));
		let shown = egui::Popup::menu(&response)
			.id(id)
			.frame(frame(ui.ctx()))
			.show(|ui| self.menu(ui, state, post, view, id, pane));
		if shown.is_none() && self.opened == Some(id) {
			self.opened = None;
		}
	}

	fn sync_generation(&mut self, state: &State) {
		if self.generation != state.generation {
			*self = Self {
				generation: state.generation,
				..Self::default()
			};
		}
	}

	fn menu(
		&mut self,
		ui: &mut egui::Ui,
		state: &State,
		post: &Channel,
		view: ShortcutView<'_>,
		id: egui::Id,
		pane: bool,
	) {
		let colors = design::palette(ui);
		if self.opened != Some(id) {
			self.opened = Some(id);
			self.load = Some(post.id);
		}
		ui.set_width(232.0);
		if pane {
			if row(ui, "post-menu-context-open-in-full-view", true, false).clicked() {
				self.full_view_requested = Some(post.id);
				ui.close();
			}
			ui.separator();
		}
		// Forum posts and text-channel threads share this menu; only the noun differs.
		let noun = noun(state, post.id);
		let available = (state.demo || state.gateway_connected) && !state.channel_action_pending();
		let details = state.post_details(post.id);
		let ready = available && details.is_some() && self.load.is_none();
		let mut intent = None;
		crate::extensions_ui::context_menu_items(
			ui,
			extensions::MenuTarget::Channel {
				channel_id: post.id.to_string(),
				guild_id: post.guild.map(|guild| guild.to_string()),
			},
		);
		if row(
			ui,
			"post-menu-context-mark-as-read",
			state.can_mark_channel_read(post.id),
			false,
		)
		.clicked()
		{
			intent = Some(Intent::Read);
		}
		ui.separator();
		if row(
			ui,
			if view.contains(Shortcut::Favorite, post.id) {
				"post-menu-context-remove-from-favorites"
			} else {
				"post-menu-context-add-to-favorites"
			},
			view.available() && state.channel(post.id).is_some(),
			false,
		)
		.on_hover_text(crate::i18n::translate(
			"post-menu-context-favorites-are-saved-on-this-device",
		))
		.clicked()
		{
			self.shortcut_requested = Some(view.toggle(Shortcut::Favorite, post.id));
			ui.close();
		}
		ui.separator();
		let followed = details.is_some_and(|d| d.followed);
		if row(
			ui,
			&if followed {
				noun_action(
					noun,
					"post-menu-context-unfollow-post",
					"post-menu-context-unfollow-thread",
				)
			} else {
				noun_action(
					noun,
					"post-menu-context-follow-post",
					"post-menu-context-follow-thread",
				)
			},
			ready && details.is_some_and(|d| !d.archived),
			false,
		)
		.clicked()
		{
			intent = Some(Intent::Write(Action::PostFollow(!followed)));
		}
		let archived = details.is_some_and(|d| d.archived);
		let locked = details.is_some_and(|d| d.locked);
		if state.can_edit_post(post.id)
			&& row(
				ui,
				&if archived {
					noun_action(
						noun,
						"post-menu-context-open-post",
						"post-menu-context-open-thread",
					)
				} else {
					noun_action(
						noun,
						"post-menu-context-close-post",
						"post-menu-context-close-thread",
					)
				},
				ready && (!archived || !locked || state.can_manage_post(post.id)),
				false,
			)
			.clicked()
		{
			intent = Some(Intent::Write(Action::PostArchive(!archived)));
		}
		if state.can_manage_post(post.id)
			&& row(
				ui,
				&if locked {
					noun_action(
						noun,
						"post-menu-context-unlock-post",
						"post-menu-context-unlock-thread",
					)
				} else {
					noun_action(
						noun,
						"post-menu-context-lock-post",
						"post-menu-context-lock-thread",
					)
				},
				ready,
				false,
			)
			.clicked()
		{
			intent = Some(Intent::Write(Action::PostLock(!locked)));
		}
		if state.can_edit_post(post.id)
			&& row(
				ui,
				&noun_action(
					noun,
					"post-menu-context-edit-post",
					"post-menu-context-edit-thread",
				),
				ready,
				false,
			)
			.clicked()
		{
			intent = Some(Intent::Edit);
		}
		if row(ui, "post-menu-context-search", true, false).clicked() {
			self.search_requested = Some((post.id, false));
			ui.close();
		}
		if row(ui, "post-menu-context-pins", true, false).clicked() {
			self.search_requested = Some((post.id, true));
			ui.close();
		}
		if let Some((tag, on)) = tags_menu(ui, state, post.id, available) {
			intent = Some(Intent::Write(Action::PostTag(tag, on)));
		}
		if row(ui, "post-menu-context-copy-link", true, false).clicked() {
			if let Some(guild) = post.guild {
				ui.ctx()
					.copy_text(format!("https://discord.com/channels/{guild}/{}", post.id));
			}
			ui.close();
		}
		ui.separator();
		ui.add_enabled_ui(ready && followed, |ui| {
			let unmute = noun_action(
				noun,
				"post-menu-context-unmute-post",
				"post-menu-context-unmute-thread",
			);
			if details.is_some_and(|d| d.muted) && row(ui, &unmute, true, false).clicked() {
				intent = Some(Intent::Write(Action::PostMute(Mute::Unmute)));
			}
			let mute = noun_action(
				noun,
				"post-menu-context-mute-post",
				"post-menu-context-mute-thread",
			);
			ui.menu_button(mute, |ui| {
				// `row` fills the available width, and a submenu has no width limit.
				ui.set_width(232.0);
				for (label, mute) in [
					(
						"channel-menu-report-capacity-for-15-minutes",
						Mute::For(900),
					),
					("channel-menu-report-capacity-for-1-hour", Mute::For(3600)),
					("channel-menu-report-capacity-for-3-hours", Mute::For(10800)),
					("channel-menu-report-capacity-for-8-hours", Mute::For(28800)),
					(
						"channel-menu-report-capacity-for-24-hours",
						Mute::For(86400),
					),
					(
						"channel-menu-context-until-i-turn-it-back-on",
						Mute::Forever,
					),
				] {
					if row(ui, label, true, false).clicked() {
						intent = Some(Intent::Write(Action::PostMute(mute)));
					}
				}
			});
			ui.menu_button(
				crate::i18n::translate("post-menu-context-notification-settings"),
				|ui| {
					for (level, label) in [
						(0, "channel-menu-report-capacity-all-messages"),
						(1, "channel-menu-report-capacity-only-mentions"),
						(2, "channel-menu-report-capacity-nothing"),
						(3, "profile-edit-form-use-default"),
					] {
						if ui
							.selectable_label(
								details.is_some_and(|d| d.level == level),
								crate::i18n::translate_if_key(label),
							)
							.clicked()
						{
							intent = Some(Intent::Write(Action::PostNotifications(level)));
						}
					}
				},
			);
		})
		.response
		.on_disabled_hover_text(noun_action(
			noun,
			"post-menu-context-follow-this-post-to-change-its-notifications",
			"post-menu-context-follow-this-thread-to-change-its-notifications",
		));
		if state.can_manage_post(post.id) {
			ui.separator();
			let pinned = details.is_some_and(|d| d.pinned);
			if row(
				ui,
				&if pinned {
					noun_action(
						noun,
						"post-menu-context-unpin-post",
						"post-menu-context-unpin-thread",
					)
				} else {
					noun_action(
						noun,
						"post-menu-context-pin-post",
						"post-menu-context-pin-thread",
					)
				},
				ready,
				false,
			)
			.clicked()
			{
				intent = Some(Intent::Write(Action::PostPin(!pinned)));
			}
			if row(
				ui,
				&noun_action(
					noun,
					"post-menu-context-delete-post",
					"post-menu-context-delete-thread",
				),
				ready,
				true,
			)
			.clicked()
			{
				intent = Some(Intent::Delete);
			}
		}
		crate::extensions_ui::context_menu_bottom(
			ui,
			&[extensions::MenuTarget::Channel {
				channel_id: post.id.to_string(),
				guild_id: post.guild.map(|guild| guild.to_string()),
			}],
		);
		ui.separator();
		if row(ui, "post-menu-context-copy-thread-id", true, false).clicked() {
			ui.ctx().copy_text(post.id.to_string());
			ui.close();
		}
		if self.load.is_some() || state.channel_action_pending() {
			ui.label(format!(
				"{} {} {}…",
				crate::i18n::translate("post-menu-context-loading"),
				crate::i18n::translate_if_key(noun).to_lowercase(),
				crate::i18n::translate("post-menu-context-settings")
			));
		} else if let Some(error) = state
			.channel_action_status(post.id)
			.filter(|_| !state.channel_action_succeeded(post.id))
		{
			ui.colored_label(colors.danger, error);
			if ui
				.button(crate::i18n::translate("post-menu-context-retry"))
				.clicked()
			{
				self.load = Some(post.id);
			}
		}
		if let Some(intent) = intent {
			if !matches!(intent, Intent::Write(Action::PostTag(..))) {
				ui.close();
			}
			self.requested = Some((post.id, intent));
		}
	}

	pub fn show(
		&mut self,
		ctx: &egui::Context,
		state: &mut State,
		guild: Option<Id>,
		commands: &mut Vec<Command>,
	) {
		if self.generation != state.generation {
			*self = Self {
				generation: state.generation,
				..Self::default()
			};
			return;
		}
		if let Some(id) = self.retagged
			&& !state.channel_action_pending()
		{
			self.retagged = None;
			if state.post_details(id).is_none() && state.channel_action_succeeded(id) {
				self.load = Some(id);
			}
		}
		if let Some(id) = self.load
			&& !state.channel_action_pending()
		{
			self.load = None;
			if state.channel(id).is_none() {
				let _ = state.admit_archived_thread(id);
			}
			if state.channel(id).is_some_and(|c| c.guild == guild)
				&& let Some(command) = state.request_channel_action(id, Action::PostLoad)
			{
				commands.push(command);
			}
		}
		if let Some((id, intent)) = self.requested.take()
			&& let Some(post) = state.channel(id).filter(|c| c.guild == guild)
		{
			match intent {
				Intent::Read => {
					if let Some(command) = state.prepare_mark_channel_read(id) {
						commands.push(command);
					}
				}
				Intent::Write(action) => {
					let on_fail = matches!(
						action,
						Action::PostMute(_) | Action::PostNotifications(_) | Action::PostTag(..)
					);
					let retag = matches!(action, Action::PostTag(..));
					if let Some(command) = state.request_channel_action(id, action) {
						commands.push(command);
						if retag {
							self.retagged = Some(id);
						}
						if on_fail {
							self.failure = Some(id);
						} else {
							self.feedback = Some(id);
						}
					} else {
						self.feedback = Some(id);
					}
				}
				Intent::Edit | Intent::Delete => {
					// Both menu rows wait for the loaded details.
					if let Some(details) = state.post_details(id) {
						let before = PostSettings {
							name: post.name.clone(),
							slowmode: u32::from(post.slowmode),
							hide_after: details.hide_after,
							spoiler: details.spoiler,
						};
						self.editor = Some(Editor {
							channel: id,
							draft: before.clone(),
							before,
							delete: matches!(intent, Intent::Delete),
							settings: matches!(intent, Intent::Edit),
							submitted: false,
						});
						state.clear_channel_action_result(id);
					}
				}
			}
		}
		if let Some(id) = self.failure.take() {
			if state.channel_action_pending() {
				self.failure = Some(id);
			} else if !state.channel_action_succeeded(id)
				&& state.channel_action_status(id).is_some()
			{
				self.feedback = Some(id);
			}
		}
		if let Some(id) = self.feedback {
			if state.channel_action_succeeded(id)
				|| state.channel(id).is_none_or(|c| c.guild != guild)
			{
				self.feedback = None;
			} else if !state.channel_action_pending() {
				let title = noun_action(
					noun(state, id),
					"post-menu-post-action-failed",
					"post-menu-thread-action-failed",
				);
				let result = dialog::Dialog::new("post-action-error", &title)
					.width(380.0)
					.show(ctx, |d| {
						d.content(|ui| {
							dialog::notice(
								ui,
								dialog::Level::Error,
								state
									.channel_action_status(id)
									.unwrap_or("post-menu-show-the-action-could-not-be-started"),
							)
						});
						let mut close = false;
						d.footer(|ui| {
							close = dialog::action(
								ui,
								"post-menu-show-dismiss",
								dialog::Action::Primary,
							)
							.clicked();
						});
						close
					});
				if result.inner || result.close {
					self.feedback = None;
				}
			}
		}
		let Some(editor) = &mut self.editor else {
			return;
		};
		let ch = editor.channel;
		if state.channel(ch).is_none_or(|c| c.guild != guild) {
			self.editor = None;
			return;
		}
		if editor.submitted && state.channel_action_succeeded(ch) {
			if editor.delete {
				self.editor = None;
				return;
			}
			// Like Discord, a saved settings layer stays open.
			editor.before.clone_from(&editor.draft);
			editor.submitted = false;
			state.clear_channel_action_result(ch);
		}
		let noun = noun(state, ch);
		let pending = state.channel_action_pending();
		let online = state.demo || state.gateway_connected;
		if editor.delete {
			let allowed = state.can_manage_post(ch);
			let delete_label = format!(
				"{} {}",
				crate::i18n::translate("post-menu-show-delete"),
				crate::i18n::translate_if_key(noun)
			);
			let title = format!("{delete_label}?");
			let mut close = false;
			let result = dialog::Dialog::new(("post-editor", self.generation), &title)
				.width(420.0)
				.danger()
				.show(ctx, |d| {
					d.content(|ui| {
						ui.label(format!(
							"{} {}? {}",
							crate::i18n::translate("post-menu-show-delete"),
							editor.before.name,
							crate::i18n::translate(
								"post-menu-show-its-messages-will-be-permanently-deleted-this-cannot-be-undone"
							)
						));
						if !allowed {
							dialog::notice(
								ui,
								dialog::Level::Warning,
								"post-menu-show-you-no-longer-have-permission-to-change-this-conversation",
							);
						}
						if let Some(error) = state
							.channel_action_status(ch)
							.filter(|_| !state.channel_action_succeeded(ch))
						{
							dialog::notice(ui, dialog::Level::Error, error);
						}
					});
					d.footer(|ui| {
						ui.add_enabled_ui(allowed && !pending && online, |ui| {
							if dialog::action(ui, &delete_label, dialog::Action::Danger).clicked()
								&& let Some(command) =
									state.request_channel_action(ch, Action::Delete)
							{
								commands.push(command);
								editor.submitted = true;
							}
						});
						close =
							dialog::action(ui, "post-menu-show-cancel", dialog::Action::Neutral)
								.clicked();
					});
				});
			if close || result.close {
				if editor.settings {
					editor.delete = false;
				} else {
					if editor.submitted {
						self.feedback = Some(ch);
					}
					self.editor = None;
				}
			}
			return;
		}
		let allowed = state.can_edit_post(ch);
		let manage = state.can_manage_post(ch);
		let mut delete = false;
		let close = dialog::SettingsShell::new(("post-settings", self.generation))
			.save_bar(editor.draft != editor.before || editor.submitted && pending)
			.show(ctx, |ui, region| match region {
				dialog::ShellRegion::Navigation { compact } => {
					if !compact {
						ui.add(
							egui::Label::new(design::eyebrow(
								ui,
								&editor.before.name,
								design::palette(ui).muted,
							))
							.truncate(),
						);
						ui.add_space(12.0);
						crate::settings::nav_item(ui, "channel-menu-editor-overview", true);
						ui.add_space(16.0);
						ui.separator();
						ui.add_space(12.0);
					}
					if manage {
						delete |= ui
							.add_enabled_ui(!pending, |ui| {
								dialog::danger_nav_item(
									ui,
									&noun_action(
										noun,
										"post-menu-context-delete-post",
										"post-menu-context-delete-thread",
									),
								)
							})
							.inner
							.clicked();
					}
				}
				dialog::ShellRegion::SaveBar => {
					dialog::save_bar_frame(ctx).show(ui, |ui| {
						let can_save = allowed
							&& online
							&& !pending
							&& editor.draft != editor.before
							&& editor.draft.valid();
						let (save, reset) = design::save_bar(
							ui,
							(editor.submitted && pending)
								.then_some("server-settings-save-bar-saving-changes"),
							can_save,
							!pending,
						);
						if reset {
							editor.draft.clone_from(&editor.before);
						}
						if save
							&& let Some(command) = state.request_channel_action(
								ch,
								Action::PostEdit {
									before: editor.before.clone(),
									after: editor.draft.clone(),
								},
							) {
							commands.push(command);
							editor.submitted = true;
						}
					});
				}
				dialog::ShellRegion::Body => {
					dialog::settings_page(ui, "post-settings-page", |ui| {
						ui.spacing_mut().item_spacing.y = 10.0;
						design::page_title(ui, "channel-menu-editor-overview");
						if !allowed {
							dialog::notice(
								ui,
								dialog::Level::Warning,
								"post-menu-show-you-no-longer-have-permission-to-change-this-conversation",
							);
						}
						ui.add_enabled_ui(allowed && !pending && online, |ui| {
							let label = dialog::label(
								ui,
								&noun_action(
									noun,
									"post-menu-settings-post-name",
									"post-menu-settings-thread-name",
								),
							);
							if dialog::input(
								ui,
								egui::TextEdit::singleline(&mut editor.draft.name)
									.align(egui::Align2::LEFT_CENTER)
									.char_limit(100),
							)
							.labelled_by(label.id)
							.changed()
							{
								editor.draft.name.shrink_to_fit();
							}
							ui.add_space(14.0);
							ui.add_enabled_ui(manage, |ui| {
								dialog::label(ui, "channel-menu-overview-slowmode");
								crate::forum_settings::slowmode(
									ui,
									"post-slowmode",
									&mut editor.draft.slowmode,
								);
								dialog::hint(ui, "post-menu-settings-slowmode-hint");
								ui.add_space(14.0);
								dialog::label(ui, "forum-settings-show-hide-after-inactivity");
								crate::forum_settings::hide_after(
									ui,
									"post-hide-after",
									&mut editor.draft.hide_after,
								);
								dialog::hint(ui, "post-menu-settings-hide-after-hint");
								ui.add_space(6.0);
								design::switch(
									ui,
									"post-menu-settings-spoiler-channel",
									Some("post-menu-settings-spoiler-channel-detail"),
									&mut editor.draft.spoiler,
								);
							});
						});
						if let Some(error) = state
							.channel_action_status(ch)
							.filter(|_| !state.channel_action_succeeded(ch))
						{
							dialog::notice(ui, dialog::Level::Error, error);
						}
						if state.demo {
							dialog::hint(ui, "channel-menu-show-offline-preview-no-server-changes");
						}
					});
				}
			});
		if delete {
			// A stale save error does not belong to the delete confirmation.
			editor.delete = true;
			editor.submitted = false;
			state.clear_channel_action_result(ch);
		} else if close {
			if editor.submitted {
				self.feedback = Some(ch);
			}
			self.editor = None;
		}
	}
}

/// Toggles the tags a forum offers on one of its posts; returns the tag toggled this frame.
fn tags_menu(ui: &mut egui::Ui, state: &State, post: Id, available: bool) -> Option<(Id, bool)> {
	// Archived cards hand over a page copy; the live channel has the latest tags.
	let channel = state.channel(post)?;
	let forum = channel.parent_id?;
	let offered = state.forum_tags(forum);
	if offered.is_empty() || !state.is_forum_post(post) || !state.can_edit_post(post) {
		return None;
	}
	let applied: &[Id] = channel.tags.as_deref().map_or(&[], |tags| &tags.applied);
	let mut picked = None;
	// Stays open while tags are toggled, like the member roles menu.
	egui::containers::menu::SubMenuButton::new(crate::i18n::translate(
		"post-menu-context-edit-tags",
	))
	.config(
		egui::containers::menu::MenuConfig::find(ui)
			.close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside),
	)
	.ui(ui, |ui| {
		ui.set_min_width(180.0);
		egui::ScrollArea::vertical()
			.max_height(320.0)
			.show(ui, |ui| {
				for tag in offered {
					let on = applied.contains(&tag.id);
					let allowed = available && state.can_toggle_post_tag(post, tag.id, !on);
					let label = match (&tag.emoji_id, &tag.emoji_name) {
						(None, Some(emoji)) => format!("{emoji} {}", tag.name),
						_ => tag.name.clone(),
					};
					let mut checked = on;
					let response =
						ui.add_enabled(allowed, egui::Checkbox::new(&mut checked, label));
					let response = if tag.moderated && !state.can_apply_tag(forum, tag) {
						response.on_disabled_hover_text(crate::i18n::translate(
							"forum-post-tags-only-moderators-can-apply-this-tag",
						))
					} else {
						response
					};
					if response.clicked() {
						picked = Some((tag.id, !on));
					}
				}
			});
	});
	picked
}

fn frame(ctx: &egui::Context) -> egui::Frame {
	egui::Frame::popup(&ctx.style_of(ctx.theme()))
		.fill(design::palette_for(ctx).chat)
		.inner_margin(8)
		.corner_radius(8)
}

/// "Post" inside a forum, "Thread" anywhere else; both use the same bounded channel actions.
fn noun(state: &State, channel: Id) -> &'static str {
	if state.is_forum_post(channel) {
		"post-menu-noun-post"
	} else {
		"post-menu-noun-thread"
	}
}

fn noun_action(noun: &str, post: &str, thread: &str) -> String {
	crate::i18n::translate_if_key(if noun == "post-menu-noun-post" {
		post
	} else {
		thread
	})
}
