# LiteTrimmer: notes for Claude

A personal, minimal Rust (egui/eframe) GUI that shells out to the user's own ffmpeg for quick trims. It's not a product, so keep it small. Code layout and design decisions are in the **Architecture** section of `README.md`; read that rather than re-deriving them.

Keep project notes and preferences in this file, not in Claude's per-user memory folder.

## Rules

- **Never download ffmpeg.** Autodetect it (saved path, next to the exe, `PATH`, common install folders), otherwise ask the user to pick an `ffmpeg.exe`.
- **Stay minimal.** Small, ffmpeg-driven features only; this doesn't replace a real editor.
- **License is GPL-3.0-or-later.** New dependencies must be GPL-compatible (MIT/Apache/BSD are fine).

## Workflow

- After every change, run `cargo build --release` and confirm it succeeded. The user launches `target\release\lite_trimmer.exe` directly.
- **Don't launch the app or drive it with computer-use to test it.** The user tries it themselves and reports back. `cargo test` is fine (it includes an end-to-end ffmpeg test).
- Repo: github.com/AveryX01/LiteTrimmer, branch `master`, managed with GitHub Desktop. Commit or push only when asked.
- **Releases:** bump `version` in `Cargo.toml`, and tag the GitHub release with the same number (`v1.1` or `v1.1.0`). The in-app update check compares the two and ignores tags that aren't version numbers.

## egui 0.38 gotchas (newer than most examples online)

- `eframe::App` is split into `logic(&mut self, ctx, frame)` and `ui(&mut self, ui, frame)`; panels are `egui::Panel::right/bottom(id).show(ui, ..)` and `egui::CentralPanel::default().show(ui, ..)`.
- Dropped files: `i.raw.dropped_files[..].path()` (a method). `Id::new` is deprecated, use `Id::unique`. `TextureHandle::size_vec2` is now `resolution_vec2`.
- The user's earlier eframe project, OpenPen (`..\Wacom`), is a good style and API reference.
