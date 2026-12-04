//! Markdown formatting for the composer shortcuts and selection toolbar.
use egui::text::{CCursor, CCursorRange};

pub(crate) const DID_NOT_FIT: &str =
	"Formatting will not fit. Shorten this message or free draft space.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Style {
	Bold,
	Italic,
	Underline,
	Strikethrough,
	Quote,
	Code,
	CodeBlock,
	Spoiler,
}

impl Style {
	fn markers(self) -> (&'static str, &'static str) {
		match self {
			Self::Bold => ("**", "**"),
			Self::Quote => ("> ", ""),
			Self::Italic => ("*", "*"),
			Self::Underline => ("__", "__"),
			Self::Strikethrough => ("~~", "~~"),
			Self::Code => ("`", "`"),
			Self::CodeBlock => ("```\n", "\n```"),
			Self::Spoiler => ("||", "||"),
		}
	}

	/// Consumes the first matching shortcut this frame. Shift combinations are checked first
	/// because a plain `Cmd+letter` match would otherwise also swallow them.
	pub fn consume(ctx: &egui::Context, bindings: &model::Keybinds) -> Option<Self> {
		const SHORTCUTS: [(model::KeybindAction, Style); 7] = [
			(model::KeybindAction::Strikethrough, Style::Strikethrough),
			(model::KeybindAction::CodeBlock, Style::CodeBlock),
			(model::KeybindAction::Spoiler, Style::Spoiler),
			(model::KeybindAction::Bold, Style::Bold),
			(model::KeybindAction::Italic, Style::Italic),
			(model::KeybindAction::Underline, Style::Underline),
			(model::KeybindAction::InlineCode, Style::Code),
		];
		ctx.input_mut(|input| {
			SHORTCUTS
				.iter()
				.find(|(action, _)| {
					bindings
						.chords(*action)
						.any(|chord| crate::keybinds::pressed(input, chord))
				})
				.map(|(_, style)| *style)
		})
	}
}

/// Returns whether a consumed shortcut could update the draft within its budget.
pub(crate) fn shortcut(
	ctx: &egui::Context,
	id: egui::Id,
	bindings: &model::Keybinds,
	draft: &mut String,
	remaining: usize,
	editing: bool,
) -> Option<bool> {
	if !ctx.memory(|m| m.has_focus(id)) {
		return None;
	}
	let style = Style::consume(ctx, bindings)?;
	let mut state = egui::TextEdit::load_state(ctx, id).unwrap_or_default();
	Some(
		match apply(draft, style, state.cursor.char_range(), remaining, editing) {
			Some(range) => {
				state.cursor.set_char_range(Some(range));
				state.store(ctx, id);
				true
			}
			None => false,
		},
	)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn selection(
	ui: &egui::Ui,
	draft: &mut String,
	remaining: usize,
	editing: bool,
	layout: &crate::composer_text::Layout,
	output: &mut egui::text_edit::TextEditOutput,
	clip: egui::Rect,
	suppressed: bool,
) -> Option<bool> {
	let ctx = ui.ctx();
	if ctx.any_popup_open() {
		return None;
	}
	keep_editor_focus(&output.response);
	if suppressed
		|| !output.response.has_focus()
		|| !ctx.input(|i| i.focused && !i.pointer.is_decidedly_dragging())
	{
		return None;
	}
	let range = output.state.cursor.char_range().filter(|r| !r.is_empty())?;
	let anchor = layout.selection_anchor(output, range, clip)?;
	let selected = range.as_sorted_char_range();
	let multiline = draft
		.chars()
		.skip(selected.start.0)
		.take(selected.end.0 - selected.start.0)
		.any(|c| c == '\n');
	let style = toolbar(
		ui,
		output.response.id,
		anchor,
		multiline,
		crate::design::palette(ui),
	)?;
	Some(match apply(draft, style, Some(range), remaining, editing) {
		Some(range) => {
			output.state.cursor.set_char_range(Some(range));
			output.state.clone().store(ctx, output.response.id);
			output.response.request_focus();
			ctx.request_repaint();
			true
		}
		None => false,
	})
}

fn char_to_byte(text: &str, index: usize) -> usize {
	text.char_indices()
		.nth(index)
		.map_or(text.len(), |(byte, _)| byte)
}

/// Wraps the selection (or inserts an empty pair at the caret) and returns the new selection.
/// A selection that is already wrapped, or sits exactly inside the markers, is unwrapped instead.
pub fn apply(
	draft: &mut String,
	style: Style,
	range: Option<CCursorRange>,
	remaining: usize,
	editing: bool,
) -> Option<CCursorRange> {
	let count = draft.chars().count();
	let (start, end) = range.map_or((count, count), |range| {
		let range = range.as_sorted_char_range();
		(range.start.0.min(count), range.end.0.min(count))
	});
	if style == Style::Quote {
		return quote(draft, start, end, remaining, editing);
	}
	let (prefix, suffix) = style.markers();
	let (prefix_len, suffix_len) = (prefix.chars().count(), suffix.chars().count());
	let selected: String = draft.chars().skip(start).take(end - start).collect();

	// Toggle off: `**text**` selected, or `text` selected with the markers just outside.
	if let Some(inner) = selected
		.strip_prefix(prefix)
		.and_then(|rest| rest.strip_suffix(suffix))
		&& !selected.is_empty()
	{
		let inner = inner.to_owned();
		let (from, to) = (char_to_byte(draft, start), char_to_byte(draft, end));
		draft.replace_range(from..to, &inner);
		return Some(CCursorRange::two(
			CCursor::new(start),
			CCursor::new(start + inner.chars().count()),
		));
	}
	if start >= prefix_len && end + suffix_len <= count {
		let before: String = draft
			.chars()
			.skip(start - prefix_len)
			.take(prefix_len)
			.collect();
		let after: String = draft.chars().skip(end).take(suffix_len).collect();
		if before == prefix && after == suffix {
			let from = char_to_byte(draft, start - prefix_len);
			let to = char_to_byte(draft, end + suffix_len);
			draft.replace_range(from..to, &selected);
			return Some(CCursorRange::two(
				CCursor::new(start - prefix_len),
				CCursor::new(end - prefix_len),
			));
		}
	}

	let wrapped = format!("{prefix}{selected}{suffix}");
	let range = Some(CCursorRange::two(CCursor::new(start), CCursor::new(end)));
	crate::emoji_picker::insert(draft, &wrapped, range, remaining, editing)?;
	let inner_start = start + prefix_len;
	Some(CCursorRange::two(
		CCursor::new(inner_start),
		CCursor::new(inner_start + (end - start)),
	))
}

fn quote(
	draft: &mut String,
	start: usize,
	end: usize,
	remaining: usize,
	editing: bool,
) -> Option<CCursorRange> {
	let from = char_to_byte(draft, start);
	let to = char_to_byte(draft, end);
	let line_start = draft[..from].rfind('\n').map_or(0, |index| index + 1);
	// A selection ending at the next line's start does not include that line.
	let last = to - usize::from(to > from && draft.as_bytes()[to - 1] == b'\n');
	let line_end = draft[last..]
		.find('\n')
		.map_or(draft.len(), |index| last + index);
	let lines = &draft[line_start..line_end];
	let marker = Style::Quote.markers().0;
	let unquote = lines.split('\n').all(|line| line.starts_with(marker));
	let mut replacement = String::new();
	for (index, line) in lines.split('\n').enumerate() {
		if index > 0 {
			replacement.push('\n');
		}
		if unquote {
			replacement.push_str(line.strip_prefix(marker).unwrap_or(line));
		} else {
			replacement.push_str(marker);
			replacement.push_str(line);
		}
	}
	let first = draft[..line_start].chars().count();
	let last = first + lines.chars().count();
	let cursor = crate::emoji_picker::insert(
		draft,
		&replacement,
		Some(CCursorRange::two(CCursor::new(first), CCursor::new(last))),
		remaining,
		editing,
	)?;
	Some(CCursorRange::two(CCursor::new(first), CCursor::new(cursor)))
}

fn toolbar_id(composer: egui::Id) -> egui::Id {
	composer.with("markdown-formatting")
}

pub(super) fn keep_editor_focus(response: &egui::Response) {
	let ctx = &response.ctx;
	// egui releases focus on presses outside the editor, including presses on this overlay.
	if response.lost_focus()
		&& let Some(pointer) = ctx.input(|input| {
			let pointer = &input.pointer;
			(pointer.primary_pressed() || pointer.primary_released())
				.then(|| pointer.interact_pos())
				.flatten()
		})
		&& ctx.layer_id_at(pointer)
			== Some(egui::LayerId::new(
				egui::Order::Foreground,
				toolbar_id(response.id),
			)) {
		response.request_focus();
	}
}

pub(super) fn toolbar(
	ui: &egui::Ui,
	id: egui::Id,
	selection: egui::Rect,
	multiline: bool,
	colors: crate::design::Palette,
) -> Option<Style> {
	let ctx = ui.ctx();
	let bounds = ctx.content_rect();
	let above = selection.top() - bounds.top() >= 44.0;
	let (anchor, pivot) = if above {
		(
			selection.center_top() - egui::vec2(0.0, 6.0),
			egui::Align2::CENTER_BOTTOM,
		)
	} else {
		(
			selection.center_bottom() + egui::vec2(0.0, 6.0),
			egui::Align2::CENTER_TOP,
		)
	};
	let code = if multiline {
		Style::CodeBlock
	} else {
		Style::Code
	};
	egui::Area::new(toolbar_id(id))
		.kind(egui::UiKind::Popup)
		.order(egui::Order::Foreground)
		.fixed_pos(anchor)
		.pivot(pivot)
		.constrain_to(bounds)
		.show(ctx, |ui| {
			egui::Frame::new()
				.fill(colors.sidebar)
				.stroke(egui::Stroke::new(1.0, colors.border))
				.corner_radius(8)
				.inner_margin(4)
				.show(ui, |ui| {
					ui.horizontal(|ui| {
						ui.spacing_mut().item_spacing.x = 2.0;
						let mut picked = None;
						for (style, label, tooltip) in [
							(
								Style::Bold,
								egui::RichText::new("B").strong(),
								"composer-format-bold",
							),
							(
								Style::Italic,
								egui::RichText::new("I").italics(),
								"composer-format-italic",
							),
							(
								Style::Underline,
								egui::RichText::new("U").underline(),
								"composer-format-underline",
							),
							(
								Style::Strikethrough,
								egui::RichText::new("S").strikethrough(),
								"composer-format-strike",
							),
							(
								Style::Quote,
								egui::RichText::new("❞"),
								"composer-format-quote",
							),
							(
								code,
								egui::RichText::new("‹›").monospace(),
								if multiline {
									"composer-format-code-block"
								} else {
									"composer-format-code"
								},
							),
							(
								Style::Spoiler,
								egui::RichText::new("◉"),
								"composer-format-spoiler",
							),
						] {
							let tooltip = crate::i18n::translate(tooltip);
							let response = ui
								.add(
									egui::Button::new(label.size(16.0).color(colors.text))
										.min_size(egui::vec2(26.0, 28.0))
										.frame_when_inactive(false)
										.sense(egui::Sense::CLICK),
								)
								.on_hover_text(&tooltip);
							response.widget_info(|| {
								egui::WidgetInfo::labeled(egui::Role::Button, true, &tooltip)
							});
							if response.clicked() {
								picked = Some(style);
							}
						}
						picked
					})
					.inner
				})
				.inner
		})
		.inner
}

#[cfg(test)]
mod tests {
	use super::*;

	fn selection(start: usize, end: usize) -> Option<CCursorRange> {
		Some(CCursorRange::two(CCursor::new(start), CCursor::new(end)))
	}

	#[test]
	fn wrapping_toggles_and_keeps_the_inner_selection() {
		let mut draft = "say hi there".to_owned();
		let range = apply(&mut draft, Style::Bold, selection(4, 6), 100, true).unwrap();
		assert_eq!(draft, "say **hi** there");
		assert_eq!(range.as_sorted_char_range().start.0, 6);
		assert_eq!(range.as_sorted_char_range().end.0, 8);
		let range = apply(&mut draft, Style::Bold, Some(range), 100, true).unwrap();
		assert_eq!(draft, "say hi there");
		assert_eq!(range.as_sorted_char_range().start.0, 4);
		assert_eq!(range.as_sorted_char_range().end.0, 6);
		let mut draft = "**hi**".to_owned();
		assert!(apply(&mut draft, Style::Bold, selection(0, 6), 100, true).is_some());
		assert_eq!(draft, "hi");
	}

	#[test]
	fn empty_caret_inserts_markers_and_code_blocks_span_lines() {
		let mut draft = "ab".to_owned();
		let range = apply(&mut draft, Style::Italic, selection(1, 1), 100, true).unwrap();
		assert_eq!(draft, "a**b");
		assert!(range.is_empty());
		assert_eq!(range.primary.index.0, 2);
		let mut draft = "console.log(\"hi\")".to_owned();
		let end = draft.chars().count();
		let range = apply(&mut draft, Style::CodeBlock, selection(0, end), 100, true).unwrap();
		assert_eq!(draft, "```\nconsole.log(\"hi\")\n```");
		assert_eq!(range.as_sorted_char_range().start.0, 4);
		assert_eq!(range.as_sorted_char_range().end.0, 4 + end);
	}

	#[test]
	fn quiet_formatting_fits_full_payload_but_literal_edits_keep_their_limit() {
		let mut quiet = format!("@silent {}", "x".repeat(client_core::MAX_CONTENT - 4));
		let end = quiet.chars().count();
		assert!(apply(&mut quiet, Style::Bold, selection(end - 1, end), 64, false).is_some());
		assert!(model::message_options::valid(
			&quiet,
			client_core::MAX_CONTENT,
			false
		));
		assert_eq!(quiet.chars().count(), client_core::MAX_CONTENT + 8);
		let mut literal = format!("@silent {}", "x".repeat(client_core::MAX_CONTENT - 8));
		let original = literal.clone();
		let end = literal.chars().count();
		assert!(apply(&mut literal, Style::Bold, selection(end - 1, end), 64, true).is_none());
		assert_eq!(literal, original);
	}

	#[test]
	fn quotes_only_selected_lines_and_toggles_with_unicode() {
		let mut draft = "before\nTiếng Việt\n🙂 next\nafter".to_owned();
		let range = apply(&mut draft, Style::Quote, selection(8, 20), 64, true).unwrap();
		assert_eq!(draft, "before\n> Tiếng Việt\n> 🙂 next\nafter");
		assert!(apply(&mut draft, Style::Quote, Some(range), 0, true).is_some());
		assert_eq!(draft, "before\nTiếng Việt\n🙂 next\nafter");
	}

	#[test]
	fn budget_overflow_leaves_the_draft_unchanged() {
		let mut draft = "x".to_owned();
		draft.shrink_to_fit();
		assert!(apply(&mut draft, Style::Bold, selection(0, 1), 0, true).is_none());
		assert_eq!(draft, "x");
	}
}
