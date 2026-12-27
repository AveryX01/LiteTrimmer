use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};

use eframe::egui::{self, Color32, CornerRadius, Pos2, Rect, Sense, Stroke, StrokeKind, pos2, vec2};

use crate::audio::SharedVolume;
use crate::config;
use crate::ffmpeg::{self, AudioSource, ExportSettings, ExportState, Fade, Gif, GifSettings, VideoInfo};
use crate::preview::{self, FrameWorker, PlayRequest, Player, Request};
use crate::update;

const ACCENT: Color32 = Color32::from_rgb(255, 170, 60);
const VIDEO_EXTS: &[&str] = &["mp4", "mkv", "mov", "webm", "avi", "m4v", "wmv", "flv", "ts", "mts", "m2ts", "mpg", "mpeg", "3gp", "gif"];
const AUDIO_EXTS: &[&str] = &["mp3", "wav", "flac", "m4a", "aac", "ogg", "opus", "wma", "aiff", "aif"];
/// Pixel size of the waveform drawn for audio files.
const WAVE_SIZE: (u32, u32) = (1600, 400);
/// Short-side resolutions offered in the dropdown.
const RESOLUTIONS: &[u32] = &[2160, 1440, 1080, 720, 540, 480, 360, 240];
/// Palette sizes and frame rates offered for GIFs.
const GIF_COLORS: &[u32] = &[256, 128, 64, 32, 16];
const GIF_FPS: &[u32] = &[25, 20, 15, 10, 5];
/// Shortest clip the handles allow.
const MIN_LEN: f64 = 0.1;

#[derive(Clone, Copy, PartialEq)]
enum Drag {
    None,
    Start,
    End,
    Playhead,
    FadeIn,
    FadeOut,
}

struct Video {
    info: VideoInfo,
    start: f64,
    end: f64,
    playhead: f64,
    /// Sound fades, always kept short enough to fit the range.
    fade: Fade,
    start_text: String,
    end_text: String,
    preview_w: u32,
    preview_h: u32,
    texture: Option<egui::TextureHandle>,
    requested: Option<f64>,
    drag: Drag,
    player: Option<Player>,
}

#[derive(Clone, Copy, PartialEq)]
enum RateMode {
    /// User types a file size, bitrate is derived from the clip length.
    Size,
    /// User types the video bitrate directly.
    Bitrate,
}

impl Video {
    fn new(info: VideoInfo) -> Self {
        let (preview_w, preview_h) =
            if info.has_video { preview::preview_size(info.width, info.height) } else { WAVE_SIZE };
        Self {
            start: 0.0,
            end: info.duration,
            playhead: 0.0,
            fade: Fade::default(),
            start_text: ffmpeg::format_time(0.0),
            end_text: ffmpeg::format_time(info.duration),
            preview_w,
            preview_h,
            texture: None,
            requested: None,
            drag: Drag::None,
            player: None,
            info,
        }
    }

    fn len(&self) -> f64 {
        self.end - self.start
    }

    fn set_start(&mut self, t: f64) {
        self.start = t.clamp(0.0, (self.end - MIN_LEN).max(0.0));
        self.playhead = self.start;
        self.set_fade(self.fade);
    }

    fn set_end(&mut self, t: f64) {
        self.end = t.clamp((self.start + MIN_LEN).min(self.info.duration), self.info.duration);
        self.playhead = self.end;
        self.set_fade(self.fade);
    }

    /// Stops playback, since the running player has the old range and fades.
    fn set_fade(&mut self, fade: Fade) {
        let fade_in = fade.fade_in.clamp(0.0, self.len());
        self.fade = Fade { fade_in, fade_out: fade.fade_out.clamp(0.0, self.len() - fade_in) };
        self.player = None;
    }

    fn frame_len(&self) -> f64 {
        1.0 / self.info.fps.max(1.0)
    }

    /// Start playing the trim range (from the playhead if it's inside), or stop.
    fn toggle_play(&mut self, exe: &Path, ctx: &egui::Context, volume: &Volume) {
        if self.player.take().is_some() {
            return;
        }
        let inside = self.playhead >= self.start && self.playhead < self.end - 2.0 * self.frame_len();
        let from = if inside { self.playhead } else { self.start };
        self.playhead = from;
        self.player = Some(Player::start(
            ctx.clone(),
            PlayRequest {
                exe: exe.to_path_buf(),
                file: self.info.path.clone(),
                from,
                to: self.end,
                fps: self.info.fps,
                width: self.preview_w,
                height: self.preview_h,
                has_video: self.info.has_video,
                audio: self.info.has_audio.then(|| volume.shared.clone()),
                audio_filter: self.fade.filter(self.len(), from - self.start),
            },
        ));
    }

    fn portrait(&self) -> bool {
        self.info.height > self.info.width
    }

    fn is_gif(&self) -> bool {
        self.info.video_codec == "gif"
    }

    fn short_side(&self) -> u32 {
        self.info.width.min(self.info.height)
    }

    /// Output dimensions for a given short side.
    fn scaled_dims(&self, short: u32) -> (u32, u32) {
        let (w, h) = (self.info.width as f64, self.info.height as f64);
        let even = |v: f64| (v / 2.0).round() as u32 * 2;
        if self.portrait() { (short, even(h * short as f64 / w)) } else { (even(w * short as f64 / h), short) }
    }
}

pub struct App {
    ffmpeg: Option<PathBuf>,
    video: Option<Video>,
    message: Option<(String, bool)>, // (text, is_error)
    worker: FrameWorker,

    // Output settings, kept across files.
    short_side: Option<u32>,
    compress: bool,
    rate_mode: RateMode,
    bitrate_text: String,
    size_text: String,
    /// Only used on GIFs, when `compress` is on.
    gif: GifSettings,
    accurate_cut: bool,
    remove_audio: bool,
    /// Off = save next to the source clip.
    custom_out: bool,
    out_dir: Option<PathBuf>,

    volume: Volume,

    export_state: Arc<Mutex<ExportState>>,
    cancel: Arc<AtomicBool>,
    update_check: Receiver<String>,
    /// Tag of a newer release, until dismissed.
    new_version: Option<String>,
    ctx: egui::Context,
}

/// Preview volume, remembered between launches.
struct Volume {
    level: f32,
    muted: bool,
    shared: SharedVolume,
    /// The hover slider is showing.
    open: bool,
}

impl Volume {
    fn load() -> Self {
        let level = config::load("volume").and_then(|v| v.parse().ok()).unwrap_or(0.8f32).clamp(0.0, 1.0);
        let muted = config::load("muted").as_deref() == Some("1");
        let v = Self { level, muted, shared: SharedVolume::new(0.0), open: false };
        v.apply();
        v
    }

    fn apply(&self) {
        self.shared.set(if self.muted { 0.0 } else { self.level });
    }

    fn save(&self) {
        config::save("volume", &format!("{:.2}", self.level));
        config::save("muted", if self.muted { "1" } else { "0" });
    }
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let ctx = &cc.egui_ctx;
        ctx.set_theme(egui::Theme::Dark);
        ctx.all_styles_mut(|style| {
            style.spacing.item_spacing = vec2(8.0, 8.0);
            style.spacing.button_padding = vec2(10.0, 5.0);
            style.visuals.selection.bg_fill = ACCENT.gamma_multiply(0.6);
            style.visuals.selection.stroke = Stroke::new(1.0, ACCENT);
            style.visuals.hyperlink_color = ACCENT;
            style.visuals.widgets.hovered.corner_radius = CornerRadius::same(6);
            style.visuals.widgets.inactive.corner_radius = CornerRadius::same(6);
            style.visuals.widgets.active.corner_radius = CornerRadius::same(6);
        });

        let ffmpeg = ffmpeg::detect();
        Self {
            ffmpeg,
            video: None,
            message: None,
            worker: FrameWorker::new(ctx.clone()),
            short_side: None,
            compress: false,
            rate_mode: RateMode::Size,
            bitrate_text: "2500".into(),
            size_text: "10".into(),
            gif: GifSettings { similarity: 5, ..Default::default() },
            accurate_cut: false,
            remove_audio: false,
            custom_out: config::load("custom_output").as_deref() == Some("1"),
            out_dir: config::load("output_dir").map(PathBuf::from).filter(|p| p.is_dir()),
            export_state: Arc::default(),
            cancel: Arc::default(),
            volume: Volume::load(),
            update_check: {
                let ctx = ctx.clone();
                update::check(move || ctx.request_repaint())
            },
            new_version: None,
            ctx: ctx.clone(),
        }
    }

    fn exporting(&self) -> bool {
        matches!(*self.export_state.lock().unwrap(), ExportState::Running { .. })
    }

    fn pick_ffmpeg(&mut self) {
        let mut dialog = rfd::FileDialog::new().set_title("Locate ffmpeg");
        if cfg!(windows) {
            dialog = dialog.add_filter("ffmpeg", &["exe"]);
        }
        let Some(path) = dialog.pick_file() else { return };
        if ffmpeg::is_valid(&path) {
            ffmpeg::save_path(&path);
            self.ffmpeg = Some(path);
            self.message = None;
        } else {
            self.message = Some((format!("{} doesn't look like a working ffmpeg.", path.display()), true));
        }
    }

    fn pick_video(&mut self) {
        if let Some(path) = rfd::FileDialog::new()
            .set_title("Open video or audio")
            .add_filter("Video & audio", &[VIDEO_EXTS, AUDIO_EXTS].concat())
            .add_filter("Video", VIDEO_EXTS)
            .add_filter("Audio", AUDIO_EXTS)
            .add_filter("All files", &["*"])
            .pick_file()
        {
            self.open(&path);
        }
    }

    fn open(&mut self, path: &Path) {
        let Some(exe) = &self.ffmpeg else { return };
        if self.exporting() {
            return;
        }
        match ffmpeg::probe(exe, path) {
            Ok(info) => {
                // Drop a resolution choice that would upscale the new file.
                let short = info.width.min(info.height);
                if info.has_video && self.short_side.is_some_and(|s| s >= short) {
                    self.short_side = None;
                }
                if self.gif.fps.is_some_and(|f| f as f64 >= info.fps) {
                    self.gif.fps = None;
                }
                self.video = Some(Video::new(info));
                self.message = None;
                *self.export_state.lock().unwrap() = ExportState::Idle;
            }
            Err(e) => self.message = Some((format!("Couldn't open {}:\n{e}", path.display()), true)),
        }
    }

    /// Video bitrate to encode at, from whichever field is active. `None` if
    /// compression is off or the input is unusable.
    fn video_kbps(&self, v: &Video) -> Option<u32> {
        if !self.compress || !v.info.has_video || v.is_gif() {
            return None;
        }
        let kbps = match self.rate_mode {
            RateMode::Bitrate => self.bitrate_text.trim().parse::<f64>().ok()?,
            RateMode::Size => {
                let mb = self.size_text.trim().parse::<f64>().ok()?;
                // 3% headroom for container overhead and rate-control drift.
                mb * MIB * 8.0 / 1000.0 / v.len() * 0.97 - self.audio_kbps(v)
            }
        };
        (kbps >= 50.0).then(|| kbps.round() as u32)
    }

    /// Switching modes carries the current value over, converted.
    fn switch_rate_mode(&mut self, v: &Video, mode: RateMode) {
        if mode == self.rate_mode {
            return;
        }
        if let Some(k) = self.video_kbps(v) {
            match mode {
                RateMode::Bitrate => self.bitrate_text = k.to_string(),
                RateMode::Size => {
                    let mb = (k as f64 + self.audio_kbps(v)) * 1000.0 / 8.0 * v.len() / MIB;
                    self.size_text = format!("{mb:.1}");
                }
            }
        }
        self.rate_mode = mode;
    }

    fn pick_out_dir(&mut self) -> bool {
        let mut dialog = rfd::FileDialog::new().set_title("Output folder");
        if let Some(d) = &self.out_dir {
            dialog = dialog.set_directory(d);
        }
        let Some(dir) = dialog.pick_folder() else { return false };
        config::save("output_dir", &dir.to_string_lossy());
        self.out_dir = Some(dir);
        true
    }

    /// `<folder>/<name>_Trimmed.<ext>`, numbered if that file already exists.
    fn output_path(&self, v: &Video) -> PathBuf {
        let src = &v.info.path;
        let dir = match (&self.out_dir, self.custom_out) {
            (Some(d), true) => d.clone(),
            _ => src.parent().map(Path::to_path_buf).unwrap_or_default(),
        };
        let stem = src.file_stem().and_then(|s| s.to_str()).unwrap_or("video");
        let ext = if v.is_gif() {
            "gif"
        } else if v.info.has_video && self.settings(v, PathBuf::new()).reencodes() {
            "mp4"
        } else {
            src.extension().and_then(|e| e.to_str()).unwrap_or("mp4")
        };
        let mut path = dir.join(format!("{stem}_Trimmed.{ext}"));
        let mut n = 2;
        while path.exists() {
            path = dir.join(format!("{stem}_Trimmed_{n}.{ext}"));
            n += 1;
        }
        path
    }

    fn settings(&self, v: &Video, output: PathBuf) -> ExportSettings {
        ExportSettings {
            input: v.info.path.clone(),
            output,
            start: v.start,
            end: v.end,
            short_side: self.short_side,
            portrait: v.portrait(),
            video_kbps: self.video_kbps(v),
            force_reencode: self.accurate_cut,
            has_audio: v.info.has_audio && !self.remove_audio,
            fade: v.fade,
            audio_only: (!v.info.has_video)
                .then(|| AudioSource { codec: v.info.audio_codec.clone(), kbps: v.info.audio_kbps }),
            gif: v.is_gif().then(|| {
                let (width, height) = self.short_side.map_or((v.info.width, v.info.height), |n| v.scaled_dims(n));
                let settings = if self.compress { self.gif } else { GifSettings::default() };
                Gif { settings, width, height, source_fps: v.info.fps }
            }),
        }
    }

    /// Audio bitrate the export will spend, for size math.
    fn audio_kbps(&self, v: &Video) -> f64 {
        if v.info.has_audio && !self.remove_audio { ffmpeg::AUDIO_KBPS as f64 } else { 0.0 }
    }

    /// (bytes, is_rough)
    fn estimate(&self, v: &Video) -> (f64, bool) {
        // Audio files keep their format and bitrate (and leave cover art behind).
        if let (false, Some(k)) = (v.info.has_video, v.info.audio_kbps) {
            return (k * 1000.0 / 8.0 * v.len(), false);
        }
        let s = self.settings(v, PathBuf::new());
        if !s.reencodes() || !v.info.has_video {
            return (v.info.file_size as f64 * v.len() / v.info.duration, false);
        }
        if let Some(k) = s.video_kbps {
            return ((k as f64 + self.audio_kbps(v)) * 1000.0 / 8.0 * v.len() * 1.01, false);
        }
        // Quality mode: assume roughly the source bitrate, scaled by pixel count.
        let pixel_ratio = match s.short_side {
            Some(n) => {
                let (w, h) = v.scaled_dims(n);
                (w * h) as f64 / (v.info.width * v.info.height) as f64
            }
            None => 1.0,
        };
        // Typical savings, measured on a few GIFs.
        let gif_ratio = s.gif.map_or(1.0, |g| {
            let g = g.settings;
            let colors = 1.0 - 0.17 * (8.0 - (g.colors as f64).log2());
            let fps = g.fps.map_or(1.0, |f| (f as f64 / v.info.fps).min(1.0).powf(0.7));
            colors * fps * (0.12 + 0.88 * (-0.22 * g.similarity as f64).exp())
        });
        (v.info.file_size as f64 * v.len() / v.info.duration * pixel_ratio * gif_ratio, true)
    }

    fn start_export(&mut self, v: &Video) {
        let Some(exe) = self.ffmpeg.clone() else { return };
        let settings = self.settings(v, self.output_path(v));
        self.message = None;
        self.cancel.store(false, Ordering::Relaxed);
        let ctx = self.ctx.clone();
        ffmpeg::spawn_export(exe, settings, self.export_state.clone(), self.cancel.clone(), move || ctx.request_repaint());
    }
}

const MIB: f64 = 1024.0 * 1024.0;

fn format_size(bytes: f64) -> String {
    if bytes >= 1024.0 * MIB {
        format!("{:.2} GB", bytes / 1024.0 / MIB)
    } else if bytes >= MIB {
        format!("{:.1} MB", bytes / MIB)
    } else {
        format!("{:.0} KB", bytes / 1024.0)
    }
}

// ====================================================================== UI

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();

        // Drag & drop.
        let dropped: Option<PathBuf> =
            ctx.input(|i| i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).find(|p| !p.as_os_str().is_empty()));
        let hovering_file = ctx.input(|i| !i.raw.hovered_files.is_empty());
        if let Some(path) = dropped {
            if self.ffmpeg.is_some() {
                self.open(&path);
            }
        }

        // Newest decoded preview frame (scrubbing), then playback frames on top.
        if let Some(frame) = self.worker.latest() {
            if let Some(v) = &mut self.video {
                if frame.file == v.info.path && v.player.is_none() {
                    v.texture = Some(ctx.load_texture("preview", frame.image, egui::TextureOptions::LINEAR));
                }
            }
        }
        if let Some(v) = &mut self.video {
            if let Some(player) = &v.player {
                if let Some((t, image)) = player.take_frame() {
                    if let Some(image) = image {
                        v.texture = Some(ctx.load_texture("preview", image, egui::TextureOptions::LINEAR));
                    }
                    v.playhead = t;
                }
                if player.finished() {
                    v.player = None;
                }
            }
        }

        if let Ok(tag) = self.update_check.try_recv() {
            self.new_version = Some(tag);
        }
        if let Some(tag) = self.new_version.clone() {
            egui::Panel::top("update").show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(format!("LiteTrimmer {tag} is available (you have {}).", update::CURRENT));
                    ui.hyperlink_to("Open download page", update::LATEST_URL);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("Dismiss").clicked() {
                            self.new_version = None;
                        }
                    });
                });
            });
        }

        if self.ffmpeg.is_none() {
            egui::CentralPanel::default().show(ui, |ui| self.ffmpeg_missing(ui));
            return;
        }

        self.shortcuts(&ctx);

        let mut want_open = false;
        let mut toggle_play = false;
        if let Some(mut video) = self.video.take() {
            egui::Panel::right("side")
                .exact_size(310.0)
                .resizable(false)
                .show(ui, |ui| self.side_panel(ui, &mut video, &mut want_open));
            egui::Panel::bottom("timeline")
                .show(ui, |ui| timeline_panel(ui, &mut video, !self.exporting(), &mut toggle_play, &mut self.volume));
            egui::CentralPanel::default().show(ui, |ui| self.preview_area(ui, &video, hovering_file));

            if toggle_play {
                video.toggle_play(self.ffmpeg.as_ref().unwrap(), &ctx, &self.volume);
            }

            // Ask for a new frame when the playhead moved (playback brings its own).
            let last_frame = (video.info.duration - video.frame_len()).max(0.0);
            // An audio file's waveform never changes, so it's only requested once.
            let t = if video.info.has_video { video.playhead.min(last_frame) } else { 0.0 };
            if video.player.is_some() && video.info.has_video {
                video.requested = Some(t);
            } else if video.requested != Some(t) {
                video.requested = Some(t);
                self.worker.request(Request {
                    exe: self.ffmpeg.clone().unwrap(),
                    file: video.info.path.clone(),
                    time: t,
                    width: video.preview_w,
                    height: video.preview_h,
                    waveform: !video.info.has_video,
                });
            }
            self.video = Some(video);
        } else {
            egui::CentralPanel::default().show(ui, |ui| self.drop_zone(ui, hovering_file));
        }

        if want_open {
            self.pick_video();
        }
    }
}

impl App {
    fn ffmpeg_missing(&mut self, ui: &mut egui::Ui) {
        ui.vertical_centered(|ui| {
            ui.add_space(ui.available_height() * 0.3);
            ui.heading("ffmpeg not found");
            ui.label("LiteTrimmer needs ffmpeg to do the actual work, but couldn't find it on your PATH.");
            ui.label("Point it at any ffmpeg executable and it'll remember it.");
            ui.add_space(12.0);
            if ui.button(egui::RichText::new("Locate ffmpeg…").size(16.0)).clicked() {
                self.pick_ffmpeg();
            }
            if let Some((msg, _)) = &self.message {
                ui.add_space(8.0);
                ui.colored_label(Color32::LIGHT_RED, msg);
            }
        });
    }

    fn drop_zone(&mut self, ui: &mut egui::Ui, hovering: bool) {
        let rect = ui.available_rect_before_wrap().shrink(24.0);
        let resp = ui.allocate_rect(rect, Sense::click());
        let active = hovering || resp.hovered();
        let painter = ui.painter();
        painter.rect_filled(rect, 16.0, if active { ACCENT.gamma_multiply(0.06) } else { Color32::from_gray(22) });
        painter.rect_stroke(
            rect,
            16.0,
            Stroke::new(2.0, if active { ACCENT } else { Color32::from_gray(60) }),
            StrokeKind::Inside,
        );
        let c = rect.center();
        painter.text(c - vec2(0.0, 18.0), egui::Align2::CENTER_CENTER, "Drop a video or audio file here",
            egui::FontId::proportional(26.0), Color32::from_gray(220));
        painter.text(c + vec2(0.0, 18.0), egui::Align2::CENTER_CENTER, "or click to browse",
            egui::FontId::proportional(16.0), Color32::from_gray(140));
        if let Some((msg, _)) = &self.message {
            painter.text(c + vec2(0.0, 60.0), egui::Align2::CENTER_TOP, msg,
                egui::FontId::proportional(14.0), Color32::LIGHT_RED);
        }
        if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
            self.pick_video();
        }
    }

    fn preview_area(&self, ui: &mut egui::Ui, v: &Video, hovering: bool) {
        let avail = ui.available_rect_before_wrap();
        ui.painter().rect_filled(avail, 0.0, Color32::from_gray(12));
        if let Some(tex) = &v.texture {
            if !v.info.has_video {
                draw_waveform(ui, avail, tex.id(), v);
            } else {
                let size = tex.resolution_vec2();
                let scale = (avail.width() / size.x).min(avail.height() / size.y);
                let rect = Rect::from_center_size(avail.center(), size * scale);
                ui.painter().image(tex.id(), rect, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
            }
        } else {
            ui.painter().text(avail.center(), egui::Align2::CENTER_CENTER, "Loading preview…",
                egui::FontId::proportional(16.0), Color32::GRAY);
        }
        if hovering {
            ui.painter().rect_stroke(avail.shrink(4.0), 12.0, Stroke::new(3.0, ACCENT), StrokeKind::Inside);
        }
    }

    fn shortcuts(&mut self, ctx: &egui::Context) {
        let (Some(v), Some(exe), volume) = (&mut self.video, &self.ffmpeg, &self.volume) else { return };
        if ctx.text_edit_focused() {
            return; // typing in a text field
        }
        // Consume Space so a focused button doesn't also get "clicked" by it.
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Space)) {
            v.toggle_play(exe, ctx, volume);
        }
        let frame = v.frame_len();
        let (mut moved, set_in, set_out) = (false, ctx.input(|i| i.key_pressed(egui::Key::I)), ctx.input(|i| i.key_pressed(egui::Key::O)));
        ctx.input(|i| {
            let step = if i.modifiers.shift { 1.0 } else { frame };
            let before = v.playhead;
            if i.key_pressed(egui::Key::ArrowLeft) {
                v.playhead = (v.playhead - step).max(0.0);
            }
            if i.key_pressed(egui::Key::ArrowRight) {
                v.playhead = (v.playhead + step).min(v.info.duration);
            }
            if i.key_pressed(egui::Key::Home) {
                v.playhead = v.start;
            }
            if i.key_pressed(egui::Key::End) {
                v.playhead = v.end;
            }
            moved = v.playhead != before;
        });
        if moved {
            v.player = None;
        }
        if set_in {
            let t = v.playhead;
            v.set_start(t);
        }
        if set_out {
            let t = v.playhead;
            v.set_end(t);
        }
    }

    /// Output options for videos.
    fn video_output(&mut self, ui: &mut egui::Ui, v: &Video) {
        let short = v.short_side();
        let label_for = |s: Option<u32>| match s {
            None => format!("Original ({}×{})", v.info.width, v.info.height),
            Some(n) => {
                let (w, h) = v.scaled_dims(n);
                format!("{n}p ({w}×{h})")
            }
        };
        ui.horizontal(|ui| {
            ui.label("Resolution");
            egui::ComboBox::from_id_salt("res")
                .width(170.0)
                .selected_text(label_for(self.short_side))
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.short_side, None, label_for(None));
                    for &n in RESOLUTIONS.iter().filter(|&&n| n < short) {
                        ui.selectable_value(&mut self.short_side, Some(n), label_for(Some(n)));
                    }
                });
        });

        ui.checkbox(&mut self.compress, "Compress");
        if v.is_gif() {
            if self.compress {
                self.gif_compression(ui, v);
            }
            ui.label(egui::RichText::new("Stays a GIF, exact cut").small().color(Color32::GRAY));
            return;
        }
        if self.compress {
            ui.horizontal(|ui| {
                let mut mode = self.rate_mode;
                ui.selectable_value(&mut mode, RateMode::Size, "Approximate size");
                ui.selectable_value(&mut mode, RateMode::Bitrate, "Video bitrate");
                self.switch_rate_mode(v, mode);
            });
            ui.horizontal(|ui| {
                let (text, unit) = match self.rate_mode {
                    RateMode::Size => (&mut self.size_text, "MB"),
                    RateMode::Bitrate => (&mut self.bitrate_text, "kbps"),
                };
                ui.add(egui::TextEdit::singleline(text).desired_width(120.0).font(egui::TextStyle::Monospace));
                ui.label(unit);
            });
            if self.video_kbps(v).is_none() {
                let msg = match self.rate_mode {
                    RateMode::Size => "Too small for this clip length (or not a number).",
                    RateMode::Bitrate => "Bitrate must be a number of at least 50.",
                };
                ui.colored_label(Color32::LIGHT_RED, msg);
            }
        }

        if v.info.has_audio {
            ui.checkbox(&mut self.remove_audio, "Remove Audio");
        }

        let settings = self.settings(v, PathBuf::new());
        let other_reencode = settings.short_side.is_some() || settings.video_kbps.is_some() || (settings.has_audio && settings.fade.active());
        ui.add_enabled_ui(!other_reencode, |ui| {
            ui.checkbox(&mut self.accurate_cut, "Frame-accurate cut")
                .on_hover_text("Re-encodes so the cut lands exactly on your frame. Without it, the copy starts at the nearest keyframe before Start.");
        });
        let mode = if settings.reencodes() {
            "Re-encode to H.264 / AAC (MP4)"
        } else {
            "Stream copy: fast & lossless, cuts on keyframes"
        };
        ui.label(egui::RichText::new(mode).small().color(Color32::GRAY));
    }

    /// GIFs have no bitrate: they shrink by ignoring small changes, or with
    /// fewer colors, frames or pixels.
    fn gif_compression(&mut self, ui: &mut egui::Ui, v: &Video) {
        ui.horizontal(|ui| {
            ui.label("Similarity");
            ui.add(egui::Slider::new(&mut self.gif.similarity, 0..=25).suffix("%"))
                .on_hover_text("Ignores pixel changes smaller than this. Higher is smaller, but smears.");
        });
        ui.horizontal(|ui| {
            ui.label("Colors");
            egui::ComboBox::from_id_salt("gif_colors").selected_text(self.gif.colors.to_string()).show_ui(ui, |ui| {
                for &n in GIF_COLORS {
                    ui.selectable_value(&mut self.gif.colors, n, n.to_string());
                }
            });
        });
        let label_for = |f: Option<u32>| f.map_or(format!("Original ({:.0} fps)", v.info.fps), |f| format!("{f} fps"));
        ui.horizontal(|ui| {
            ui.label("Frame rate");
            egui::ComboBox::from_id_salt("gif_fps").selected_text(label_for(self.gif.fps)).show_ui(ui, |ui| {
                ui.selectable_value(&mut self.gif.fps, None, label_for(None));
                for &f in GIF_FPS.iter().filter(|&&f| (f as f64) < v.info.fps) {
                    ui.selectable_value(&mut self.gif.fps, Some(f), label_for(Some(f)));
                }
            });
        });
    }

    /// Output options for audio files: always the source's own format.
    fn audio_output(&mut self, ui: &mut egui::Ui, v: &Video) {
        let settings = self.settings(v, PathBuf::new());
        let lossless = settings.audio_only.as_ref().is_some_and(|a| a.lossless());
        let forced = settings.audio_only.as_ref().is_some_and(|a| a.always_reencodes());
        if !forced {
            ui.add_enabled_ui(!settings.fade.active(), |ui| {
                ui.checkbox(&mut self.accurate_cut, "Exact cut")
                    .on_hover_text("Re-encodes at the same bitrate so the cut lands exactly on your times. Without it, the cut can be off by a few hundredths of a second.");
            });
        }
        let mode = if lossless {
            "Lossless, exact cut"
        } else if settings.reencodes() {
            "Exact cut: re-encode, same format and bitrate"
        } else {
            "Stream copy: fast & lossless"
        };
        ui.label(egui::RichText::new(mode).small().color(Color32::GRAY));
    }

    fn side_panel(&mut self, ui: &mut egui::Ui, v: &mut Video, want_open: &mut bool) {
        let busy = self.exporting();
        ui.add_space(6.0);

        // ---- file
        let name = v.info.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        ui.horizontal(|ui| {
            ui.add(egui::Label::new(egui::RichText::new(&name).strong().size(15.0)).truncate())
                .on_hover_text(v.info.path.display().to_string());
        });
        let format = if v.info.has_video {
            format!("{}×{} · {:.2} fps · {}", v.info.width, v.info.height, v.info.fps, v.info.video_codec)
        } else {
            let rate = v.info.audio_kbps.map(|k| format!(" · {k:.0} kbps")).unwrap_or_default();
            format!("Audio · {}{rate}", v.info.audio_codec)
        };
        ui.label(
            egui::RichText::new(format!(
                "{format}\n{} · {}",
                ffmpeg::format_time(v.info.duration), format_size(v.info.file_size as f64),
            ))
            .small()
            .color(Color32::GRAY),
        );
        if ui.add_enabled(!busy, egui::Button::new("Open another…")).clicked() {
            *want_open = true;
        }
        ui.separator();

        // ---- trim
        section(ui, "Trim");
        egui::Grid::new("trim").num_columns(3).spacing([8.0, 8.0]).show(ui, |ui| {
            ui.label("Start");
            if let Some(t) = time_field(ui, &mut v.start_text, v.start) {
                v.set_start(t);
            }
            if ui.button("⏵ playhead").on_hover_text("Set start to the playhead (I)").clicked() {
                let t = v.playhead;
                v.set_start(t);
            }
            ui.end_row();
            ui.label("End");
            if let Some(t) = time_field(ui, &mut v.end_text, v.end) {
                v.set_end(t);
            }
            if ui.button("⏵ playhead").on_hover_text("Set end to the playhead (O)").clicked() {
                let t = v.playhead;
                v.set_end(t);
            }
            ui.end_row();
            ui.label("Length");
            ui.label(egui::RichText::new(ffmpeg::format_time(v.len())).monospace().color(ACCENT));
            ui.end_row();
            if v.info.has_audio && !(v.info.has_video && self.remove_audio) {
                let (mut fade, len) = (v.fade, v.len());
                let max = (len - fade.fade_out, len - fade.fade_in);
                for (label, value, max) in [("Fade in", &mut fade.fade_in, max.0), ("Fade out", &mut fade.fade_out, max.1)] {
                    ui.label(label);
                    ui.add(egui::DragValue::new(value).speed(0.02).range(0.0..=max.max(0.0)).max_decimals(2).suffix(" s"))
                        .on_hover_text("Fades the sound. Drag or click to type, or Alt + drag on the timeline.");
                    ui.end_row();
                }
                if fade != v.fade {
                    v.set_fade(fade);
                }
            }
        });
        if v.info.has_video && v.info.has_audio && !self.remove_audio && v.fade.active() {
            ui.label(egui::RichText::new("Fades the sound only, not the picture.").small().color(Color32::GRAY));
        }
        ui.separator();

        // ---- output
        section(ui, "Output");
        if v.info.has_video {
            self.video_output(ui, v);
        } else {
            self.audio_output(ui, v);
        }
        ui.separator();

        // ---- destination
        section(ui, "Destination");
        let was = self.custom_out;
        ui.add_enabled_ui(!busy, |ui| ui.checkbox(&mut self.custom_out, "Custom output folder"));
        if self.custom_out && !was && self.out_dir.is_none() && !self.pick_out_dir() {
            self.custom_out = false; // cancelled the picker
        }
        if self.custom_out != was {
            config::save("custom_output", if self.custom_out { "1" } else { "0" });
        }
        if self.custom_out {
            ui.horizontal(|ui| {
                if ui.add_enabled(!busy, egui::Button::new("Browse…")).clicked() {
                    self.pick_out_dir();
                }
                let d = self.out_dir.as_ref().map(|d| d.display().to_string()).unwrap_or_default();
                ui.add(egui::Label::new(egui::RichText::new(&d).small()).truncate()).on_hover_text(d);
            });
        }
        let out_name = self.output_path(v).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let where_ = if self.custom_out { "" } else { " (next to the original)" };
        ui.label(egui::RichText::new(format!("→ {out_name}{where_}")).small().color(Color32::GRAY));
        ui.separator();

        // ---- estimate + export
        let (bytes, rough) = self.estimate(v);
        ui.horizontal(|ui| {
            ui.label("Expected size");
            ui.label(egui::RichText::new(format!("≈ {}", format_size(bytes))).size(20.0).strong().color(ACCENT));
        });
        if rough {
            ui.label(egui::RichText::new("Rough guess: quality-based encodes vary a lot by content.").small().color(Color32::GRAY));
        }
        ui.add_space(6.0);

        let can_export = !busy && (!self.compress || !v.info.has_video || v.is_gif() || self.video_kbps(v).is_some());
        let export = ui.add_enabled(
            can_export,
            egui::Button::new(egui::RichText::new("Export").size(18.0).strong().color(Color32::BLACK))
                .fill(ACCENT)
                .min_size(vec2(ui.available_width(), 40.0)),
        );
        if export.clicked() {
            self.start_export(v);
        }

        let state = self.export_state.lock().unwrap().clone();
        match state {
            ExportState::Idle => {}
            ExportState::Running { progress } => {
                ui.add(egui::ProgressBar::new(progress).show_percentage().animate(true));
                if ui.button("Cancel").clicked() {
                    self.cancel.store(true, Ordering::Relaxed);
                }
            }
            ExportState::Done { output } => {
                let size = std::fs::metadata(&output).map(|m| m.len() as f64).unwrap_or(0.0);
                ui.colored_label(Color32::LIGHT_GREEN, format!("Saved · {}", format_size(size)));
                if ui.link(output.display().to_string()).on_hover_text("Show in folder").clicked() {
                    reveal(&output);
                }
            }
            ExportState::Cancelled => {
                ui.colored_label(Color32::GRAY, "Export cancelled.");
            }
            ExportState::Failed(err) => {
                ui.colored_label(Color32::LIGHT_RED, "Export failed:");
                egui::ScrollArea::vertical().max_height(120.0).show(ui, |ui| {
                    ui.label(egui::RichText::new(err).monospace().small());
                });
            }
        }
        if let Some((msg, is_err)) = &self.message {
            ui.colored_label(if *is_err { Color32::LIGHT_RED } else { Color32::GRAY }, msg);
        }

        // ---- ffmpeg location, pinned to the bottom
        ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if ui.add_enabled(!busy, egui::Button::new("Change…").small()).clicked() {
                    self.pick_ffmpeg();
                }
                let p = self.ffmpeg.as_ref().map(|p| p.display().to_string()).unwrap_or_default();
                ui.add(egui::Label::new(egui::RichText::new(format!("ffmpeg: {p}")).small().color(Color32::GRAY)).truncate())
                    .on_hover_text(p);
            });
        });
    }
}

/// The waveform, lined up with the timeline below it: trim range lit, rest dimmed.
fn draw_waveform(ui: &egui::Ui, avail: Rect, tex: egui::TextureId, v: &Video) {
    let size = vec2(avail.width() - 2.0 * HANDLE_W, (avail.height() * 0.8).min(320.0));
    let rect = Rect::from_center_size(avail.center(), size);
    let x_of = |t: f64| rect.left() + (t / v.info.duration) as f32 * rect.width();
    let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
    ui.painter().image(tex, rect, uv, Color32::from_gray(70));
    let sel = Rect::from_min_max(pos2(x_of(v.start), rect.top()), pos2(x_of(v.end), rect.bottom()));
    ui.painter().rect_filled(sel, 0.0, ACCENT.gamma_multiply(0.06));
    // The lit part as a strip whose height follows the fades (the picture has a
    // square-root scale, so the height does too).
    let mut mesh = egui::Mesh::with_texture(tex);
    for t in fade_points(v) {
        let h = (v.fade.gain(t - v.start, v.len()) as f32).sqrt() * rect.height() / 2.0;
        let u = (t / v.info.duration) as f32;
        for (y, uv_y) in [(rect.center().y - h, 0.0), (rect.center().y + h, 1.0)] {
            mesh.vertices.push(egui::epaint::Vertex { pos: pos2(x_of(t), y), uv: pos2(u, uv_y), color: ACCENT });
        }
        let n = mesh.vertices.len() as u32;
        if n >= 4 {
            mesh.add_triangle(n - 4, n - 3, n - 2);
            mesh.add_triangle(n - 3, n - 2, n - 1);
        }
    }
    ui.painter().add(mesh);
    let x = x_of(v.playhead);
    ui.painter().line_segment([pos2(x, rect.top()), pos2(x, rect.bottom())], Stroke::new(2.0, Color32::WHITE));
}

/// Times across the trim range, dense where the volume is changing.
fn fade_points(v: &Video) -> Vec<f64> {
    const STEPS: usize = 24;
    let steps = |from: f64, len: f64| (0..=STEPS).map(move |i| from + len * i as f64 / STEPS as f64);
    steps(v.start, v.fade.fade_in).chain(steps(v.end - v.fade.fade_out, v.fade.fade_out)).collect()
}

fn section(ui: &mut egui::Ui, title: &str) {
    ui.label(egui::RichText::new(title.to_uppercase()).small().strong().color(Color32::from_gray(150)));
}

/// A time text box. Returns the new value once the user commits (Enter / click away).
fn time_field(ui: &mut egui::Ui, text: &mut String, value: f64) -> Option<f64> {
    let resp = ui.add(
        egui::TextEdit::singleline(text)
            .desired_width(110.0)
            .font(egui::TextStyle::Monospace),
    );
    let committed = if resp.lost_focus() { ffmpeg::parse_time(text) } else { None };
    if !resp.has_focus() && committed.is_none() {
        *text = ffmpeg::format_time(value);
    }
    committed
}

fn reveal(path: &Path) {
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("explorer").arg(format!("/select,{}", path.display())).spawn();
    }
    #[cfg(not(windows))]
    if let Some(dir) = path.parent() {
        let _ = std::process::Command::new(if cfg!(target_os = "macos") { "open" } else { "xdg-open" }).arg(dir).spawn();
    }
}

// ====================================================================== timeline

const HANDLE_W: f32 = 10.0;

fn timeline_panel(ui: &mut egui::Ui, v: &mut Video, enabled: bool, toggle_play: &mut bool, volume: &mut Volume) {
    ui.add_space(6.0);
    ui.horizontal(|ui| {
        let label = if v.player.is_some() { "⏸ Pause" } else { "▶ Play" };
        if ui.add_sized([86.0, 26.0], egui::Button::new(label)).on_hover_text("Play the trimmed range (Space)").clicked() {
            *toggle_play = true;
        }
        if v.info.has_audio {
            volume_control(ui, volume);
        }
        ui.label(egui::RichText::new(ffmpeg::format_time(v.playhead)).monospace().size(15.0));
        ui.label(egui::RichText::new(format!("/ {}", ffmpeg::format_time(v.info.duration))).monospace().color(Color32::GRAY));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| help_icon(ui));
    });

    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 58.0), Sense::click_and_drag());
    let track = Rect::from_min_max(
        pos2(rect.left() + HANDLE_W, rect.top() + 10.0),
        pos2(rect.right() - HANDLE_W, rect.bottom() - 6.0),
    );
    let dur = v.info.duration.max(0.001);
    let x_of = |t: f64| track.left() + (t / dur) as f32 * track.width();
    let t_of = |x: f32| (((x - track.left()) / track.width()).clamp(0.0, 1.0) as f64) * dur;

    // ---- interaction
    if enabled {
        let pointer = resp.interact_pointer_pos().or(resp.hover_pos());
        let near = |p: Pos2| -> Drag {
            let ds = (p.x - (x_of(v.start) - HANDLE_W / 2.0)).abs();
            let de = (p.x - (x_of(v.end) + HANDLE_W / 2.0)).abs();
            if ds.min(de) > HANDLE_W {
                Drag::Playhead
            } else if ds < de || (ds == de && p.x < x_of(v.start)) {
                Drag::Start
            } else {
                Drag::End
            }
        };
        if let Some(p) = pointer {
            // Alt + drag sets the fade at whichever end is closer.
            let alt = v.info.has_audio && ui.input(|i| i.modifiers.alt);
            if resp.hovered() && (alt || matches!(near(p), Drag::Start | Drag::End)) {
                ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
            }
            if resp.drag_started() {
                v.drag = if !alt {
                    near(p)
                } else if p.x < (x_of(v.start) + x_of(v.end)) / 2.0 {
                    Drag::FadeIn
                } else {
                    Drag::FadeOut
                };
            }
            if resp.drag_started() || resp.clicked() {
                v.player = None;
            }
            if resp.dragged() || resp.clicked() {
                let mut t = t_of(p.x);
                // Shift keeps the playhead inside the trim range.
                if ui.input(|i| i.modifiers.shift) {
                    t = t.clamp(v.start, v.end);
                }
                match if resp.clicked() { Drag::Playhead } else { v.drag } {
                    Drag::Start => v.set_start(t),
                    Drag::End => v.set_end(t),
                    Drag::Playhead => v.playhead = t,
                    Drag::FadeIn => {
                        let max = v.len() - v.fade.fade_out;
                        v.set_fade(Fade { fade_in: (t - v.start).min(max), ..v.fade });
                    }
                    Drag::FadeOut => v.set_fade(Fade { fade_out: v.end - t, ..v.fade }),
                    Drag::None => {}
                }
            }
        }
        if resp.drag_stopped() {
            v.drag = Drag::None;
        }
    }

    // ---- drawing
    let painter = ui.painter_at(rect.expand(2.0));
    painter.rect_filled(track, 6.0, Color32::from_gray(30));

    // Rough second / minute ticks.
    let step = [1.0, 5.0, 10.0, 30.0, 60.0, 300.0, 600.0, 1800.0]
        .into_iter()
        .find(|s| track.width() / (dur / s) as f32 > 60.0)
        .unwrap_or(3600.0);
    let mut t = 0.0;
    while t <= dur {
        let x = x_of(t);
        painter.line_segment([pos2(x, track.bottom() - 6.0), pos2(x, track.bottom())], Stroke::new(1.0, Color32::from_gray(70)));
        t += step;
    }

    let (xs, xe) = (x_of(v.start), x_of(v.end));
    let sel = Rect::from_min_max(pos2(xs, track.top()), pos2(xe, track.bottom()));
    painter.rect_filled(sel, 0.0, ACCENT.gamma_multiply(0.18));
    painter.line_segment([sel.left_top(), sel.right_top()], Stroke::new(2.0, ACCENT));
    painter.line_segment([sel.left_bottom(), sel.right_bottom()], Stroke::new(2.0, ACCENT));

    // Volume curve, with everything above it (the faded-away part) darkened.
    if v.fade.active() {
        let y_of = |t: f64| sel.bottom() - 2.0 - v.fade.gain(t - v.start, v.len()) as f32 * (sel.height() - 4.0);
        let curve: Vec<Pos2> = fade_points(v).into_iter().map(|t| pos2(x_of(t), y_of(t))).collect();
        let mut shade = egui::Mesh::default();
        for (i, p) in curve.iter().enumerate() {
            shade.colored_vertex(pos2(p.x, sel.top() + 1.0), Color32::from_black_alpha(130));
            shade.colored_vertex(*p, Color32::from_black_alpha(130));
            if i > 0 {
                let n = 2 * i as u32;
                shade.add_triangle(n - 2, n - 1, n);
                shade.add_triangle(n - 1, n, n + 1);
            }
        }
        painter.add(shade);
        painter.add(egui::Shape::line(curve, Stroke::new(1.5, ACCENT)));
    }

    let handle = |x: f32, left: bool, active: bool| {
        let r = if left {
            Rect::from_min_max(pos2(x - HANDLE_W, track.top() - 2.0), pos2(x, track.bottom() + 2.0))
        } else {
            Rect::from_min_max(pos2(x, track.top() - 2.0), pos2(x + HANDLE_W, track.bottom() + 2.0))
        };
        let radius = if left {
            CornerRadius { nw: 4, sw: 4, ne: 0, se: 0 }
        } else {
            CornerRadius { nw: 0, sw: 0, ne: 4, se: 4 }
        };
        painter.rect_filled(r, radius, if active { Color32::WHITE } else { ACCENT });
        let c = r.center();
        for dx in [-1.5, 1.5] {
            painter.line_segment([pos2(c.x + dx, c.y - 6.0), pos2(c.x + dx, c.y + 6.0)], Stroke::new(1.0, Color32::from_black_alpha(140)));
        }
    };
    handle(xs, true, v.drag == Drag::Start);
    handle(xe, false, v.drag == Drag::End);

    // Playhead.
    let xp = x_of(v.playhead);
    painter.line_segment([pos2(xp, rect.top() + 2.0), pos2(xp, rect.bottom())], Stroke::new(2.0, Color32::WHITE));
    painter.add(egui::Shape::convex_polygon(
        vec![pos2(xp - 6.0, rect.top()), pos2(xp + 6.0, rect.top()), pos2(xp, rect.top() + 8.0)],
        Color32::WHITE,
        Stroke::NONE,
    ));
    ui.add_space(6.0);
}

/// Round "?" badge; hovering lists the controls.
fn help_icon(ui: &mut egui::Ui) {
    let (rect, resp) = ui.allocate_exact_size(vec2(22.0, 22.0), Sense::hover());
    let color = if resp.hovered() { ACCENT } else { Color32::from_gray(140) };
    ui.painter().circle_stroke(rect.center(), 10.0, Stroke::new(1.5, color));
    ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, "?", egui::FontId::proportional(14.0), color);
    resp.on_hover_ui(|ui| {
        ui.label(egui::RichText::new("Controls").strong());
        egui::Grid::new("keys").num_columns(2).spacing([16.0, 4.0]).show(ui, |ui| {
            for (key, what) in [
                ("Shift + drag", "Holding Shift constrains the playhead within the trim range"),
                ("Alt + drag", "Fade the sound in or out, from the nearer end"),
                ("Space", "Play / pause the trimmed range"),
                ("← / →", "Step one frame (50 ms for audio)"),
                ("Shift + ← / →", "Step one second"),
                ("I / O", "Set start / end at the playhead"),
                ("Home / End", "Jump to start / end"),
            ] {
                ui.label(egui::RichText::new(key).monospace());
                ui.label(what);
                ui.end_row();
            }
        });
    });
}

// ====================================================================== volume

/// Speaker icon: click toggles mute, hovering pops up a vertical 0–100% slider.
fn volume_control(ui: &mut egui::Ui, vol: &mut Volume) {
    let (rect, resp) = ui.allocate_exact_size(vec2(30.0, 26.0), Sense::click());
    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    if resp.clicked() {
        vol.muted = !vol.muted;
        if !vol.muted && vol.level <= 0.0 {
            vol.level = 0.5; // unmuting at 0% would still be silent
        }
        vol.apply();
        vol.save();
    }
    let hot = resp.hovered() || vol.open;
    draw_speaker(ui.painter(), rect, if vol.muted { 0.0 } else { vol.level }, vol.muted, if hot { ACCENT } else { Color32::from_gray(200) });

    if resp.hovered() {
        vol.open = true;
    }
    if !vol.open {
        return;
    }

    let ctx = ui.ctx().clone();
    let popup = egui::Area::new(egui::Id::unique("volume_popup"))
        .order(egui::Order::Foreground)
        .pivot(egui::Align2::CENTER_BOTTOM)
        .fixed_pos(pos2(rect.center().x, rect.top() - 4.0))
        .show(&ctx, |ui| {
            egui::Frame::popup(ui.style()).show(ui, |ui| {
                ui.set_width(44.0);
                ui.vertical_centered(|ui| {
                    let shown = if vol.muted { 0.0 } else { vol.level };
                    ui.label(egui::RichText::new(format!("{:.0}%", shown * 100.0)).small().monospace());
                    ui.spacing_mut().slider_width = 120.0;
                    let mut level = shown;
                    let r = ui.add(egui::Slider::new(&mut level, 0.0..=1.0).vertical().show_value(false));
                    if r.changed() {
                        vol.level = level;
                        vol.muted = false;
                        vol.apply();
                    }
                    r.dragged()
                })
                .inner
            })
            .inner
        });
    let dragging = popup.inner;

    // Stay open while the pointer is over the icon, the popup, or the gap between them.
    let zone = popup.response.rect.union(rect).expand(6.0);
    let inside = ctx.pointer_hover_pos().is_some_and(|p| zone.contains(p));
    if !inside && !dragging {
        vol.open = false;
        vol.save();
    }
}

fn draw_speaker(painter: &egui::Painter, rect: Rect, level: f32, muted: bool, color: Color32) {
    let c = rect.center() - vec2(5.0, 0.0);
    // Body + cone.
    painter.rect_filled(Rect::from_center_size(c - vec2(4.0, 0.0), vec2(4.0, 7.0)), 1.0, color);
    painter.add(egui::Shape::convex_polygon(
        vec![pos2(c.x - 2.0, c.y - 3.5), pos2(c.x + 4.0, c.y - 8.0), pos2(c.x + 4.0, c.y + 8.0), pos2(c.x - 2.0, c.y + 3.5)],
        color,
        Stroke::NONE,
    ));
    let stroke = Stroke::new(1.8, color);
    if muted {
        let x = c.x + 11.0;
        painter.line_segment([pos2(x - 3.5, c.y - 3.5), pos2(x + 3.5, c.y + 3.5)], stroke);
        painter.line_segment([pos2(x - 3.5, c.y + 3.5), pos2(x + 3.5, c.y - 3.5)], stroke);
        return;
    }
    // Sound waves: none at 0%, one up to 50%, two above.
    let waves = if level <= 0.0 { 0 } else if level < 0.5 { 1 } else { 2 };
    for i in 0..waves {
        let r = 6.0 + i as f32 * 4.5;
        let points: Vec<Pos2> = (0..=12)
            .map(|k| {
                let a = -0.9 + 1.8 * k as f32 / 12.0;
                pos2(c.x + 4.0 + r * a.cos(), c.y + r * a.sin())
            })
            .collect();
        painter.add(egui::Shape::line(points, stroke));
    }
}
