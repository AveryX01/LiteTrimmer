//! Everything that talks to ffmpeg: finding it, probing a file,
//! grabbing preview frames / waveforms and running the actual export.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// A `Command` that never flashes a console window on Windows.
pub fn command(exe: &Path) -> Command {
    let mut cmd = Command::new(exe);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

// ---------------------------------------------------------------- locating

/// True if `exe` runs and answers `-version`.
pub fn is_valid(exe: &Path) -> bool {
    command(exe)
        .arg("-version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Remember a user-chosen ffmpeg for next launch.
pub fn save_path(exe: &Path) {
    crate::config::save("ffmpeg_path", &exe.to_string_lossy());
}

/// Look for ffmpeg: saved choice, next to our exe, PATH, then common install spots.
/// Never downloads anything.
pub fn detect() -> Option<PathBuf> {
    let exe_name = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
    let mut candidates: Vec<PathBuf> = Vec::new();

    if let Some(saved) = crate::config::load("ffmpeg_path") {
        candidates.push(PathBuf::from(saved));
    }
    if let Some(dir) = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)) {
        candidates.push(dir.join(exe_name));
    }
    if let Some(path) = std::env::var_os("PATH") {
        candidates.extend(std::env::split_paths(&path).map(|d| d.join(exe_name)));
    }
    if cfg!(windows) {
        let env = |k: &str| std::env::var_os(k).map(PathBuf::from);
        if let Some(local) = env("LOCALAPPDATA") {
            candidates.push(local.join(r"Microsoft\WinGet\Links\ffmpeg.exe"));
        }
        if let Some(home) = env("USERPROFILE") {
            candidates.push(home.join(r"scoop\shims\ffmpeg.exe"));
        }
        candidates.push(PathBuf::from(r"C:\ProgramData\chocolatey\bin\ffmpeg.exe"));
        candidates.push(PathBuf::from(r"C:\ffmpeg\bin\ffmpeg.exe"));
        candidates.push(PathBuf::from(r"C:\Program Files\ffmpeg\bin\ffmpeg.exe"));
    }

    candidates.into_iter().find(|p| p.is_file() && is_valid(p))
}

// ---------------------------------------------------------------- probing

#[derive(Clone, Debug, Default)]
pub struct VideoInfo {
    pub path: PathBuf,
    /// False for audio files (mp3, wav, ...), including ones with cover art.
    pub has_video: bool,
    pub duration: f64,
    /// Display size (rotation already applied).
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub file_size: u64,
    pub video_kbps: Option<f64>,
    pub audio_kbps: Option<f64>,
    pub has_audio: bool,
    pub video_codec: String,
    pub audio_codec: String,
}

/// "Frames" per second for audio files: the arrow keys step 50 ms.
const AUDIO_STEP_FPS: f64 = 20.0;

/// The codec name right after `Video:` / `Audio:`.
fn codec_name(after: &str) -> String {
    after.split([',', ' ']).find(|s| !s.is_empty()).unwrap_or("").to_string()
}

/// Probe a file by parsing `ffmpeg -i` output (works without ffprobe).
pub fn probe(exe: &Path, file: &Path) -> Result<VideoInfo, String> {
    let out = command(exe)
        .args(["-hide_banner", "-i"])
        .arg(file)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("Couldn't run ffmpeg: {e}"))?;
    let text = String::from_utf8_lossy(&out.stderr);

    let mut info = VideoInfo {
        path: file.to_path_buf(),
        file_size: std::fs::metadata(file).map(|m| m.len()).unwrap_or(0),
        ..Default::default()
    };
    let mut rotation = 0.0f64;
    let mut found_video = false;

    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("Duration:") {
            let stamp = rest.split(',').next().unwrap_or("").trim();
            info.duration = parse_time(stamp).unwrap_or(0.0);
        } else if line.starts_with("Stream #") && line.contains("Video:") && !found_video {
            // Skip cover art / thumbnails embedded as video streams.
            if line.contains("(attached pic)") {
                continue;
            }
            found_video = true;
            let after = &line[line.find("Video:").unwrap() + 6..];
            info.video_codec = codec_name(after);
            for tok in after.split([',', ' ', '[', ']']) {
                if let Some((w, h)) = tok.split_once('x') {
                    if let (Ok(w), Ok(h)) = (w.parse::<u32>(), h.parse::<u32>()) {
                        if w > 0 && h > 0 && info.width == 0 {
                            info.width = w;
                            info.height = h;
                        }
                    }
                }
            }
            info.fps = number_before(after, " fps").or_else(|| number_before(after, " tbr")).unwrap_or(30.0);
            info.video_kbps = number_before(after, " kb/s");
        } else if line.starts_with("Stream #") && line.contains("Audio:") && !info.has_audio {
            info.has_audio = true;
            info.audio_codec = codec_name(&line[line.find("Audio:").unwrap() + 6..]);
            info.audio_kbps = number_before(line, " kb/s");
        } else if let Some(i) = line.find("rotation of ") {
            if found_video && rotation == 0.0 {
                rotation = number_before(&line[i + 12..], " degrees").unwrap_or(0.0);
            }
        }
    }

    info.has_video = found_video;
    if !found_video && info.has_audio {
        info.fps = AUDIO_STEP_FPS;
    } else if info.width == 0 {
        let last = text.lines().last().unwrap_or("").trim().to_string();
        return Err(if last.is_empty() { "No video or audio found.".into() } else { last });
    }
    if info.duration <= 0.0 {
        return Err("Couldn't read the file's duration.".into());
    }
    // ffmpeg auto-rotates when decoding, so swap the reported size for portrait phone clips.
    if (rotation.abs() - 90.0).abs() < 1.0 || (rotation.abs() - 270.0).abs() < 1.0 {
        std::mem::swap(&mut info.width, &mut info.height);
    }
    Ok(info)
}

/// The number written directly before `suffix`, e.g. `"29.97"` in `"29.97 fps"`.
fn number_before(text: &str, suffix: &str) -> Option<f64> {
    let end = text.find(suffix)?;
    let start = text[..end].rfind([' ', ',']).map_or(0, |i| i + 1);
    text[start..end].trim().parse().ok()
}

// ---------------------------------------------------------------- time strings

/// Accepts `83`, `83.5`, `1:23.5`, `01:01:23.500`.
pub fn parse_time(s: &str) -> Option<f64> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let mut total = 0.0;
    let parts: Vec<&str> = s.split(':').collect();
    if parts.len() > 3 {
        return None;
    }
    for part in &parts {
        let v: f64 = part.trim().parse().ok()?;
        if v < 0.0 {
            return None;
        }
        total = total * 60.0 + v;
    }
    Some(total)
}

pub fn format_time(t: f64) -> String {
    let ms_total = (t.max(0.0) * 1000.0).round() as u64;
    let (h, rem) = (ms_total / 3_600_000, ms_total % 3_600_000);
    let (m, rem) = (rem / 60_000, rem % 60_000);
    let (s, ms) = (rem / 1000, rem % 1000);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}.{ms:03}")
    } else {
        format!("{m}:{s:02}.{ms:03}")
    }
}

// ---------------------------------------------------------------- preview frames

/// Decode one RGBA frame at `time`, scaled to exactly `w`x`h`.
pub fn grab_frame(exe: &Path, file: &Path, time: f64, w: u32, h: u32) -> Option<Vec<u8>> {
    let out = command(exe)
        .args(["-hide_banner", "-loglevel", "error", "-ss", &format!("{time:.3}"), "-i"])
        .arg(file)
        .args([
            "-frames:v", "1",
            "-an", "-sn",
            "-vf", &format!("scale={w}:{h}:flags=bilinear"),
            "-f", "rawvideo",
            "-pix_fmt", "rgba",
            "-",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let want = (w * h * 4) as usize;
    (out.stdout.len() >= want).then(|| out.stdout[..want].to_vec())
}

/// Draw the whole file's waveform, white on transparent, as `w`x`h` RGBA.
pub fn grab_waveform(exe: &Path, file: &Path, w: u32, h: u32) -> Option<Vec<u8>> {
    let filter = format!(
        "[0:a:0]aformat=channel_layouts=mono,showwavespic=s={w}x{h}:colors=white:scale=sqrt:draw=full:filter=peak,format=rgba"
    );
    let out = command(exe)
        .args(["-hide_banner", "-loglevel", "error", "-i"])
        .arg(file)
        .args(["-filter_complex", &filter, "-frames:v", "1", "-f", "rawvideo", "-pix_fmt", "rgba", "-"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let want = (w * h * 4) as usize;
    (out.stdout.len() >= want).then(|| out.stdout[..want].to_vec())
}

// ---------------------------------------------------------------- export

/// How to write a GIF. The defaults only trim; anything else shrinks it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GifSettings {
    /// Palette size, 2..=256.
    pub colors: u32,
    /// `None` = keep the source timing.
    pub fps: Option<u32>,
    /// Pixels keep their old color until it changes by more than this percentage.
    pub similarity: u32,
}

impl Default for GifSettings {
    fn default() -> Self {
        Self { colors: 256, fps: None, similarity: 0 }
    }
}

#[derive(Clone, Debug)]
pub struct Gif {
    pub settings: GifSettings,
    /// Output size.
    pub width: u32,
    pub height: u32,
    pub source_fps: f64,
}

impl Gif {
    fn out_fps(&self) -> f64 {
        // GIF delays are whole hundredths of a second; 50 fps is the practical limit.
        self.settings.fps.map_or(self.source_fps, f64::from).clamp(1.0, 50.0)
    }

    fn filter(&self) -> String {
        let scale = format!("scale={}:{}", self.width, self.height);
        // Raw frames carry no timing, so holding pixels needs a constant rate.
        if self.settings.fps.is_some() || self.settings.similarity > 0 {
            format!("fps={:.3},{scale}", self.out_fps())
        } else {
            scale
        }
    }
}

/// Update `held` to `new`, except where a pixel changed by no more than `threshold`.
/// Comparing with what's shown (not the previous frame) means slow drifts still get through.
fn hold_similar(held: &mut [u8], new: &[u8], threshold: u8) {
    for (h, n) in held.chunks_exact_mut(4).zip(new.chunks_exact(4)) {
        if h.iter().zip(n).any(|(a, b)| a.abs_diff(*b) > threshold) {
            h.copy_from_slice(n);
        }
    }
}

/// Decode the GIF, hold similar pixels, and pipe the frames into the encoder.
/// Ends when the clip does, or when the encoder goes away (cancelled / failed).
fn feed_held_frames(exe: &Path, s: &ExportSettings, gif: &Gif, mut encoder: impl Write) -> Option<()> {
    let mut decoder = command(exe)
        .args(["-hide_banner", "-loglevel", "error"])
        .args(s.gif_input())
        .args(["-vf", &gif.filter(), "-f", "rawvideo", "-pix_fmt", "rgba", "-"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut out = decoder.stdout.take()?;
    let threshold = (gif.settings.similarity.min(100) * 255 / 100) as u8;
    let mut new = vec![0u8; (gif.width * gif.height * 4) as usize];
    let mut held: Option<Vec<u8>> = None;
    while out.read_exact(&mut new).is_ok() {
        let frame = held.get_or_insert_with(|| new.clone());
        hold_similar(frame, &new, threshold);
        if encoder.write_all(frame).is_err() {
            break;
        }
    }
    let _ = decoder.kill();
    let _ = decoder.wait();
    Some(())
}

/// Sound fade lengths in seconds, at the start and end of the trim range.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Fade {
    pub fade_in: f64,
    pub fade_out: f64,
}

impl Fade {
    pub fn active(&self) -> bool {
        self.fade_in > 0.0 || self.fade_out > 0.0
    }

    /// Volume (0..=1) at `t` seconds into a clip of `len` seconds. Same ease
    /// in/out curve as ffmpeg's `hsin`, for drawing.
    pub fn gain(&self, t: f64, len: f64) -> f64 {
        let ease = |x: f64| (1.0 - (x.clamp(0.0, 1.0) * std::f64::consts::PI).cos()) / 2.0;
        let up = if self.fade_in > 0.0 { ease(t / self.fade_in) } else { 1.0 };
        let down = if self.fade_out > 0.0 { ease((len - t) / self.fade_out) } else { 1.0 };
        up * down
    }

    /// Audio filter for a clip of `len` seconds, when decoding begins `offset` seconds into it.
    pub fn filter(&self, len: f64, offset: f64) -> Option<String> {
        if !self.active() {
            return None;
        }
        // Shift timestamps so the fades are placed relative to the clip, then back to 0.
        let mut f = format!("asetpts=PTS-STARTPTS+{offset:.4}/TB");
        if self.fade_in > 0.0 {
            f += &format!(",afade=t=in:st=0:d={:.4}:curve=hsin", self.fade_in);
        }
        if self.fade_out > 0.0 {
            f += &format!(",afade=t=out:st={:.4}:d={:.4}:curve=hsin", (len - self.fade_out).max(0.0), self.fade_out);
        }
        Some(f + ",asetpts=PTS-STARTPTS")
    }
}

/// What an audio-only source is made of, so a re-encode can match it.
#[derive(Clone, Debug)]
pub struct AudioSource {
    pub codec: String,
    pub kbps: Option<f64>,
}

impl AudioSource {
    /// Re-encoding these loses nothing, so they always get sample-exact cuts.
    /// (Stream-copied FLAC would also keep the original's length in its header.)
    pub fn lossless(&self) -> bool {
        self.codec.starts_with("pcm_") || matches!(self.codec.as_str(), "flac" | "alac")
    }

    /// Never stream-copied. Vorbis copies start on a page boundary, which can
    /// leave up to a second of extra sound before Start.
    pub fn always_reencodes(&self) -> bool {
        self.lossless() || self.codec == "vorbis"
    }

    /// ffmpeg encoder that writes this codec, if it isn't just the default.
    fn encoder(&self) -> Option<&str> {
        match self.codec.as_str() {
            "mp3" => Some("libmp3lame"),
            "vorbis" => Some("libvorbis"),
            "opus" => Some("libopus"),
            "aac" => Some("aac"),
            c if self.lossless() => Some(c),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct ExportSettings {
    pub input: PathBuf,
    pub output: PathBuf,
    pub start: f64,
    pub end: f64,
    /// Target size of the short side (720 = "720p"), `None` = keep source size.
    pub short_side: Option<u32>,
    /// Source is taller than wide, so the short side is the width.
    pub portrait: bool,
    /// Target video bitrate in kbps, `None` = quality-based (CRF).
    pub video_kbps: Option<u32>,
    /// Re-encode even with no scale/bitrate, for frame-accurate cuts.
    pub force_reencode: bool,
    /// Keep an audio track. False if the source has none or the user removed it.
    pub has_audio: bool,
    /// Sound fades. Ignored without audio.
    pub fade: Fade,
    /// Set for audio files; the video settings above are then ignored.
    pub audio_only: Option<AudioSource>,
    /// Set for GIFs, which stay GIFs; bitrate and audio settings are then ignored.
    pub gif: Option<Gif>,
}

pub const AUDIO_KBPS: u32 = 128;

impl ExportSettings {
    fn fades(&self) -> bool {
        self.has_audio && self.fade.active()
    }

    pub fn reencodes(&self) -> bool {
        if self.fades() {
            return true; // changing the sound needs a re-encode
        }
        if let Some(src) = &self.audio_only {
            return self.force_reencode || src.always_reencodes();
        }
        self.gif.is_some() || self.force_reencode || self.short_side.is_some() || self.video_kbps.is_some()
    }

    fn scale_filter(&self) -> Option<String> {
        self.short_side.map(|n| if self.portrait { format!("scale={n}:-2") } else { format!("scale=-2:{n}") })
    }

    /// Reads the trim range of the input.
    fn gif_input(&self) -> Vec<String> {
        let mut a: Vec<String> = vec!["-ss".into(), format!("{:.3}", self.start), "-t".into(), format!("{:.3}", self.end - self.start)];
        a.extend(["-i".into(), self.input.to_string_lossy().into_owned()]);
        a
    }

    /// GIFs are always rebuilt with a new palette: frames only store what changed
    /// since the last one, so a stream copy from the middle comes out garbled.
    fn gif_args(&self, gif: &Gif) -> Vec<String> {
        let mut a: Vec<String> =
            ["-y", "-hide_banner", "-loglevel", "error", "-nostats", "-progress", "pipe:1"].map(String::from).into();
        // Read the file twice (palette, then picture) instead of using `split`,
        // which would hold every frame in memory until the palette is done.
        a.extend(self.gif_input());
        let pre = gif.filter();
        let picture = if gif.settings.similarity > 0 {
            // Already filtered frames from `feed_held_frames`.
            a.extend(["-f", "rawvideo", "-pix_fmt", "rgba", "-s"].map(String::from));
            a.extend([format!("{}x{}", gif.width, gif.height), "-r".into(), format!("{:.3}", gif.out_fps()), "-i".into(), "-".into()]);
            "null"
        } else {
            a.extend(self.gif_input());
            &pre
        };
        // Dithering looks smoother but its noise compresses badly, so skip it when shrinking.
        let dither = if gif.settings == GifSettings::default() { "sierra2_4a" } else { "none" };
        a.extend(["-filter_complex".into(), format!(
            "[0:v:0]{pre},palettegen=max_colors={}[p];[1:v:0]{picture}[v];[v][p]paletteuse=dither={dither}:diff_mode=rectangle",
            gif.settings.colors,
        )]);
        // Keep the source's frame timing; ffmpeg would settle on 25 fps otherwise.
        a.extend(["-fps_mode".into(), "passthrough".into()]);
        a.push(self.output.to_string_lossy().into_owned());
        a
    }

    pub fn args(&self) -> Vec<String> {
        if let Some(gif) = &self.gif {
            return self.gif_args(gif);
        }
        let mut a: Vec<String> = Vec::new();
        let mut push = |items: &[&str]| a.extend(items.iter().map(|s| s.to_string()));
        push(&["-y", "-hide_banner", "-loglevel", "error", "-nostats", "-progress", "pipe:1"]);
        push(&["-ss", &format!("{:.3}", self.start), "-i"]);
        a.push(self.input.to_string_lossy().into_owned());
        let mut push = |items: &[&str]| a.extend(items.iter().map(|s| s.to_string()));
        push(&["-t", &format!("{:.3}", self.end - self.start)]);

        if let Some(filter) = self.fade.filter(self.end - self.start, 0.0).filter(|_| self.has_audio) {
            push(&["-af", &filter]);
        }
        if let Some(src) = &self.audio_only {
            push(&["-map", "0:a:0"]);
            if !self.reencodes() {
                push(&["-c", "copy", "-avoid_negative_ts", "make_zero"]);
            } else {
                // Same format, and same bitrate where that applies.
                if let Some(enc) = src.encoder() {
                    push(&["-c:a", enc]);
                }
                if let (false, Some(k)) = (src.lossless(), src.kbps) {
                    push(&["-b:a", &format!("{k:.0}k")]);
                }
            }
        } else if !self.reencodes() {
            push(&["-map", "0:v:0"]);
            if self.has_audio {
                push(&["-map", "0:a?"]);
            }
            push(&["-c", "copy", "-avoid_negative_ts", "make_zero"]);
        } else {
            push(&["-map", "0:v:0"]);
            if self.has_audio {
                push(&["-map", "0:a:0?"]);
            }
            // H.264 needs even sizes, so an odd source loses its last row / column.
            let filter = self.scale_filter().unwrap_or_else(|| "crop=trunc(iw/2)*2:trunc(ih/2)*2:0:0".into());
            push(&["-vf", &filter]);
            push(&["-c:v", "libx264", "-preset", "medium", "-pix_fmt", "yuv420p"]);
            match self.video_kbps {
                Some(k) => push(&[
                    "-b:v", &format!("{k}k"),
                    "-maxrate", &format!("{}k", k * 3 / 2),
                    "-bufsize", &format!("{}k", k * 2),
                ]),
                None => push(&["-crf", "20"]),
            }
            if self.has_audio {
                push(&["-c:a", "aac", "-b:a", &format!("{AUDIO_KBPS}k")]);
            }
        }
        if !self.has_audio && self.audio_only.is_none() {
            push(&["-an"]);
        }
        let ext = self.output.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
        if matches!(ext.as_str(), "mp4" | "mov" | "m4v" | "m4a") {
            push(&["-movflags", "+faststart"]);
        }
        a.push(self.output.to_string_lossy().into_owned());
        a
    }
}

#[derive(Clone, Debug, Default)]
pub enum ExportState {
    #[default]
    Idle,
    Running { progress: f32 },
    Done { output: PathBuf },
    Failed(String),
    Cancelled,
}

/// Run the export on a background thread, reporting progress into `state`.
pub fn spawn_export(
    exe: PathBuf,
    settings: ExportSettings,
    state: Arc<Mutex<ExportState>>,
    cancel: Arc<AtomicBool>,
    repaint: impl Fn() + Send + 'static,
) {
    *state.lock().unwrap() = ExportState::Running { progress: 0.0 };
    std::thread::spawn(move || {
        let result = run_export(&exe, &settings, &state, &cancel, &repaint);
        let final_state = match result {
            Ok(()) if cancel.load(Ordering::Relaxed) => {
                let _ = std::fs::remove_file(&settings.output);
                ExportState::Cancelled
            }
            Ok(()) => ExportState::Done { output: settings.output.clone() },
            Err(e) => ExportState::Failed(e),
        };
        *state.lock().unwrap() = final_state;
        repaint();
    });
}

fn run_export(
    exe: &Path,
    s: &ExportSettings,
    state: &Mutex<ExportState>,
    cancel: &AtomicBool,
    repaint: &dyn Fn(),
) -> Result<(), String> {
    let held_gif = s.gif.as_ref().filter(|g| g.settings.similarity > 0);
    let mut child = command(exe)
        .args(s.args())
        .stdin(if held_gif.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Couldn't start ffmpeg: {e}"))?;

    let feeder = held_gif.zip(child.stdin.take()).map(|(gif, stdin)| {
        let (exe, s, gif) = (exe.to_path_buf(), s.clone(), gif.clone());
        std::thread::spawn(move || feed_held_frames(&exe, &s, &gif, stdin))
    });

    // Drain stderr on its own thread so ffmpeg never blocks on a full pipe.
    let mut stderr = child.stderr.take().unwrap();
    let err_reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stderr.read_to_string(&mut s);
        s
    });

    let total = (s.end - s.start).max(0.001);
    for line in BufReader::new(child.stdout.take().unwrap()).lines() {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            break;
        }
        let Ok(line) = line else { break };
        // out_time_us is microseconds (out_time_ms is too, confusingly).
        if let Some(v) = line.strip_prefix("out_time_us=").or_else(|| line.strip_prefix("out_time_ms=")) {
            if let Ok(us) = v.trim().parse::<f64>() {
                let p = (us / 1_000_000.0 / total).clamp(0.0, 1.0) as f32;
                *state.lock().unwrap() = ExportState::Running { progress: p };
                repaint();
            }
        }
    }

    let status = child.wait().map_err(|e| e.to_string())?;
    let err_text = err_reader.join().unwrap_or_default();
    if let Some(f) = feeder {
        let _ = f.join();
    }
    if cancel.load(Ordering::Relaxed) || status.success() {
        Ok(())
    } else {
        let msg = err_text.trim();
        Err(if msg.is_empty() { format!("ffmpeg exited with {status}") } else { msg.to_string() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_strings() {
        assert_eq!(parse_time("83"), Some(83.0));
        assert_eq!(parse_time("1:23.5"), Some(83.5));
        assert_eq!(parse_time("01:01:23.500"), Some(3683.5));
        assert_eq!(parse_time("abc"), None);
        assert_eq!(format_time(83.5), "1:23.500");
        assert_eq!(format_time(3683.5), "1:01:23.500");
    }

    /// End-to-end against the real ffmpeg: generate, probe, grab, export.
    #[test]
    fn real_ffmpeg_roundtrip() {
        let Some(exe) = detect() else {
            eprintln!("ffmpeg not found, skipping");
            return;
        };
        let dir = std::env::temp_dir().join("litetrimmer_test");
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("src.mp4");
        let ok = command(&exe)
            .args(["-y", "-loglevel", "error", "-f", "lavfi", "-i", "testsrc2=size=1280x720:rate=30:duration=10",
                   "-f", "lavfi", "-i", "sine=frequency=440:duration=10",
                   "-c:v", "libx264", "-g", "60", "-c:a", "aac", "-shortest"])
            .arg(&src)
            .status()
            .unwrap()
            .success();
        assert!(ok);

        let info = probe(&exe, &src).unwrap();
        assert_eq!((info.width, info.height), (1280, 720));
        assert!((info.duration - 10.0).abs() < 0.2, "{info:?}");
        assert!(info.has_audio && (info.fps - 30.0).abs() < 0.1);

        let frame = grab_frame(&exe, &src, 5.0, 640, 360).unwrap();
        assert_eq!(frame.len(), 640 * 360 * 4);

        let run = |s: ExportSettings| {
            let state = Arc::new(Mutex::new(ExportState::Idle));
            let cancel = Arc::new(AtomicBool::new(false));
            spawn_export(exe.clone(), s, state.clone(), cancel, || {});
            loop {
                std::thread::sleep(std::time::Duration::from_millis(50));
                let st = state.lock().unwrap().clone();
                if !matches!(st, ExportState::Running { .. }) {
                    return st;
                }
            }
        };
        let base = ExportSettings {
            input: src.clone(), output: dir.join("copy.mp4"), start: 2.0, end: 6.0,
            short_side: None, portrait: false, video_kbps: None, force_reencode: false, has_audio: true,
            fade: Fade::default(), audio_only: None, gif: None,
        };
        assert!(matches!(run(base.clone()), ExportState::Done { .. }));
        let copy = probe(&exe, &dir.join("copy.mp4")).unwrap();
        assert!(copy.duration > 3.5 && copy.duration < 6.5, "{}", copy.duration);

        // Remove audio, both as a stream copy and as a re-encode.
        for (name, reencode) in [("mute_copy.mp4", false), ("mute_enc.mp4", true)] {
            let s = ExportSettings { output: dir.join(name), has_audio: false, force_reencode: reencode, ..base.clone() };
            assert!(matches!(run(s), ExportState::Done { .. }));
            assert!(!probe(&exe, &dir.join(name)).unwrap().has_audio, "{name} still has audio");
        }

        let small = ExportSettings { output: dir.join("small.mp4"), short_side: Some(360), video_kbps: Some(300), ..base };
        let st = run(small);
        assert!(matches!(st, ExportState::Done { .. }), "{st:?}");
        let out = probe(&exe, &dir.join("small.mp4")).unwrap();
        assert_eq!((out.width, out.height), (640, 360));
        assert!((out.duration - 4.0).abs() < 0.15, "{}", out.duration);
        // 4s at 300k video + 128k audio ≈ 214 KB.
        let size = out.file_size as f64 / 1024.0;
        assert!(size > 120.0 && size < 320.0, "{size} KB");
        eprintln!("copy: {:.2}s, small: {size:.0} KB", copy.duration);

        // Audio files: probe, waveform, and trim both ways, keeping the format.
        for ext in ["mp3", "wav", "flac", "m4a", "ogg", "opus"] {
            let src = dir.join(format!("tone.{ext}"));
            let ok = command(&exe)
                .args(["-y", "-loglevel", "error", "-f", "lavfi", "-i", "sine=frequency=440:duration=10"])
                .arg(&src)
                .status()
                .unwrap()
                .success();
            assert!(ok, "{ext}");
            let info = probe(&exe, &src).unwrap();
            assert!(!info.has_video && info.has_audio, "{info:?}");
            let wave = grab_waveform(&exe, &src, 640, 160).unwrap();
            assert!(wave.chunks_exact(4).any(|p| p[3] > 0), "{ext}: empty waveform");
            for exact in [false, true] {
                let output = dir.join(format!("tone_{exact}.{ext}"));
                let st = run(ExportSettings {
                    input: src.clone(), output: output.clone(), start: 2.0, end: 6.0,
                    short_side: None, portrait: false, video_kbps: None, force_reencode: exact, has_audio: true,
                    fade: Fade::default(),
                    audio_only: Some(AudioSource { codec: info.audio_codec.clone(), kbps: info.audio_kbps }),
                    gif: None,
                });
                assert!(matches!(st, ExportState::Done { .. }), "{ext}: {st:?}");
                let out = probe(&exe, &output).unwrap();
                assert_eq!(out.audio_codec, info.audio_codec);
                assert!((out.duration - 4.0).abs() < 0.1, "{ext} exact={exact}: {}", out.duration);
            }
        }

        // Fades: measure loudness in the exported file, and in what playback decodes.
        let peak = |file: &Path, from: f64, filter: Option<String>| {
            let mut cmd = command(&exe);
            cmd.args(["-loglevel", "error", "-ss", &from.to_string(), "-i"]).arg(file).args(["-vn", "-ac", "1", "-ar", "8000"]);
            if let Some(f) = filter {
                cmd.args(["-t", &(6.0 - from).to_string(), "-af", &f]);
            }
            let raw = cmd.args(["-f", "f32le", "-"]).output().unwrap().stdout;
            let samples: Vec<f32> = raw.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect();
            // Peak of the 50 ms around `t`.
            move |t: f64| {
                let i = (t * 8000.0) as usize;
                samples[i.saturating_sub(200)..(i + 200).min(samples.len())].iter().fold(0.0f32, |m, s| m.max(s.abs()))
            }
        };
        let fade = Fade { fade_in: 1.0, fade_out: 2.0 };
        assert!((fade.gain(0.5, 4.0) - 0.5).abs() < 1e-9 && fade.gain(1.5, 4.0) == 1.0 && fade.gain(4.0, 4.0) < 1e-9);
        for name in ["tone.wav", "tone.mp3", "src.mp4"] {
            let info = probe(&exe, &dir.join(name)).unwrap();
            let output = dir.join(format!("faded_{name}"));
            let st = run(ExportSettings {
                input: dir.join(name), output: output.clone(), start: 2.0, end: 6.0,
                short_side: None, portrait: false, video_kbps: None, force_reencode: false, has_audio: true, fade,
                audio_only: (!info.has_video).then(|| AudioSource { codec: info.audio_codec.clone(), kbps: info.audio_kbps }),
                gif: None,
            });
            assert!(matches!(st, ExportState::Done { .. }), "{name}: {st:?}");
            let level = peak(&output, 0.0, None);
            let full = level(1.5);
            assert!(full > 0.05, "{name}: {full}");
            for t in [0.1, 0.5, 1.5, 3.0, 3.8] {
                let (got, want) = ((level(t) / full) as f64, fade.gain(t, 4.0));
                assert!((got - want).abs() < 0.12, "{name} at {t}: {got} vs {want}");
            }
        }
        // Playback starting 0.5 s into the range lands on the same curve.
        let level = peak(&dir.join("tone.wav"), 2.5, fade.filter(4.0, 0.5));
        let full = level(1.0);
        for t in [0.1, 1.0, 2.5, 3.3] {
            let (got, want) = ((level(t) / full) as f64, fade.gain(t + 0.5, 4.0));
            assert!((got - want).abs() < 0.12, "playback at {t}: {got} vs {want}");
        }

        // Cover art must not make an mp3 look like a video.
        let art = dir.join("art.mp3");
        let ok = command(&exe)
            .args(["-y", "-loglevel", "error", "-i"])
            .arg(dir.join("tone.mp3"))
            .args(["-f", "lavfi", "-i", "color=red:size=64x64", "-map", "0:a", "-map", "1:v", "-frames:v", "1",
                   "-c:a", "copy", "-c:v", "mjpeg", "-disposition:v", "attached_pic"])
            .arg(&art)
            .status()
            .unwrap()
            .success();
        assert!(ok);
        assert!(!probe(&exe, &art).unwrap().has_video);
    }

    /// Sizes for a GIF of your choice: `GIF=path cargo test --release gif_sizes -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn gif_sizes() {
        let (exe, src) = (detect().unwrap(), PathBuf::from(std::env::var("GIF").unwrap()));
        let info = probe(&exe, &src).unwrap();
        for similarity in [0, 2, 5, 10, 15, 25] {
            let output = std::env::temp_dir().join(format!("litetrimmer_sim{similarity}.gif"));
            let settings = GifSettings { similarity, ..Default::default() };
            let s = ExportSettings {
                input: src.clone(), output: output.clone(), start: 0.0, end: info.duration, short_side: None, portrait: false,
                video_kbps: None, force_reencode: false, has_audio: false, fade: Fade::default(), audio_only: None,
                gif: Some(Gif { settings, width: info.width, height: info.height, source_fps: info.fps }),
            };
            let t = std::time::Instant::now();
            run_export(&exe, &s, &Mutex::default(), &AtomicBool::new(false), &|| {}).unwrap();
            let out = probe(&exe, &output).unwrap();
            eprintln!("{similarity}%: {:.2} of source, {:.2}s long, took {:.1?}", out.file_size as f64 / info.file_size as f64, out.duration, t.elapsed());
        }
    }

    /// Odd-sized sources: GIFs stay GIFs and start on the right frame, videos still encode.
    #[test]
    fn gif_and_odd_sizes() {
        let Some(exe) = detect() else { return };
        let dir = std::env::temp_dir().join("litetrimmer_test_gif");
        std::fs::create_dir_all(&dir).unwrap();
        let (gif, mkv) = (dir.join("src.gif"), dir.join("odd.mkv"));
        for (out, codec) in [(&mkv, "ffv1"), (&gif, "gif")] {
            let ok = command(&exe)
                .args(["-y", "-loglevel", "error", "-f", "lavfi", "-i", "testsrc=size=321x271:rate=20:duration=4", "-c:v", codec])
                .arg(out)
                .status()
                .unwrap()
                .success();
            assert!(ok);
        }
        let info = probe(&exe, &gif).unwrap();
        assert_eq!((info.width, info.height, info.video_codec.as_str()), (321, 271, "gif"));

        let gif_out = |width, height, settings| Some(Gif { settings, width, height, source_fps: info.fps });
        let export = |name: &str, input: &Path, short_side, gif| {
            let s = ExportSettings {
                input: input.into(), output: dir.join(name), start: 1.5, end: 3.5, short_side, portrait: false,
                video_kbps: None, force_reencode: true, has_audio: false, fade: Fade::default(), audio_only: None, gif,
            };
            let state = Mutex::new(ExportState::Idle);
            run_export(&exe, &s, &state, &AtomicBool::new(false), &|| {}).unwrap();
            let out = probe(&exe, &dir.join(name)).unwrap();
            assert!((out.duration - 2.0).abs() < 0.11, "{name}: {}", out.duration);
            out
        };
        let trimmed = export("trim.gif", &gif, None, gif_out(321, 271, GifSettings::default()));
        assert_eq!((trimmed.width, trimmed.height, trimmed.video_codec.as_str()), (321, 271, "gif"));
        // First and last frames match the source at those times.
        for (t_src, t_out) in [(1.5, 0.0), (3.4, 1.9)] {
            let a = grab_frame(&exe, &gif, t_src, 320, 270).unwrap();
            let b = grab_frame(&exe, &trimmed.path, t_out, 320, 270).unwrap();
            let diff = a.iter().zip(&b).map(|(a, b)| a.abs_diff(*b) as f64).sum::<f64>() / a.len() as f64;
            assert!(diff < 4.0, "frame at {t_src}: average difference {diff}");
        }
        let small = export("small.gif", &gif, Some(240), gif_out(284, 240, GifSettings { colors: 32, fps: Some(10), similarity: 0 }));
        assert_eq!((small.height, small.video_codec.as_str()), (240, "gif"));
        assert!(small.file_size < trimmed.file_size, "{} vs {}", small.file_size, trimmed.file_size);

        let held = export("held.gif", &gif, None, gif_out(321, 271, GifSettings { colors: 256, fps: None, similarity: 5 }));
        assert_eq!((held.width, held.height), (321, 271));
        assert!(held.file_size <= trimmed.file_size * 11 / 10, "{} vs {}", held.file_size, trimmed.file_size);
        let a = grab_frame(&exe, &gif, 3.4, 320, 270).unwrap();
        let b = grab_frame(&exe, &held.path, 1.9, 320, 270).unwrap();
        let diff = a.iter().zip(&b).map(|(a, b)| a.abs_diff(*b) as f64).sum::<f64>() / a.len() as f64;
        assert!(diff < 5.0, "held frame: average difference {diff}");

        // Small changes are held back until they add up.
        let mut px = [100u8, 100, 100, 255];
        hold_similar(&mut px, &[110, 100, 100, 255], 12);
        assert_eq!(px, [100, 100, 100, 255]);
        hold_similar(&mut px, &[113, 101, 100, 255], 12);
        assert_eq!(px, [113, 101, 100, 255]);

        let mp4 = export("odd.mp4", &mkv, None, None);
        assert_eq!((mp4.width, mp4.height), (320, 270));
    }
}
