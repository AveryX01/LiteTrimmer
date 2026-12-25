//! Background thread that decodes preview frames with ffmpeg.
//! Only the newest request matters: older ones are skipped while scrubbing.

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};

use eframe::egui;

use crate::ffmpeg;

pub struct Request {
    pub exe: PathBuf,
    pub file: PathBuf,
    pub time: f64,
    pub width: u32,
    pub height: u32,
    /// Draw the file's waveform instead of the frame at `time`.
    pub waveform: bool,
}

pub struct Frame {
    pub file: PathBuf,
    pub image: egui::ColorImage,
}

pub struct FrameWorker {
    tx: Sender<Request>,
    rx: Receiver<Frame>,
}

impl FrameWorker {
    pub fn new(ctx: egui::Context) -> Self {
        let (tx, req_rx) = mpsc::channel::<Request>();
        let (frame_tx, rx) = mpsc::channel::<Frame>();
        std::thread::spawn(move || {
            while let Ok(mut req) = req_rx.recv() {
                // Jump straight to the latest request.
                while let Ok(newer) = req_rx.try_recv() {
                    req = newer;
                }
                let rgba = if req.waveform {
                    ffmpeg::grab_waveform(&req.exe, &req.file, req.width, req.height)
                } else {
                    ffmpeg::grab_frame(&req.exe, &req.file, req.time, req.width, req.height)
                };
                if let Some(rgba) = rgba {
                    let image = egui::ColorImage::from_rgba_unmultiplied(
                        [req.width as usize, req.height as usize],
                        &rgba,
                    );
                    if frame_tx.send(Frame { file: req.file, image }).is_err() {
                        break;
                    }
                    ctx.request_repaint();
                }
            }
        });
        Self { tx, rx }
    }

    pub fn request(&self, req: Request) {
        let _ = self.tx.send(req);
    }

    /// The most recent finished frame, if any arrived since last call.
    pub fn latest(&self) -> Option<Frame> {
        self.rx.try_iter().last()
    }
}

/// Preview size that fits the source in 1280x720 without upscaling (even numbers).
pub fn preview_size(w: u32, h: u32) -> (u32, u32) {
    let scale = (1280.0 / w as f64).min(720.0 / h as f64).min(1.0);
    let even = |v: f64| ((v / 2.0).round() as u32 * 2).max(2);
    (even(w as f64 * scale), even(h as f64 * scale))
}

// ---------------------------------------------------------------- playback

use std::io::Read;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Default)]
struct Shared {
    /// Playback position, with the picture unless it's an audio file.
    frame: Option<(f64, Option<egui::ColorImage>)>,
    finished: bool,
}

/// Plays `from..to` by streaming raw frames out of a single ffmpeg process,
/// paced to real time. Audio files
/// have no frames and just follow the sound. Dropping it stops playback.
pub struct Player {
    stop: Arc<AtomicBool>,
    shared: Arc<Mutex<Shared>>,
}

pub struct PlayRequest {
    pub exe: PathBuf,
    pub file: PathBuf,
    pub from: f64,
    pub to: f64,
    pub fps: f64,
    pub width: u32,
    pub height: u32,
    pub has_video: bool,
    /// `Some` to also play the audio track at this volume.
    pub audio: Option<crate::audio::SharedVolume>,
    /// ffmpeg audio filter for the fades, if any.
    pub audio_filter: Option<String>,
}

impl Player {
    pub fn start(ctx: egui::Context, req: PlayRequest) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let shared = Arc::new(Mutex::new(Shared::default()));
        let go = Arc::new(AtomicBool::new(false));
        if let Some(volume) = req.audio.clone() {
            let progress: Box<dyn Fn(f64) + Send> = if req.has_video {
                Box::new(|_| {})
            } else {
                go.store(true, Ordering::Relaxed); // no picture to wait for
                let (shared, ctx, from, to) = (shared.clone(), ctx.clone(), req.from, req.to);
                Box::new(move |t| {
                    shared.lock().unwrap().frame = Some(((from + t).min(to), None));
                    ctx.request_repaint();
                })
            };
            let job = crate::audio::AudioJob {
                exe: req.exe.clone(),
                file: req.file.clone(),
                from: req.from,
                to: req.to,
                volume,
                filter: req.audio_filter.clone(),
                stop: stop.clone(),
                go: go.clone(),
                progress,
            };
            if req.has_video {
                crate::audio::spawn(job);
            } else {
                let shared2 = shared.clone();
                std::thread::spawn(move || {
                    let _ = crate::audio::play(job);
                    shared2.lock().unwrap().finished = true;
                    ctx.request_repaint();
                });
                return Self { stop, shared };
            }
        }
        let (stop2, shared2) = (stop.clone(), shared.clone());
        std::thread::spawn(move || {
            play(&req, &stop2, &shared2, &ctx, &go);
            shared2.lock().unwrap().finished = true;
            ctx.request_repaint();
        });
        Self { stop, shared }
    }

    /// Newest position, with the frame to show there (none for audio files).
    pub fn take_frame(&self) -> Option<(f64, Option<egui::ColorImage>)> {
        self.shared.lock().unwrap().frame.take()
    }

    pub fn finished(&self) -> bool {
        self.shared.lock().unwrap().finished
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn play(req: &PlayRequest, stop: &AtomicBool, shared: &Mutex<Shared>, ctx: &egui::Context, go: &AtomicBool) {
    let fps = req.fps.clamp(1.0, 120.0);
    let Ok(mut child) = ffmpeg::command(&req.exe)
        .args(["-hide_banner", "-loglevel", "error", "-ss", &format!("{:.3}", req.from), "-i"])
        .arg(&req.file)
        .args([
            "-t", &format!("{:.3}", (req.to - req.from).max(0.0)),
            "-an", "-sn",
            // Constant frame rate so frame N is exactly at from + N / fps.
            "-vf", &format!("fps={fps},scale={}:{}:flags=bilinear", req.width, req.height),
            "-f", "rawvideo",
            "-pix_fmt", "rgba",
            "-",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return;
    };

    let mut out = child.stdout.take().unwrap();
    let mut buf = vec![0u8; (req.width * req.height * 4) as usize];
    let mut clock: Option<Instant> = None;
    let mut n: u32 = 0;
    while !stop.load(Ordering::Relaxed) && out.read_exact(&mut buf).is_ok() {
        // Start the clock on the first decoded frame so seek time isn't counted.
        let start = *clock.get_or_insert_with(|| {
            go.store(true, Ordering::Relaxed); // let the audio start with us
            Instant::now()
        });
        let due = start + Duration::from_secs_f64(n as f64 / fps);
        if let Some(wait) = due.checked_duration_since(Instant::now()) {
            std::thread::sleep(wait);
        }
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let image = egui::ColorImage::from_rgba_unmultiplied([req.width as usize, req.height as usize], &buf);
        shared.lock().unwrap().frame = Some((req.from + n as f64 / fps, Some(image)));
        ctx.request_repaint();
        n += 1;
    }
    let _ = child.kill();
    let _ = child.wait();
}
