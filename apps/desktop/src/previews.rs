//! Explicit text attachment previews: one bounded in-memory fetch, parse and diagram raster per
//! request, off the UI thread. Nothing is written to disk.
use eframe::egui;
use std::{
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
		mpsc,
	},
	time::Duration,
};
use ui::text_preview::{Rendered, RenderedDiagram};

type Outcome = Result<Rendered, &'static str>;

/// HiDPI raster.
const DIAGRAM_SCALE: f32 = 2.0;
/// Longest raster side.
const DIAGRAM_EDGE: f32 = 2048.0;
/// Per document, shared by all diagrams.
const DIAGRAM_PIXELS: usize = 16 * 1024 * 1024;
const LIMIT: &str = "Preview limit: 512 KiB";

struct Job {
	id: model::Id,
	cancelled: Arc<AtomicBool>,
	result: mpsc::Receiver<Outcome>,
}

#[derive(Default)]
pub struct Previews {
	job: Option<Job>,
}

impl Previews {
	pub fn start(
		&mut self,
		attachment: model::Attachment,
		runtime: &tokio::runtime::Handle,
		context: &egui::Context,
		synthetic: bool,
	) -> Result<(), &'static str> {
		self.cancel();
		if !ui::text_preview::previewable(&attachment) {
			return Err("This file cannot be previewed");
		}
		let url = if synthetic {
			None
		} else {
			Some(
				crate::downloads::original_url(&attachment)
					.ok_or("Attachment preview unavailable")?,
			)
		};
		let (sender, result) = mpsc::sync_channel(1);
		let cancelled = Arc::new(AtomicBool::new(false));
		let id = attachment.id;
		let flag = cancelled.clone();
		let runtime = runtime.clone();
		let context = context.clone();
		std::thread::Builder::new()
			.name("serein-preview".into())
			.spawn(move || {
				let bytes = match url {
					Some(url) => runtime.block_on(fetch(url, attachment.size as usize, &flag)),
					None => synthetic_bytes(&attachment.filename),
				};
				if flag.load(Ordering::Acquire) {
					return;
				}
				let outcome = bytes
					.and_then(|bytes| ui::text_preview::parse(&attachment.filename, &bytes))
					.map(|document| {
						let diagrams = render_diagrams(document.diagram_sources(), &flag);
						Rendered { document, diagrams }
					});
				if flag.load(Ordering::Acquire) {
					return;
				}
				let _ = sender.send(outcome);
				context.request_repaint();
			})
			.map_err(|_| "Preview worker unavailable")?;
		self.job = Some(Job {
			id,
			cancelled,
			result,
		});
		Ok(())
	}

	pub fn poll(&mut self) -> Option<(model::Id, Outcome)> {
		let job = self.job.as_ref()?;
		let outcome = match job.result.try_recv() {
			Ok(outcome) => outcome,
			Err(mpsc::TryRecvError::Empty) => return None,
			Err(mpsc::TryRecvError::Disconnected) => Err("Preview worker stopped"),
		};
		let id = job.id;
		self.job = None;
		Some((id, outcome))
	}

	pub fn cancel(&mut self) {
		if let Some(job) = self.job.take() {
			job.cancelled.store(true, Ordering::Release);
		}
	}
}

impl Drop for Previews {
	fn drop(&mut self) {
		self.cancel();
	}
}

async fn fetch(
	url: url::Url,
	expected: usize,
	cancelled: &AtomicBool,
) -> Result<Vec<u8>, &'static str> {
	if expected == 0 || expected as u64 > ui::text_preview::MAX_PREVIEW_BYTES {
		return Err(LIMIT);
	}
	let client = wreq::Client::builder()
		.no_proxy()
		.redirect(wreq::redirect::Policy::none())
		.connect_timeout(Duration::from_secs(15))
		.read_timeout(Duration::from_secs(30))
		.timeout(Duration::from_secs(60))
		.build()
		.map_err(|_| "Preview download failed")?;
	let response =
		client_core::fingerprint::discord_request(client.get(url.as_str()), url.as_str())
			.header(wreq::header::ACCEPT_ENCODING, "identity")
			.send()
			.await
			.map_err(|_| "Preview download failed")?;
	if response.status() != wreq::StatusCode::OK {
		return Err("Preview unavailable; reload the conversation");
	}
	if response
		.headers()
		.get(wreq::header::CONTENT_ENCODING)
		.is_some_and(|value| value != "identity")
		|| response
			.content_length()
			.is_some_and(|size| size != expected as u64)
	{
		return Err("File size or encoding changed; reload the conversation");
	}
	let mut bytes = Vec::with_capacity(expected);
	let mut body = std::pin::pin!(response.bytes_stream());
	while let Some(chunk) = futures_util::StreamExt::next(&mut body)
		.await
		.transpose()
		.map_err(|_| "Preview download interrupted")?
	{
		if cancelled.load(Ordering::Acquire) {
			return Err("Cancelled");
		}
		if chunk.len() > expected - bytes.len() {
			return Err(LIMIT);
		}
		bytes.extend_from_slice(&chunk);
	}
	if bytes.len() != expected {
		return Err("Preview download incomplete");
	}
	Ok(bytes)
}

#[cfg(feature = "demo")]
fn synthetic_bytes(filename: &str) -> Result<Vec<u8>, &'static str> {
	Ok(if filename.ends_with(".md") {
		DEMO_MARKDOWN.as_bytes().to_vec()
	} else {
		let mut text = String::new();
		for line in 1..=40 {
			if line == 20 {
				text.push_str(&"long synthetic line ".repeat(250));
				text.push('\n');
			} else {
				text.push_str(&format!(
					"2026-01-01T00:00:{:02}Z INFO synthetic worker step {line} finished\n",
					line % 60
				));
			}
		}
		text.into_bytes()
	})
}

#[cfg(not(feature = "demo"))]
fn synthetic_bytes(_filename: &str) -> Result<Vec<u8>, &'static str> {
	Err("Previews are disabled for synthetic attachments")
}

#[cfg(feature = "demo")]
const DEMO_MARKDOWN: &str = r#"# Synthetic guide

## Overview

This guide is **synthetic**, *offline* and uses `inline code`. See [the example site](https://example.com) for nothing in particular.

- Draft the change
  1. Write it
  2. Test it
- Ship it

- [x] Parser
- [ ] Viewer

> Quoted note: previews never write to disk.

| Stage | Owner | State |
| --- | --- | --- |
| Draft | Ana | Done |
| Review | Bo | Open |

```rust
fn main() {
    println!("synthetic");
}
```

```mermaid
flowchart LR
    Draft --> Review --> Merge
    Review -->|changes| Draft
```
"#;

fn render_diagrams(
	sources: &[String],
	cancelled: &AtomicBool,
) -> Vec<Result<RenderedDiagram, String>> {
	if sources.is_empty() {
		return Vec::new();
	}
	mermaid_rs_renderer::set_measurement_font(ui::fonts::INTER);
	let options = diagram_options();
	let mut budget = DIAGRAM_PIXELS;
	let mut diagrams = Vec::with_capacity(sources.len());
	for source in sources {
		if cancelled.load(Ordering::Acquire) {
			break;
		}
		diagrams.push(render_diagram(source, &options, &mut budget));
	}
	diagrams
}

/// Bundled Inter only: no system font discovery, and no external or embedded images.
fn diagram_options() -> resvg::usvg::Options<'static> {
	let mut options = resvg::usvg::Options {
		image_href_resolver: resvg::usvg::ImageHrefResolver {
			resolve_data: Box::new(|_, _, _| None),
			resolve_string: Box::new(|_, _| None),
		},
		font_family: "Inter".into(),
		..Default::default()
	};
	let fonts = options.fontdb_mut();
	fonts.load_font_data(ui::fonts::INTER.to_vec());
	fonts.load_font_data(ui::fonts::INTER_SEMIBOLD.to_vec());
	// Generic families (and usvg's last-resort serif) resolve to Inter, not missing system faces.
	fonts.set_serif_family("Inter");
	fonts.set_sans_serif_family("Inter");
	fonts.set_monospace_family("Inter");
	options
}

fn render_diagram(
	source: &str,
	options: &resvg::usvg::Options<'_>,
	budget: &mut usize,
) -> Result<RenderedDiagram, String> {
	let svg = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
		mermaid_rs_renderer::render(source)
	}))
	.map_err(|_| "Diagram renderer failed".to_owned())?
	.map_err(|error| {
		let error = format!("{error:#}");
		error[..error.floor_char_boundary(300)].to_owned()
	})?;
	let tree = resvg::usvg::Tree::from_str(&svg, options)
		.map_err(|_| "Diagram SVG could not be read".to_owned())?;
	let (width, height) = (tree.size().width(), tree.size().height());
	if !(width.is_finite() && height.is_finite() && width > 0.0 && height > 0.0) {
		return Err("Diagram is empty".into());
	}
	let scale = DIAGRAM_SCALE.min(DIAGRAM_EDGE / width.max(height));
	let pixel_width = (width * scale).ceil().max(1.0) as u32;
	let pixel_height = (height * scale).ceil().max(1.0) as u32;
	let pixels = pixel_width as usize * pixel_height as usize;
	if pixels > *budget {
		return Err("Diagram exceeds the preview image limit".into());
	}
	*budget -= pixels;
	let mut pixmap = resvg::tiny_skia::Pixmap::new(pixel_width, pixel_height)
		.ok_or_else(|| "Diagram is empty".to_owned())?;
	resvg::render(
		&tree,
		resvg::tiny_skia::Transform::from_scale(scale, scale),
		&mut pixmap.as_mut(),
	);
	Ok(RenderedDiagram {
		image: egui::ColorImage::new(
			[pixel_width as usize, pixel_height as usize],
			pixmap
				.data()
				.as_chunks::<4>()
				.0
				.iter()
				.map(|p| egui::Color32::from_rgba_premultiplied(p[0], p[1], p[2], p[3]))
				.collect(),
		),
		size: egui::vec2(width, height),
	})
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn renders_mermaid_within_budget() {
		mermaid_rs_renderer::set_measurement_font(ui::fonts::INTER);
		let options = diagram_options();
		let mut budget = DIAGRAM_PIXELS;
		let diagram = render_diagram(
			"flowchart LR\n  A[Start] --> B[Done]",
			&options,
			&mut budget,
		)
		.unwrap();
		let [width, height] = [diagram.image.width(), diagram.image.height()];
		assert!((1..=2048).contains(&width) && (1..=2048).contains(&height));
		assert!(diagram.size.x > 0.0);
		assert_eq!(budget, DIAGRAM_PIXELS - width * height);

		let error = render_diagram("not a diagram ]][", &options, &mut budget)
			.err()
			.unwrap();
		assert!(!error.is_empty());

		let mut tiny = 10;
		assert_eq!(
			render_diagram("flowchart LR\n  A --> B", &options, &mut tiny)
				.err()
				.unwrap(),
			"Diagram exceeds the preview image limit"
		);
	}
}
