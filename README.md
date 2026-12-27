# LiteTrimmer

A simple Rust based GUI for ffmpeg.

![LiteTrimmer demo](docs/preview.gif)

Also useful for trimming downloaded audio files!

![Trimming an mp3 in LiteTrimmer](docs/audio.gif)

## Why

Opening massive editing apps like DaVinci or Premiere every time a minor video trim is needed took way too long, so this is a simple ffmpeg based GUI for smaller cuts. It does not replace actual video editors.

## Features

- **Open by drag and drop** or by clicking the window to browse.
- **Audio files too:** mp3, wav, flac, m4a, ogg, opus and more get the same trimming, with a waveform instead of the picture. The output keeps the source format; cover art is dropped.
- **GIFs stay GIFs:** trim them exactly, and shrink them with a similarity slider (ignores pixel changes too small to matter), fewer colors, a lower frame rate or a smaller size.
- **Trim with handles or typed times:** drag the start/end handles on the timeline, or type a time (`83.5`, `1:23.5`, `01:01:23.500`) on the right.
- **Fade the sound in or out:** hold **Alt** and drag from either end of the timeline, or type a length on the right. Works for audio files and for the sound of videos (the picture isn't faded).
- **Preview:** scrub with the playhead, or press **Space** / **▶ Play** to play the trimmed range with sound.
- **Volume:** hover the speaker icon for a 0–100% slider, click it to mute or unmute.
- **Expected output size** before you export.
- **Lower the resolution:** 1080p, 720p, 480p and so on (never upscales; portrait videos are handled).
- **Compress (optional):** aim for an approximate file size in MB or a video bitrate in kbps.
- **Remove audio (optional):** export the clip silent, with or without re-encoding.
- **Lossless by default:** with no resizing or compression it stream-copies (fast, no quality loss, cuts snap to keyframes). Tick **Frame-accurate cut** to re-encode for an exact cut.
- **Output next to the original** as `name_Trimmed.ext` (numbered if it already exists), or pick a custom output folder.
- **Uses your own ffmpeg:** finds it on `PATH` or common install locations, otherwise asks you to point at any `ffmpeg.exe`. It never downloads anything.
- **Update notice:** on startup it asks GitHub for the newest release tag and shows a link if there's a newer one. It never installs anything itself, and stays quiet if you're offline.

### Controls

Hover the **?** icon in the app for this list.

| Input | Does |
|---|---|
| Shift + drag | Holding Shift constrains the playhead within the trim range |
| Alt + drag | Fade the sound in or out, from the nearer end |
| Space | Play / pause the trimmed range |
| ← / → | Step one frame (50 ms for audio) |
| Shift + ← / → | Step one second |
| I / O | Set start / end at the playhead |
| Home / End | Jump to start / end |

## Requirements

- **ffmpeg**, installed separately (for example `winget install Gyan.FFmpeg`, or any `ffmpeg.exe` you have). LiteTrimmer does not bundle it.
- Windows 10/11. The code has no Windows-only video logic, but other platforms are untested.

## Build from source

Install the [Rust toolchain](https://rustup.rs), then:

```
cargo run --release          # build and run
cargo build --release        # just build: target\release\lite_trimmer.exe
```

The release exe is standalone (no DLLs to ship besides ffmpeg itself), and has no console window.

Settings (ffmpeg path, volume, output folder) are small text files in `%APPDATA%\LiteTrimmer`.

## Architecture (for contributors and AI agents)

LiteTrimmer is a thin front end: every bit of video work is done by an external `ffmpeg` process. The app never links against any codec library.

| File | Role |
|---|---|
| `src/main.rs` | Entry point: window options and icon. |
| `src/app.rs` | The whole UI (egui/eframe): drop zone, preview area, side panel (trim, output, destination, export), timeline with handles and playhead, volume control, help icon, shortcuts. Holds `Video` (the open clip and trim state) and the output settings. |
| `src/ffmpeg.rs` | Everything that runs ffmpeg: finding it (`detect`), probing a file by parsing `ffmpeg -i` output (`probe`, works without ffprobe), grabbing one preview frame (`grab_frame`) or an audio waveform (`grab_waveform`), building export arguments (`ExportSettings::args`) and running the export with progress (`spawn_export`). Also time parsing/formatting. Has an end-to-end test against the real ffmpeg. |
| `src/preview.rs` | `FrameWorker`: background thread that decodes single frames while scrubbing, always skipping to the newest request. `Player`: plays a range by streaming raw RGBA frames out of one ffmpeg process, paced to real time. |
| `src/audio.rs` | Preview audio: ffmpeg decodes to raw f32 at the output device's sample rate and channel count, and a `cpal` stream plays it. `SharedVolume` lets the UI change the volume live. |
| `src/config.rs` | Tiny persistent settings, one text file per key in `%APPDATA%\LiteTrimmer`. |
| `src/update.rs` | Startup update check: reads where GitHub's `releases/latest` redirects to (via Windows' own `curl`) and compares that tag to the `Cargo.toml` version. |
| `src/icon.rs` | The blade icon, drawn in code. Used for the window and, through `build.rs`, baked into the exe as an `.ico`. |
| `build.rs` | Embeds the icon in the Windows exe (needs the Windows SDK's `rc.exe`). |

Non-obvious decisions worth knowing before changing things:

- **Export without re-encoding is `-c copy`**, so the cut starts at the keyframe before Start. Anything that needs a re-encode (resolution, compression, frame-accurate cut) uses H.264 + AAC into MP4. H.264 needs even sizes, so odd-sized videos lose one row or column of pixels.
- **GIFs are always rebuilt** with a new palette (`gif_args`). Their frames only store changes, so a stream copy from the middle comes out garbled. ffmpeg reads the file twice, because the usual `split` filter would keep every frame in memory. The similarity slider is the one place the app touches pixels itself (`hold_similar`), since ffmpeg has no filter for it: frames go decoder → app → encoder.
- **Audio files** (`has_video == false`) are stream-copied too, unless **Exact cut** is ticked. WAV, FLAC and ALAC are always re-encoded with their own codec: it loses nothing, cuts exactly, and avoids copied FLAC keeping the original length in its header. OGG Vorbis is also always re-encoded (at its own bitrate), because a copy can start up to a second early. Their playhead follows the samples actually played.
- **Fades always re-encode.** Export and playback build the same `afade` filter (`Fade::filter`), and `Fade::gain` repeats its curve for drawing, so change them together.
- **Approximate size mode** turns MB into a video bitrate from the trim length, minus 128 kbps of audio and 3% headroom, so the size stays right when the range changes.
- **Playback sync:** the audio thread buffers but waits for the video thread's first frame before it starts. After that, the video is paced by the wall clock and the audio by the device, with no lock between them. That's fine for short clips, but very long ones could drift a little.
- **Previews are capped at 1280×720** to keep decoding and texture uploads cheap. Rotated phone videos are detected from ffmpeg's `rotation` side data and their width and height swapped.
- **Child processes use `CREATE_NO_WINDOW`** so no console windows flash on Windows.
- **Dependencies are optimized in debug builds** (`[profile.dev.package."*"]`), otherwise playback stutters in `cargo run`.

## Notes

- Not affiliated with FFmpeg. ffmpeg is a separate program under its own license.

## License

Copyright (c) 2026 AveryX01. Licensed under the [GNU GPL v3.0](LICENSE) or later: use, modify, fork and even sell it, as long as anything you distribute that's based on it stays GPL with its source available.
