# Blu-ray Video Preflight

A Windows desktop utility built in Rust with egui/eframe. It uses `ffprobe` to inspect video and audio streams, creates Blu-ray-oriented recodes with `ffmpeg`, and can split long videos into stream-copied disc parts.

## Requirements

- Rust stable and Cargo.
- FFmpeg with `ffmpeg.exe` and `ffprobe.exe` on `PATH`, or select each executable in the app.
- A compatible GPU driver and an FFmpeg build with NVENC, Quick Sync, or AMF for GPU encoding. If no hardware encoder passes a test encode, the app uses CPU-based `libx264`.
- tsMuxeR GUI is optional and can be selected in the app.

## Run

```powershell
cargo run --release
```

To build the standalone Windows executable:

```powershell
cargo build --release
```

The executable is `target\release\BluRayPreflight.exe`. The window icon is loaded from `Designer.png`.

## Preflight and recoding

Choose a video (including `.dv`) and scan it. Scanning shows an indeterminate progress bar; recoding and splitting show time-based progress when duration metadata is available and an indeterminate bar otherwise. The report checks common Blu-ray video codecs, profile/level, frame size/rate and scan type, pixel format and bitrate, plus audio codec, codec-specific sample rates, LPCM bit depth and channel limits. Failed checks or missing metadata prevent launching tsMuxeR.

The recode creates a separate MKV: H.264 High Profile at a selectable 16–22 Mbps, 1280×720 progressive at 60000/1001 fps, and AC-3 audio at 48 kHz and 256 kbps. It deinterlaces flagged frames, applies selectable `hqdn3d` denoising, optional saturation and sharpening, preserves the source display aspect ratio with centered borders, converts every audio track, downmixes tracks above 6 channels, and omits subtitle/data streams. The original is never overwritten.

For particularly grainy low-light footage, check **Reduce heavy grain** to use stronger denoising instead of the selected denoising level. Choose one, two, or three consecutive passes; additional passes take longer and can soften fine detail. Leave it unchecked to retain the selected denoising level. This applies to recoding, not stream-copy splitting.

The app tests available NVIDIA NVENC, Intel Quick Sync, and AMD AMF H.264 encoders and uses the first that succeeds; otherwise it falls back to `libx264`. Encoding uses the GPU when possible, but video filters and audio processing remain CPU-based.

## Splitting

For long videos, open **Create two disc parts** to preview and choose a cut point using the timeline, seconds field, playback controls, or one-frame step buttons. If the estimate exceeds the 22 GB safety target, the dialog offers three-part mode with independently adjustable cut points. FFmpeg stream copy preserves the main video and audio streams without recoding; subtitle and data streams are omitted. Cuts may move to nearby keyframes. Estimated and exact output sizes are checked against the 22 GB safety target and 25 GB nominal disc capacity.

Add each checked part separately in tsMuxeR, choose Blu-ray output, and verify each authored `BDMV` structure and disc/ISO. The report cannot certify every Blu-ray bitstream, multiplexing, authoring, or player-specific requirement; a clean report does not guarantee playback.

## Tests

```powershell
cargo test
```

FFmpeg integration tests require FFmpeg on `PATH`; the GPU integration test runs only when a hardware encoder is available.
