//! Preview audio: ffmpeg decodes the range to raw f32 samples at the output
//! device's own rate/channel count, and a cpal stream plays them.

use std::collections::VecDeque;
use std::io::Read;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample};

use crate::ffmpeg;

/// Volume shared between the UI and the audio callback, as f32 bits (0.0..=1.0).
#[derive(Clone)]
pub struct SharedVolume(Arc<AtomicU32>);

impl SharedVolume {
    pub fn new(v: f32) -> Self {
        Self(Arc::new(AtomicU32::new(v.to_bits())))
    }
    pub fn set(&self, v: f32) {
        self.0.store(v.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }
    fn get(&self) -> f32 {
        f32::from_bits(self.0.load(Ordering::Relaxed))
    }
}

pub struct AudioJob {
    pub exe: PathBuf,
    pub file: PathBuf,
    pub from: f64,
    pub to: f64,
    pub volume: SharedVolume,
    /// ffmpeg audio filter for the fades, if any.
    pub filter: Option<String>,
    /// Stop as soon as this is set.
    pub stop: Arc<AtomicBool>,
    /// Hold audio until the first video frame is on screen, then start.
    pub go: Arc<AtomicBool>,
    /// Called regularly while playing with the seconds heard so far.
    pub progress: Box<dyn Fn(f64) + Send>,
}

/// Plays the job on its own thread. Silently does nothing if there's no output device.
pub fn spawn(job: AudioJob) {
    std::thread::spawn(move || {
        let _ = play(job);
    });
}

type Buffer = Arc<Mutex<VecDeque<f32>>>;

/// Plays the job on the current thread, returning when it ends or is stopped.
pub fn play(job: AudioJob) -> Option<()> {
    let device = cpal::default_host().default_output_device()?;
    let supported = device.default_output_config().ok()?;
    let config = supported.config();
    let (rate, channels) = (config.sample_rate, config.channels);

    let buffer: Buffer = Arc::default();
    let played = Arc::new(AtomicU64::new(0)); // samples
    let stream = match supported.sample_format() {
        SampleFormat::F32 => build::<f32>(&device, config, &buffer, &played, &job.volume),
        SampleFormat::I16 => build::<i16>(&device, config, &buffer, &played, &job.volume),
        SampleFormat::U16 => build::<u16>(&device, config, &buffer, &played, &job.volume),
        SampleFormat::I32 => build::<i32>(&device, config, &buffer, &played, &job.volume),
        _ => None,
    }?;

    let mut child = ffmpeg::command(&job.exe)
        .args(["-hide_banner", "-loglevel", "error", "-ss", &format!("{:.3}", job.from), "-i"])
        .arg(&job.file)
        .args([
            "-t", &format!("{:.3}", (job.to - job.from).max(0.0)),
            "-vn", "-sn",
        ])
        .args(job.filter.iter().flat_map(|f| ["-af", f.as_str()]))
        .args([
            "-f", "f32le",
            "-ac", &channels.to_string(),
            "-ar", &rate.to_string(),
            "-",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut out = child.stdout.take()?;

    let per_sec = rate as usize * channels as usize;
    let mut chunk = vec![0u8; 16 * 1024];
    let mut playing = false;
    let mut eof = false;
    while !job.stop.load(Ordering::Relaxed) {
        if !eof && buffer.lock().unwrap().len() < per_sec / 2 {
            match out.read(&mut chunk) {
                Ok(0) | Err(_) => eof = true,
                Ok(n) => {
                    // A read can end mid-sample; keep it simple and drop the odd bytes.
                    let samples = chunk[..n - n % 4].chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]));
                    buffer.lock().unwrap().extend(samples);
                }
            }
        } else {
            std::thread::sleep(Duration::from_millis(5));
        }
        // Start once some audio is buffered and the video has its first frame up.
        if !playing && job.go.load(Ordering::Relaxed) && (eof || buffer.lock().unwrap().len() >= per_sec / 10) {
            stream.play().ok()?;
            playing = true;
        }
        if playing {
            (job.progress)(played.load(Ordering::Relaxed) as f64 / per_sec as f64);
        }
        if eof && playing && buffer.lock().unwrap().is_empty() {
            // Let the device play out what it already took, so the end isn't clipped.
            std::thread::sleep(Duration::from_millis(100));
            break;
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    Some(())
}

fn build<T>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    buffer: &Buffer,
    played: &Arc<AtomicU64>,
    volume: &SharedVolume,
) -> Option<cpal::Stream>
where
    T: SizedSample + FromSample<f32>,
{
    let (buffer, played, volume) = (buffer.clone(), played.clone(), volume.clone());
    device
        .build_output_stream::<T, _, _>(
            config,
            move |data: &mut [T], _| {
                let gain = volume.get();
                let mut buf = buffer.lock().unwrap();
                played.fetch_add(buf.len().min(data.len()) as u64, Ordering::Relaxed);
                for out in data.iter_mut() {
                    let s = buf.pop_front().unwrap_or(0.0) * gain;
                    *out = T::from_sample(s);
                }
            },
            |_| {},
            None,
        )
        .ok()
}
