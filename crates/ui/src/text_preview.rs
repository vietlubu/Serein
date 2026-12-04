//! Full-window preview of received text, code and Markdown attachments. The desktop fetches,
//! parses and rasterizes off the UI thread; this module only holds bounded, ready-to-draw data.

use crate::attachments::{FileKind, file_kind};
use crate::highlight::{Language, Segment, Token};
use crate::icons::Icon;
use egui::text::{LayoutJob, TextFormat};
use egui::{Color32, FontId, Rect, RichText, Sense, Stroke};
use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use std::borrow::Cow;

pub const MAX_PREVIEW_BYTES: u64 = 512 * 1024;
pub const MAX_DIAGRAMS: usize = 16;
pub const MAX_DIAGRAM_SOURCE: usize = 16 * 1024;
const MAX_BLOCKS: usize = 4096;
/// Per block; extra text is appended to the last span.
const MAX_SPANS: usize = 1024;
const MAX_TABLE_ROWS: usize = 512;
const MAX_TABLE_COLUMNS: usize = 32;
/// List and quote nesting used for layout (clamped).
const MAX_DEPTH: usize = 8;
/// Bytes shown per raw line, then " …".
const MAX_LINE_DISPLAY: usize = 4096;

fn extension(filename: &str) -> String {
	filename
		.rsplit_once('.')
		.map(|(_, extension)| extension.to_ascii_lowercase())
		.unwrap_or_default()
}

/// Text or code that fits the in-memory preview limit. Office formats `file_kind` calls text
/// are binary and excluded.
pub fn previewable(attachment: &model::Attachment) -> bool {
	matches!(
		file_kind(&attachment.filename, attachment.content_type.as_deref()),
		FileKind::Text | FileKind::Code
	) && !matches!(
		extension(&attachment.filename).as_str(),
		"doc" | "docx" | "odt" | "rtf"
	) && (1..=MAX_PREVIEW_BYTES).contains(&attachment.size)
}

enum Format {
	Markdown,
	Code(Option<Language>),
	Plain,
}

pub struct Document {
	format: Format,
	text: String,
	/// Byte offset of each line start; never empty.
	lines: Vec<u32>,
	segments: Vec<Segment>,
	blocks: Vec<Block>,
	diagrams: Vec<String>,
	truncated: bool,
}

impl Document {
	pub fn diagram_sources(&self) -> &[String] {
		&self.diagrams
	}
}

pub struct RenderedDiagram {
	pub image: egui::ColorImage,
	/// Display size in points.
	pub size: egui::Vec2,
}

pub struct Rendered {
	pub document: Document,
	pub diagrams: Vec<Result<RenderedDiagram, String>>,
}

struct Block {
	quote: u8,
	list: u8,
	marker: Option<ListMarker>,
	kind: BlockKind,
}

enum ListMarker {
	Text(String),
	Task(bool),
}

enum BlockKind {
	Heading(u8, Vec<Span>),
	Paragraph(Vec<Span>),
	Code {
		tag: String,
		language: Option<Language>,
		code: String,
		segments: Vec<Segment>,
	},
	Diagram(usize),
	Table {
		header: Vec<Vec<Span>>,
		rows: Vec<Vec<Vec<Span>>>,
	},
	Rule,
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
struct SpanStyle {
	strong: bool,
	emphasis: bool,
	strike: bool,
	code: bool,
	image: bool,
}

struct Span {
	text: String,
	style: SpanStyle,
	link: Option<String>,
}

pub fn parse(filename: &str, bytes: &[u8]) -> Result<Document, &'static str> {
	if bytes.contains(&0) {
		return Err("This file is not text");
	}
	let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
	// egui has no tab stops.
	let text = String::from_utf8_lossy(bytes)
		.replace("\r\n", "\n")
		.replace('\t', "    ");
	let extension = extension(filename);
	let format = match extension.as_str() {
		"md" | "markdown" => Format::Markdown,
		_ if file_kind(filename, None) == FileKind::Code => {
			Format::Code(Language::from_tag(&extension))
		}
		_ => Format::Plain,
	};
	let lines = std::iter::once(0)
		.chain(
			text.match_indices('\n')
				.map(|(index, _)| index as u32 + 1)
				.filter(|start| (*start as usize) < text.len()),
		)
		.collect();
	let segments = match format {
		Format::Code(Some(language)) => crate::highlight::tokenize(language, &text),
		_ => Vec::new(),
	};
	let mut document = Document {
		format,
		text,
		lines,
		segments,
		blocks: Vec::new(),
		diagrams: Vec::new(),
		truncated: false,
	};
	if matches!(document.format, Format::Markdown) {
		let mut builder = Builder::default();
		let options =
			Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
		let markdown = join_spaced_tables(&document.text, options);
		for event in Parser::new_ext(&markdown, options) {
			if !builder.event(event) {
				break;
			}
		}
		document.blocks = builder.blocks;
		document.diagrams = builder.diagrams;
		document.truncated = builder.truncated;
	}
	Ok(document)
}

/// Join blank lines inside an explicitly pipe-delimited table. Keep the source tab verbatim.
fn join_spaced_tables(source: &str, options: Options) -> Cow<'_, str> {
	let mut offset = 0;
	let lines: Vec<_> = source
		.split_inclusive('\n')
		.map(|line| {
			let start = offset;
			offset += line.len();
			(start, line)
		})
		.filter(|(_, line)| !line.trim().is_empty())
		.collect();
	if !lines.windows(2).any(|pair| {
		pair[0].1.starts_with('|')
			&& pair[1].1.starts_with('|')
			&& pair[0].0 + pair[0].1.len() < pair[1].0
	}) {
		return Cow::Borrowed(source);
	}

	let protected: Vec<_> = Parser::new_ext(source, options)
		.into_offset_iter()
		.filter_map(|(event, range)| {
			matches!(event, Event::Start(Tag::CodeBlock(_) | Tag::HtmlBlock)).then_some(range)
		})
		.collect();
	let row = |(start, line): (usize, &str)| {
		let index = protected.partition_point(|range| range.end <= start);
		if protected
			.get(index)
			.is_some_and(|range| range.contains(&start))
		{
			return None;
		}
		let content = line.trim_end().strip_prefix('|')?.strip_suffix('|')?;
		let columns = 1 + content
			.match_indices('|')
			.filter(|(index, _)| {
				content.as_bytes()[..*index]
					.iter()
					.rev()
					.take_while(|&&b| b == b'\\')
					.count()
					% 2
					== 0
			})
			.count();
		let delimiter = content.split('|').all(|cell| {
			let cell = cell.trim();
			let cell = cell.strip_prefix(':').unwrap_or(cell);
			let cell = cell.strip_suffix(':').unwrap_or(cell);
			!cell.is_empty() && cell.bytes().all(|b| b == b'-')
		});
		Some((columns, delimiter))
	};
	let mut cuts = Vec::new();
	let mut index = 0;
	while index + 1 < lines.len() {
		let (Some((columns, false)), Some((delimiter_columns, true))) =
			(row(lines[index]), row(lines[index + 1]))
		else {
			index += 1;
			continue;
		};
		if columns != delimiter_columns {
			index += 1;
			continue;
		}
		let start = index;
		index += 2;
		while index < lines.len()
			&& row(lines[index]) == Some((columns, false))
			// A header followed by its own separator belongs to a new table.
			&& lines.get(index + 1).copied().and_then(row) != Some((columns, true))
		{
			index += 1;
		}
		for pair in lines[start..index].windows(2) {
			let after_row = pair[0].0 + pair[0].1.len();
			if after_row < pair[1].0 {
				cuts.push(after_row..pair[1].0);
			}
		}
	}
	if cuts.is_empty() {
		return Cow::Borrowed(source);
	}
	let mut joined = String::with_capacity(source.len());
	let mut from = 0;
	for cut in cuts {
		joined.push_str(&source[from..cut.start]);
		from = cut.end;
	}
	joined.push_str(&source[from..]);
	Cow::Owned(joined)
}

#[derive(Default)]
struct TableBuilder {
	header: Vec<Vec<Span>>,
	rows: Vec<Vec<Vec<Span>>>,
	row: Vec<Vec<Span>>,
}

#[derive(Default)]
struct Builder {
	blocks: Vec<Block>,
	diagrams: Vec<String>,
	truncated: bool,
	spans: Vec<Span>,
	strong: usize,
	emphasis: usize,
	strike: usize,
	link: Option<String>,
	image: Option<String>,
	quote: usize,
	lists: Vec<Option<u64>>,
	marker: Option<ListMarker>,
	code: Option<(String, String)>,
	table: Option<TableBuilder>,
}

impl Builder {
	/// False once the block cap is reached; the caller stops feeding events.
	fn event(&mut self, event: Event<'_>) -> bool {
		match event {
			Event::Start(tag) => return self.start(tag),
			Event::End(tag) => return self.end(tag),
			Event::Text(text) => {
				if let Some((_, code)) = &mut self.code {
					code.push_str(&text);
				} else if let Some(alt) = &mut self.image {
					alt.push_str(&text);
				} else {
					self.span(&text, SpanStyle::default());
				}
			}
			Event::Code(text) => self.span(
				&text,
				SpanStyle {
					code: true,
					..SpanStyle::default()
				},
			),
			// Inert: shown as text, never interpreted.
			Event::Html(text) | Event::InlineHtml(text) => {
				if let Some((_, code)) = &mut self.code {
					code.push_str(&text);
				} else {
					self.span(&text, SpanStyle::default());
				}
			}
			Event::SoftBreak => self.span(" ", SpanStyle::default()),
			Event::HardBreak => self.span("\n", SpanStyle::default()),
			Event::TaskListMarker(checked) => {
				self.marker = Some(ListMarker::Task(checked));
			}
			Event::Rule => return self.flush() && self.push(BlockKind::Rule),
			_ => {}
		}
		true
	}

	fn start(&mut self, tag: Tag<'_>) -> bool {
		match tag {
			Tag::Strong => self.strong += 1,
			Tag::Emphasis => self.emphasis += 1,
			Tag::Strikethrough => self.strike += 1,
			Tag::Link { dest_url, .. } => self.link = crate::markdown::external_url(&dest_url),
			Tag::Image { .. } => self.image = Some(String::new()),
			Tag::List(start) => {
				let flushed = self.flush();
				self.lists.push(start);
				return flushed;
			}
			Tag::Item => {
				let flushed = self.flush();
				self.marker = self.lists.last_mut().map(|list| {
					ListMarker::Text(match list {
						Some(number) => {
							*number += 1;
							format!("{}.", *number - 1)
						}
						None => "•".into(),
					})
				});
				return flushed;
			}
			Tag::BlockQuote(_) => {
				let flushed = self.flush();
				self.quote += 1;
				return flushed;
			}
			Tag::CodeBlock(kind) => {
				let flushed = self.flush();
				let tag = match kind {
					CodeBlockKind::Fenced(info) => {
						info.split_whitespace().next().unwrap_or("").to_owned()
					}
					CodeBlockKind::Indented => String::new(),
				};
				self.code = Some((tag, String::new()));
				return flushed;
			}
			Tag::Table(_) => {
				let flushed = self.flush();
				self.table = Some(TableBuilder::default());
				return flushed;
			}
			_ => {}
		}
		true
	}

	fn end(&mut self, tag: TagEnd) -> bool {
		match tag {
			TagEnd::Strong => self.strong = self.strong.saturating_sub(1),
			TagEnd::Emphasis => self.emphasis = self.emphasis.saturating_sub(1),
			TagEnd::Strikethrough => self.strike = self.strike.saturating_sub(1),
			TagEnd::Link => self.link = None,
			TagEnd::Image => {
				let alt = self.image.take().unwrap_or_default();
				let alt = if alt.trim().is_empty() {
					crate::i18n::translate("text-preview-viewer-image")
				} else {
					alt
				};
				self.span(
					&format!("[{alt}]"),
					SpanStyle {
						image: true,
						..SpanStyle::default()
					},
				);
			}
			TagEnd::Paragraph | TagEnd::Item | TagEnd::HtmlBlock => return self.flush(),
			TagEnd::Heading(level) => {
				if self.spans.is_empty() {
					return true;
				}
				let spans = std::mem::take(&mut self.spans);
				return self.push(BlockKind::Heading(level as u8, spans));
			}
			TagEnd::List(_) => {
				self.lists.pop();
			}
			TagEnd::BlockQuote(_) => {
				let flushed = self.flush();
				self.quote = self.quote.saturating_sub(1);
				return flushed;
			}
			TagEnd::CodeBlock => {
				let Some((tag, code)) = self.code.take() else {
					return true;
				};
				if tag.eq_ignore_ascii_case("mermaid")
					&& self.diagrams.len() < MAX_DIAGRAMS
					&& code.trim().len() <= MAX_DIAGRAM_SOURCE
				{
					let index = self.diagrams.len();
					let pushed = self.push(BlockKind::Diagram(index));
					if pushed {
						self.diagrams.push(code);
					}
					return pushed;
				}
				let language = Language::from_tag(&tag);
				let segments = language
					.map(|language| crate::highlight::tokenize(language, &code))
					.unwrap_or_default();
				return self.push(BlockKind::Code {
					tag,
					language,
					code,
					segments,
				});
			}
			TagEnd::TableCell => {
				let cell = std::mem::take(&mut self.spans);
				if let Some(table) = &mut self.table
					&& table.row.len() < MAX_TABLE_COLUMNS
				{
					table.row.push(cell);
				}
			}
			TagEnd::TableHead => {
				if let Some(table) = &mut self.table {
					table.header = std::mem::take(&mut table.row);
				}
			}
			TagEnd::TableRow => {
				if let Some(table) = &mut self.table {
					let row = std::mem::take(&mut table.row);
					if table.rows.len() < MAX_TABLE_ROWS {
						table.rows.push(row);
					}
				}
			}
			TagEnd::Table => {
				if let Some(table) = self.table.take() {
					return self.push(BlockKind::Table {
						header: table.header,
						rows: table.rows,
					});
				}
			}
			_ => {}
		}
		true
	}

	fn span(&mut self, text: &str, mut style: SpanStyle) {
		style.strong |= self.strong > 0;
		style.emphasis |= self.emphasis > 0;
		style.strike |= self.strike > 0;
		let full = self.spans.len() >= MAX_SPANS;
		if let Some(last) = self.spans.last_mut()
			&& (full || (last.style == style && last.link == self.link))
		{
			last.text.push_str(text);
			return;
		}
		self.spans.push(Span {
			text: text.to_owned(),
			style,
			link: self.link.clone(),
		});
	}

	/// Pending inline text becomes a paragraph (tight lists have no paragraph events).
	fn flush(&mut self) -> bool {
		if self.spans.is_empty() || self.table.is_some() {
			return true;
		}
		let spans = std::mem::take(&mut self.spans);
		self.push(BlockKind::Paragraph(spans))
	}

	fn push(&mut self, kind: BlockKind) -> bool {
		if self.blocks.len() == MAX_BLOCKS {
			self.truncated = true;
			return false;
		}
		self.blocks.push(Block {
			quote: self.quote.min(MAX_DEPTH) as u8,
			list: self.lists.len().min(MAX_DEPTH) as u8,
			marker: self.marker.take(),
			kind,
		});
		true
	}
}

#[derive(Default)]
pub struct TextPreviewUi {
	pub request: Option<model::Attachment>,
	pub cancel_requested: bool,
	open: Option<Open>,
}

struct Open {
	attachment: model::Attachment,
	state: State,
	source: bool,
	/// Layout width and measured height per rendered block; 0 means not yet measured.
	heights: (f32, Vec<f32>),
}

enum State {
	Loading,
	Ready {
		document: Document,
		diagrams: Vec<DiagramSlot>,
	},
	Failed(String),
}

enum DiagramSlot {
	Pending(egui::ColorImage, egui::Vec2),
	Texture(egui::TextureHandle, egui::Vec2),
	Failed(String),
}

impl TextPreviewUi {
	pub fn open(&mut self, attachment: &model::Attachment) {
		if self
			.open
			.as_ref()
			.is_some_and(|open| matches!(open.state, State::Loading))
		{
			self.cancel_requested = true;
		}
		self.open = Some(Open {
			attachment: attachment.clone(),
			state: State::Loading,
			source: false,
			heights: (0.0, Vec::new()),
		});
		self.request = Some(attachment.clone());
	}

	pub fn finish(&mut self, id: model::Id, result: Result<Rendered, &'static str>) {
		let Some(open) = self
			.open
			.as_mut()
			.filter(|open| open.attachment.id == id && matches!(open.state, State::Loading))
		else {
			return;
		};
		open.state = match result {
			Ok(Rendered { document, diagrams }) => {
				let mut slots: Vec<DiagramSlot> = diagrams
					.into_iter()
					.map(|diagram| match diagram {
						Ok(diagram) => DiagramSlot::Pending(diagram.image, diagram.size),
						Err(error) => DiagramSlot::Failed(error),
					})
					.collect();
				slots.resize_with(document.diagram_sources().len(), || {
					DiagramSlot::Failed("Diagram unavailable".into())
				});
				State::Ready {
					document,
					diagrams: slots,
				}
			}
			Err(error) => State::Failed(error.to_owned()),
		};
	}

	pub fn close(&mut self) {
		if self
			.open
			.as_ref()
			.is_some_and(|open| matches!(open.state, State::Loading))
		{
			self.cancel_requested = true;
		}
		self.open = None;
		self.request = None;
	}

	pub fn is_open(&self) -> bool {
		self.open.is_some()
	}
}

const TOP: f32 = 56.0;
const PANEL: Color32 = Color32::from_rgb(36, 39, 46);
const TEXT: Color32 = Color32::from_gray(234);
const MUTED: Color32 = Color32::from_gray(181);
const BORDER: Color32 = Color32::from_rgb(72, 78, 92);
const CODE: Color32 = Color32::from_rgb(53, 59, 73);

pub fn viewer(
	ui: &mut egui::Ui,
	download: &mut crate::attachments::DownloadUi,
	opening: &mut Option<String>,
	demo: bool,
) {
	let idle = !demo && !download.busy();
	let Some(open) = download.preview.open.as_mut() else {
		return;
	};
	let size = ui.ctx().content_rect().size().max(egui::vec2(1.0, 1.0));
	let mut close = false;
	let mut save = false;
	let modal = egui::Id::unique("text-preview");
	// Same guard as the image viewer: claim the top for the first two frames only, so later
	// dialogs (link confirmations) stay above it.
	let pass = ui.ctx().cumulative_pass_nr();
	let opened = egui::Id::unique("text-preview-opened");
	let first = ui.ctx().data_mut(|data| {
		let (first, last) = data.get_temp::<(u64, u64)>(opened).unwrap_or((pass, pass));
		let first = if pass > last + 1 { pass } else { first };
		data.insert_temp(opened, (first, pass));
		first
	});
	if pass <= first + 1 {
		ui.ctx().memory_mut(|memory| {
			memory
				.areas_mut()
				.move_to_top(egui::LayerId::new(egui::Order::Foreground, modal));
		});
	}
	let overlay = egui::Modal::new(modal)
		.area(egui::Modal::default_area(modal).anchor(egui::Align2::LEFT_TOP, egui::Vec2::ZERO))
		.backdrop_color(Color32::from_black_alpha(110))
		.frame(egui::Frame::NONE)
		.show(ui.ctx(), |ui| {
			ui.set_min_size(size);
			ui.set_max_size(size);
			let mut visuals = egui::Visuals::dark();
			visuals.override_text_color = Some(TEXT);
			visuals.weak_text_color = Some(MUTED);
			visuals.hyperlink_color = Color32::from_rgb(149, 200, 255);
			visuals.code.bg_color = CODE;
			*ui.visuals_mut() = visuals;
			let (full, backdrop) = ui.allocate_exact_size(size, Sense::click());
			let bar = Rect::from_min_size(full.min, egui::vec2(full.width(), TOP));
			ui.painter().rect_filled(bar, 0.0, PANEL);
			let markdown = matches!(
				&open.state,
				State::Ready { document, .. } if matches!(document.format, Format::Markdown)
			);
			ui.scope_builder(
				egui::UiBuilder::new()
					.max_rect(bar.shrink2(egui::vec2(16.0, 8.0)))
					.layout(egui::Layout::right_to_left(egui::Align::Center)),
				|ui| {
					ui.spacing_mut().item_spacing.x = 8.0;
					let (rect, _) = ui.allocate_exact_size(egui::Vec2::splat(40.0), Sense::hover());
					crate::attachments::toolbar_surface(ui, rect);
					close = ui
						.scope_builder(egui::UiBuilder::new().max_rect(rect.shrink(4.0)), |ui| {
							crate::attachments::toolbar_button(ui, Icon::Close, "Close (Esc)")
						})
						.inner
						.clicked();
					let toggle = if markdown {
						2.0 * TOGGLE_WIDTH + 8.0
					} else {
						0.0
					};
					let (group, _) =
						ui.allocate_exact_size(egui::vec2(40.0 + toggle, 40.0), Sense::hover());
					crate::attachments::toolbar_surface(ui, group);
					ui.scope_builder(
						egui::UiBuilder::new()
							.max_rect(group.shrink(4.0))
							.layout(egui::Layout::left_to_right(egui::Align::Center)),
						|ui| {
							ui.spacing_mut().item_spacing.x = 0.0;
							if markdown {
								for (source, key) in [
									(false, "text-preview-viewer-rendered"),
									(true, "text-preview-viewer-source"),
								] {
									let button = egui::Button::selectable(
										open.source == source,
										crate::i18n::translate(key),
									);
									if ui
										.add_sized(egui::vec2(TOGGLE_WIDTH, 32.0), button)
										.clicked()
									{
										open.source = source;
									}
								}
								ui.add_space(8.0);
							}
							save = ui
								.add_enabled_ui(idle, |ui| {
									crate::attachments::toolbar_button(
										ui,
										Icon::Download,
										"Download",
									)
								})
								.inner
								.on_disabled_hover_text(crate::i18n::translate_if_key(if demo {
									"attachments-viewer-downloads-are-disabled-for-synthetic-attachments"
								} else {
									"attachments-viewer-a-download-is-already-active"
								}))
								.clicked();
						},
					);
					ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
						ui.spacing_mut().item_spacing.x = 10.0;
						ui.add(
							egui::Label::new(
								crate::design::medium(ui, &open.attachment.filename, 15.0)
									.color(Color32::WHITE),
							)
							.truncate()
							.selectable(false),
						);
						ui.add(
							egui::Label::new(
								RichText::new(crate::attachments::format_size(
									open.attachment.size,
								))
								.size(13.0)
								.color(MUTED),
							)
							.selectable(false),
						);
					});
				},
			);
			let width = (full.width() - 48.0).clamp(1.0, 880.0);
			let panel = Rect::from_min_size(
				egui::pos2(full.center().x - width / 2.0, full.min.y + TOP),
				egui::vec2(width, (full.height() - TOP - 24.0).max(1.0)),
			);
			// Clicks inside the document must not reach the closing backdrop.
			ui.interact(panel, modal.with("panel"), Sense::click());
			ui.scope_builder(egui::UiBuilder::new().max_rect(panel), |ui| {
				egui::Frame::new()
					.fill(PANEL)
					.stroke(Stroke::new(1.0, BORDER))
					.corner_radius(8)
					.inner_margin(24)
					.show(ui, |ui| {
						ui.set_min_size(ui.available_size());
						content(ui, open, opening);
					});
			});
			if backdrop.clicked() {
				close = true;
			}
		});
	if save {
		download.request = Some(open.attachment.clone());
	}
	if close || overlay.should_close() {
		download.preview.close();
	}
}

const TOGGLE_WIDTH: f32 = 104.0;

fn content(ui: &mut egui::Ui, open: &mut Open, opening: &mut Option<String>) {
	let centered = |ui: &mut egui::Ui, add: &mut dyn FnMut(&mut egui::Ui)| {
		ui.vertical_centered(|ui| {
			ui.add_space((ui.available_height() / 2.0 - 24.0).max(0.0));
			add(ui);
		});
	};
	match &mut open.state {
		State::Loading => centered(ui, &mut |ui| {
			ui.spinner();
			ui.label(
				RichText::new(crate::i18n::translate("text-preview-viewer-loading")).color(MUTED),
			);
		}),
		State::Failed(error) => centered(ui, &mut |ui| {
			ui.label(RichText::new(error.as_str()).color(MUTED));
		}),
		State::Ready { document, diagrams }
			if matches!(document.format, Format::Markdown) && !open.source =>
		{
			let id = open.attachment.id;
			rendered(ui, document, diagrams, &mut open.heights, id, opening);
		}
		State::Ready { document, .. } => raw(ui, document),
	}
}

fn rendered(
	ui: &mut egui::Ui,
	document: &Document,
	diagrams: &mut [DiagramSlot],
	heights: &mut (f32, Vec<f32>),
	id: model::Id,
	opening: &mut Option<String>,
) {
	egui::ScrollArea::vertical()
		.id_salt("text-preview-rendered")
		.auto_shrink(false)
		.show_viewport(ui, |ui, viewport| {
			let width = ui.available_width();
			if heights.0 != width || heights.1.len() != document.blocks.len() {
				*heights = (width, vec![0.0; document.blocks.len()]);
			}
			// Blocks own their spacing so a skipped block advances exactly its measured height.
			ui.spacing_mut().item_spacing.y = 0.0;
			let origin = ui.max_rect().top();
			let visible = viewport.expand2(egui::vec2(0.0, viewport.height()));
			for (index, block) in document.blocks.iter().enumerate() {
				let top = ui.cursor().top();
				let y = top - origin;
				let height = heights.1[index];
				if height > 0.0 && (y + height < visible.min.y || y > visible.max.y) {
					ui.allocate_space(egui::vec2(width, height));
					continue;
				}
				ui.push_id(index, |ui| {
					draw_block(ui, block, index, document, diagrams, id, opening);
				});
				heights.1[index] = ui.cursor().top() - top;
			}
			if document.truncated {
				ui.add_space(8.0);
				ui.label(
					RichText::new(crate::i18n::translate("text-preview-viewer-truncated"))
						.color(MUTED),
				);
			}
		});
}

fn draw_block(
	ui: &mut egui::Ui,
	block: &Block,
	index: usize,
	document: &Document,
	diagrams: &mut [DiagramSlot],
	id: model::Id,
	opening: &mut Option<String>,
) {
	const LIST_INDENT: f32 = 22.0;
	const BODY_SIZE: f32 = 15.0;
	let inset = f32::from(block.quote) * 14.0 + f32::from(block.list) * LIST_INDENT;
	let heading = match block.kind {
		BlockKind::Heading(level, _) => Some(level),
		_ => None,
	};
	let size = heading.map_or(BODY_SIZE, |level| {
		[26.0, 22.0, 18.0, 16.0, 14.0, 13.0][usize::from(level.clamp(1, 6) - 1)]
	});
	if heading.is_some() && index > 0 {
		ui.add_space(12.0);
	}
	let response = ui.horizontal_top(|ui| {
		ui.spacing_mut().item_spacing.x = 0.0;
		if let Some(marker) = &block.marker {
			ui.add_space((inset - LIST_INDENT).max(0.0));
			let label = match marker {
				ListMarker::Text(text) => Some(ui.painter().layout_no_wrap(
					text.clone(),
					FontId::proportional(size),
					MUTED,
				)),
				ListMarker::Task(_) => None,
			};
			let gutter = label
				.as_ref()
				.map_or(LIST_INDENT, |label| LIST_INDENT.max(label.size().x + 5.0));
			ui.allocate_ui_with_layout(
				egui::vec2(gutter, 0.0),
				egui::Layout::top_down(egui::Align::Min),
				|ui| {
					ui.set_width(gutter);
					// Use the same row layout as the body so both share a first-line baseline.
					ui.horizontal_wrapped(|ui| match marker {
						ListMarker::Text(_) => {
							if let Some(label) = label {
								ui.add(egui::Label::new(label).selectable(false).extend());
							}
						}
						ListMarker::Task(checked) => task_checkbox(ui, *checked),
					});
				},
			);
		} else {
			ui.add_space(inset);
		}
		ui.vertical(|ui| {
			ui.set_width(ui.available_width());
			ui.spacing_mut().item_spacing.y = 4.0;
			match &block.kind {
				BlockKind::Heading(level, spans) => {
					text(ui, spans, size, true, opening);
					if *level <= 2 {
						ui.add_space(2.0);
						let y = ui.cursor().top();
						ui.painter().hline(
							ui.max_rect().x_range(),
							y,
							Stroke::new(1.0, Color32::from_gray(70)),
						);
					}
				}
				BlockKind::Paragraph(spans) => text(ui, spans, BODY_SIZE, false, opening),
				BlockKind::Code {
					tag,
					language,
					code,
					segments,
				} => code_block(ui, tag, *language, code, segments),
				BlockKind::Diagram(diagram) => {
					let Some(slot) = diagrams.get_mut(*diagram) else {
						return;
					};
					if matches!(slot, DiagramSlot::Pending(..))
						&& let DiagramSlot::Pending(image, size) =
							std::mem::replace(slot, DiagramSlot::Failed(String::new()))
					{
						// Upload once; the CPU copy is dropped here.
						let texture = ui.ctx().load_texture(
							format!("text-preview-diagram-{id}-{diagram}"),
							image,
							egui::TextureOptions::LINEAR,
						);
						*slot = DiagramSlot::Texture(texture, size);
					}
					match slot {
						DiagramSlot::Texture(texture, size) => {
							let shown = *size * (ui.available_width() / size.x).min(1.0);
							ui.vertical_centered(|ui| {
								ui.add(egui::Image::new(&*texture).fit_to_exact_size(shown));
							});
						}
						DiagramSlot::Failed(error) => {
							ui.label(
								RichText::new(format!(
									"{}: {error}",
									crate::i18n::translate("text-preview-viewer-diagram-failed")
								))
								.color(MUTED),
							);
							let source = &document.diagrams[*diagram];
							code_block(ui, "mermaid", None, source, &[]);
						}
						DiagramSlot::Pending(..) => {}
					}
				}
				BlockKind::Table { header, rows } => table(ui, header, rows, opening),
				BlockKind::Rule => {
					ui.separator();
				}
			}
		});
	});
	let rect = response.response.rect;
	for level in 0..block.quote {
		let x = rect.left() + f32::from(level) * 14.0 + 1.5;
		ui.painter()
			.vline(x, rect.y_range(), Stroke::new(3.0, Color32::from_gray(90)));
	}
	ui.add_space(if let BlockKind::Heading(..) = block.kind {
		6.0
	} else {
		8.0
	});
}

fn task_checkbox(ui: &mut egui::Ui, checked: bool) {
	let (rect, response) = ui.allocate_exact_size(egui::Vec2::splat(15.0), Sense::hover());
	response.widget_info(|| egui::WidgetInfo::selected(egui::Role::CheckBox, false, checked, ""));
	let accent = ui.visuals().hyperlink_color;
	let fill = if checked { accent } else { PANEL };
	let outline = if checked { accent } else { MUTED };
	ui.painter().rect(
		rect,
		3,
		fill,
		Stroke::new(1.0, outline),
		egui::StrokeKind::Inside,
	);
	if checked {
		crate::icons::paint(ui.painter(), Icon::Check, rect.shrink(2.0), PANEL);
	}
}

fn table(
	ui: &mut egui::Ui,
	header: &[Vec<Span>],
	rows: &[Vec<Vec<Span>>],
	opening: &mut Option<String>,
) {
	// Measure each row at its final column width. A Grid initially gives wrapping labels
	// a tiny provisional width, which also makes the cached block height unreliable.
	let columns = header.len();
	if columns == 0 {
		return;
	}
	let column_width = (ui.available_width() / columns as f32).max(144.0).floor();
	let table_width = column_width * columns as f32;
	egui::ScrollArea::horizontal().show(ui, |ui| {
		ui.set_min_width(table_width);
		ui.spacing_mut().item_spacing = egui::Vec2::ZERO;
		for (index, row) in std::iter::once(header)
			.chain(rows.iter().map(Vec::as_slice))
			.enumerate()
		{
			let background = ui.painter().add(egui::Shape::Noop);
			let rect = ui
				.horizontal_top(|ui| {
					for column in 0..columns {
						ui.allocate_ui_with_layout(
							egui::vec2(column_width, 30.0),
							egui::Layout::top_down(egui::Align::Min),
							|ui| {
								ui.set_width(column_width);
								egui::Frame::new()
									.inner_margin(egui::Margin::symmetric(10, 6))
									.show(ui, |ui| {
										ui.set_width(column_width - 20.0);
										if let Some(cell) = row.get(column) {
											text(ui, cell, 15.0, index == 0, opening);
										}
									});
							},
						);
					}
				})
				.response
				.rect;
			let fill = match index {
				0 => Color32::from_rgb(53, 59, 73),
				index if index % 2 == 0 => Color32::from_rgb(43, 47, 56),
				_ => PANEL,
			};
			ui.painter()
				.set(background, egui::Shape::rect_filled(rect, 0.0, fill));
			let stroke = Stroke::new(1.0, BORDER);
			if index == 0 {
				ui.painter().hline(rect.x_range(), rect.top(), stroke);
			}
			ui.painter().hline(rect.x_range(), rect.bottom(), stroke);
			for column in 0..=columns {
				ui.painter().vline(
					rect.left() + column_width * column as f32,
					rect.y_range(),
					stroke,
				);
			}
		}
	});
}

fn text(ui: &mut egui::Ui, spans: &[Span], size: f32, strong: bool, opening: &mut Option<String>) {
	ui.horizontal_wrapped(|ui| {
		ui.spacing_mut().item_spacing.x = 0.0;
		for span in spans {
			for (index, piece) in span.text.split('\n').enumerate() {
				if index > 0 {
					ui.end_row();
				}
				if piece.is_empty() {
					continue;
				}
				let mut rich = RichText::new(piece).size(size);
				if strong || span.style.strong {
					rich = rich.family(crate::design::semibold_family(ui.ctx()));
				}
				if span.style.emphasis {
					rich = rich.italics();
				}
				if span.style.strike {
					rich = rich.strikethrough();
				}
				if span.style.code {
					rich = rich.code();
				}
				if span.style.image {
					rich = rich.italics().color(MUTED);
				}
				match &span.link {
					Some(url) => {
						if ui
							.link(rich.color(ui.visuals().hyperlink_color))
							.on_hover_text(url)
							.clicked()
						{
							*opening = Some(url.clone());
						}
					}
					None => {
						ui.add(egui::Label::new(rich).selectable(true));
					}
				}
			}
		}
	});
}

fn code_block(
	ui: &mut egui::Ui,
	tag: &str,
	language: Option<Language>,
	code: &str,
	segments: &[Segment],
) {
	let code_colors = crate::design::code_colors(ui);
	let plain = ui.visuals().text_color();
	let label = match language {
		Some(language) if !tag.is_empty() => language.name(),
		_ => tag,
	};
	egui::Frame::new()
		.fill(ui.visuals().code.bg_color)
		.stroke(Stroke::new(1.0, Color32::from_gray(60)))
		.corner_radius(6)
		.inner_margin(egui::Margin::symmetric(10, 8))
		.show(ui, |ui| {
			ui.set_width(ui.available_width());
			ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
			if !label.is_empty() {
				ui.label(
					RichText::new(label)
						.small()
						.color(MUTED)
						.family(crate::design::semibold_family(ui.ctx())),
				);
				let separator = ui.available_rect_before_wrap();
				ui.painter().hline(
					separator.x_range(),
					separator.top(),
					Stroke::new(1.0, Color32::from_gray(60)),
				);
				ui.add_space(2.0);
			}
			let mono = FontId::monospace(13.0);
			let mut job = LayoutJob::default();
			job.wrap.max_width = ui.available_width();
			if segments.is_empty() {
				job.append(code, 0.0, TextFormat::simple(mono, plain));
			} else {
				for (start, end, token) in segments {
					job.append(
						&code[*start as usize..*end as usize],
						0.0,
						TextFormat {
							font_id: mono.clone(),
							color: code_colors.color(*token, plain),
							italics: *token == Token::Comment,
							..Default::default()
						},
					);
				}
			}
			ui.add(egui::Label::new(job).wrap().selectable(true));
		});
}

fn raw(ui: &mut egui::Ui, document: &Document) {
	let mono = FontId::monospace(13.0);
	let row_height = ui.ctx().fonts_mut(|fonts| fonts.row_height(&mono));
	let plain = ui.visuals().text_color();
	let code_colors = crate::design::code_colors(ui);
	let segments: &[Segment] = match document.format {
		Format::Code(_) => &document.segments,
		_ => &[],
	};
	let text = document.text.as_str();
	egui::ScrollArea::both()
		.id_salt("text-preview-raw")
		.auto_shrink(false)
		.show_rows(ui, row_height, document.lines.len(), |ui, rows| {
			for row in rows {
				let start = document.lines[row] as usize;
				let next = document
					.lines
					.get(row + 1)
					.map_or(text.len(), |next| *next as usize);
				let line = text[start..next]
					.strip_suffix('\n')
					.unwrap_or(&text[start..next]);
				let end = start + line.len();
				let shown_end = start + line.floor_char_boundary(MAX_LINE_DISPLAY);
				let mut job = LayoutJob::default();
				job.wrap.max_width = f32::INFINITY;
				if segments.is_empty() {
					job.append(
						&text[start..shown_end],
						0.0,
						TextFormat::simple(mono.clone(), plain),
					);
				} else {
					let mut next = segments.partition_point(|segment| segment.1 as usize <= start);
					while let Some((from, to, token)) = segments.get(next)
						&& (*from as usize) < shown_end
					{
						let from = (*from as usize).max(start);
						let to = (*to as usize).min(shown_end);
						job.append(
							&text[from..to],
							0.0,
							TextFormat {
								font_id: mono.clone(),
								color: code_colors.color(*token, plain),
								italics: *token == Token::Comment,
								..Default::default()
							},
						);
						next += 1;
					}
				}
				if shown_end < end {
					job.append(" …", 0.0, TextFormat::simple(mono.clone(), MUTED));
				}
				ui.add(egui::Label::new(job).selectable(true).extend());
			}
		});
}

#[cfg(test)]
mod tests {
	use super::*;

	fn spans(document: &Document) -> impl Iterator<Item = &Span> {
		document.blocks.iter().flat_map(|block| match &block.kind {
			BlockKind::Paragraph(spans) | BlockKind::Heading(_, spans) => spans.as_slice(),
			_ => &[],
		})
	}

	#[test]
	fn list_markers_align_with_the_first_line_even_when_the_text_wraps() {
		fn find_text<'a>(
			shape: &'a egui::Shape,
			value: &str,
		) -> Option<&'a egui::epaint::TextShape> {
			match shape {
				egui::Shape::Text(text) if text.galley.text() == value => Some(text),
				egui::Shape::Vec(shapes) => shapes.iter().find_map(|shape| find_text(shape, value)),
				_ => None,
			}
		}
		let body = "The item wraps over several lines at a narrow preview width.";
		for (syntax, marker) in [("- ", "•"), ("123. ", "123.")] {
			let document = parse("a.md", format!("{syntax}{body}").as_bytes()).unwrap();
			let ctx = egui::Context::default();
			let output = ctx.run_ui(
				egui::RawInput {
					screen_rect: Some(Rect::from_min_size(
						egui::Pos2::ZERO,
						egui::vec2(250.0, 400.0),
					)),
					..Default::default()
				},
				|ui| {
					draw_block(
						ui,
						&document.blocks[0],
						0,
						&document,
						&mut [],
						model::Id(1),
						&mut None,
					)
				},
			);
			let find = |value| {
				output
					.shapes
					.iter()
					.find_map(|shape| find_text(&shape.shape, value))
					.unwrap()
			};
			let marker = find(marker);
			let body = find(body);
			let baseline = |text: &egui::epaint::TextShape| {
				let row = &text.galley.rows[0];
				text.pos.y + row.pos.y + row.glyphs[0].pos.y
			};
			assert!(body.galley.rows.len() > 1);
			assert!((baseline(marker) - baseline(body)).abs() <= 1.0);
			assert!(marker.pos.x + marker.galley.size().x < body.pos.x);
			output.drop_without_applying_deltas();
		}
	}

	#[test]
	fn task_lists_keep_checkbox_state_out_of_the_item_text() {
		let document = parse("a.md", b"- [x] Done\n- [ ] Pending\n").unwrap();
		let [done, pending] = document.blocks.as_slice() else {
			panic!("expected two task list items");
		};
		assert!(matches!(done.marker, Some(ListMarker::Task(true))));
		assert!(matches!(pending.marker, Some(ListMarker::Task(false))));
		assert_eq!(
			spans(&document)
				.map(|span| span.text.as_str())
				.collect::<Vec<_>>(),
			["Done", "Pending"]
		);
	}

	#[test]
	fn spaced_markdown_table_preserves_unicode_inline_code_and_raw_source() {
		let source = "## Lỗi\n\n\
			| Trường hợp | Response |\n\n\
			| --- | --- |\n\n\
			| Thiếu key `shared_note` | 422 |\n\n\
			| Không có quyền | 403 `NOT_ALLOW` |\n\n\
			| Project không tồn tại | 400 `PROJECT_NOT_FOUND` |\n\n\
			Phần tiếp theo.";
		let document = parse("a.md", source.as_bytes()).unwrap();
		assert_eq!(document.text, source);
		let [heading, table, paragraph] = document.blocks.as_slice() else {
			panic!("expected a heading, one table and a paragraph");
		};
		assert!(matches!(heading.kind, BlockKind::Heading(2, _)));
		assert!(matches!(paragraph.kind, BlockKind::Paragraph(_)));
		let BlockKind::Table { header, rows } = &table.kind else {
			panic!("expected a Markdown table");
		};
		assert_eq!(header[0][0].text, "Trường hợp");
		assert_eq!(rows.len(), 3);
		assert!(
			rows[0][0]
				.iter()
				.any(|span| span.style.code && span.text == "shared_note")
		);
		assert!(
			rows[2][1]
				.iter()
				.any(|span| span.style.code && span.text == "PROJECT_NOT_FOUND")
		);
	}

	#[test]
	fn spaced_pipe_rows_inside_code_keep_their_blank_lines() {
		let content = "| A | B |\n\n| --- | --- |\n\n| x | y |\n";
		let source = format!("```text\n{content}```\n");
		let document = parse("a.md", source.as_bytes()).unwrap();
		assert!(
			matches!(&document.blocks[0].kind, BlockKind::Code { code, .. } if code == content)
		);
	}

	#[test]
	fn mermaid_fences_become_bounded_diagrams() {
		let document = parse(
			"a.md",
			b"```mermaid\nflowchart LR\nA-->B\n```\n\n```Mermaid\ngraph TD\nC-->D\n```\n\n```rust\nfn main() {}\n```\n",
		)
		.unwrap();
		assert_eq!(document.diagram_sources().len(), 2);
		let code: Vec<_> = document
			.blocks
			.iter()
			.filter_map(|block| match &block.kind {
				BlockKind::Code { language, .. } => Some(*language),
				_ => None,
			})
			.collect();
		assert_eq!(code, [Some(Language::Rust)]);

		let many = "```mermaid\ngraph TD\nA-->B\n```\n\n".repeat(MAX_DIAGRAMS + 1);
		let document = parse("a.md", many.as_bytes()).unwrap();
		assert_eq!(document.diagram_sources().len(), MAX_DIAGRAMS);
		assert!(matches!(
			&document.blocks.last().unwrap().kind,
			BlockKind::Code { tag, .. } if tag == "mermaid"
		));

		let long = format!("```mermaid\n{}\n```\n", "A".repeat(MAX_DIAGRAM_SOURCE + 1));
		let document = parse("a.md", long.as_bytes()).unwrap();
		assert!(document.diagram_sources().is_empty());
		assert!(matches!(document.blocks[0].kind, BlockKind::Code { .. }));
	}

	#[test]
	fn links_keep_only_http_targets() {
		let document = parse(
			"a.md",
			b"[a](https://example.com/x) [b](javascript:alert(1)) [c](file:///etc/passwd) <https://ok.test>",
		)
		.unwrap();
		let links: Vec<_> = spans(&document)
			.filter_map(|span| span.link.as_deref())
			.collect();
		assert_eq!(links, ["https://example.com/x", "https://ok.test/"]);
		let plain: String = spans(&document)
			.filter(|span| span.link.is_none())
			.map(|span| span.text.as_str())
			.collect();
		assert!(plain.contains('b') && plain.contains('c'), "{plain}");
	}

	#[test]
	fn binary_rejected_and_text_normalized() {
		assert!(parse("a.txt", b"x\0y").is_err());
		let document = parse("a.txt", b"\xEF\xBB\xBFone\r\ntwo\tz").unwrap();
		assert_eq!(document.text, "one\ntwo    z");
		assert_eq!(document.lines, [0, 4]);
	}

	#[test]
	fn block_cap_marks_truncated() {
		let text = "p\n\n".repeat(MAX_BLOCKS + 10);
		let document = parse("a.md", text.as_bytes()).unwrap();
		assert_eq!(document.blocks.len(), MAX_BLOCKS);
		assert!(document.truncated);
	}

	#[test]
	fn previewable_bounds() {
		let attachment = |filename: &str, size| model::Attachment {
			id: model::Id(1),
			filename: filename.into(),
			description: None,
			content_type: None,
			size,
			media: model::EmbedMedia::default(),
			spoiler: false,
			duration_ms: None,
			waveform: Vec::new(),
		};
		assert!(previewable(&attachment("a.md", MAX_PREVIEW_BYTES)));
		assert!(!previewable(&attachment("a.md", MAX_PREVIEW_BYTES + 1)));
		assert!(!previewable(&attachment("a.md", 0)));
		assert!(!previewable(&attachment("a.docx", 10)));
		assert!(previewable(&attachment("a.rs", 10)));
		assert!(!previewable(&attachment("a.png", 10)));
	}
}
