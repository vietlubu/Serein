# No disk font cache

Source: crates.io `mermaid-rs-renderer` 0.3.1. Original registry archive SHA-256: `6cb5b469222ce6b9896edf0a969cf68464f5a028ef394fd6643f00bd943df117`. Retains upstream source, manifest provenance and the MIT license.

Omitted: the upstream `tests/` directory and crate `Cargo.lock`; the workspace Cargo.lock controls resolution. The `[[test]]` tables in `Cargo.toml` that pointed at the omitted files are removed. No other manifest changes.

`src/text_metrics.rs`: upstream copied whole system font files into `$XDG_CACHE_HOME` or `~/.cache/mmdr/font-cache/` and kept one in-memory font copy per distinct `font_family` string, which a diagram's `%%{init}%%` can choose. Serein's storage policy forbids those writes. The patch deletes `cache_paths`, `load_cached_face` and the cache write in `load_face`, and adds `set_measurement_font`, re-exported from `src/lib.rs`. Once a caller sets a font, every label is measured with that face: no system font scan, no disk access, and one cache entry. Layout, parsing and SVG rendering source is unchanged.

Remove this patch when upstream offers a no-disk-cache option.
