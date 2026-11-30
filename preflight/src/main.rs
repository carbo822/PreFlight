#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use blu_ray_preflight::{
    configure_video_encoder, create_split_copy_command, create_transcode_command,
    disc_size_warning, equal_split_times, estimate_part_sizes, extract_preview_frame,
    find_hardware_video_encoder, find_program, format_timestamp, get_media_duration_seconds,
    hidden_command, inspect_streams, probe_file, source_frame_interval, split_point_bounds,
    step_split_position, unique_output_path, unique_split_output_paths, Check, Status,
    TranscodeSettings, PREVIEW_FRAME_BYTES, PREVIEW_FRAME_RATE, SAFE_DISC_FILE_SIZE_BYTES,
};
use eframe::egui;
use image::ImageReader;
use rfd::{FileDialog, MessageButtons, MessageDialog, MessageDialogResult};
use serde_json::Value;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const DEFAULT_TSMUXER: &str = r"C:\Users\carbo\Downloads\tsMuxeR-2.20.0-windows-x64\tsMuxerGUI.exe";
const ICON_PNG: &[u8] = include_bytes!("../Designer.png");

enum UiEvent {
    ScanFinished {
        path: PathBuf,
        result: Result<(Value, Vec<Check>), String>,
    },
    PreviewFinished {
        generation: u64,
        result: Result<Vec<u8>, String>,
    },
    PlaybackFrame {
        generation: u64,
        position: f64,
        bytes: Vec<u8>,
    },
    PlaybackFinished {
        generation: u64,
        error: Option<String>,
    },
    EncoderSelected(String),
    Progress(Option<f32>),
    OperationFinished {
        paths: Vec<PathBuf>,
        result: Result<Vec<Value>, String>,
        ffmpeg_succeeded: bool,
    },
}

struct PlaybackSession {
    generation: u64,
    cancel: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
}

struct SplitState {
    input: PathBuf,
    probe: Value,
    ffmpeg: PathBuf,
    duration: f64,
    frame_interval: f64,
    two_part_time: f64,
    three_part_times: [f64; 2],
    position: f64,
    three_part_mode: bool,
    active_cut: usize,
    preview: Option<egui::TextureHandle>,
    preview_error: Option<String>,
    preview_generation: u64,
    preview_requested_position: Option<f64>,
    last_seek: Instant,
    playback_generation: u64,
    playback: Option<PlaybackSession>,
}

impl SplitState {
    fn new(input: PathBuf, probe: Value, ffmpeg: PathBuf) -> Result<Self, String> {
        let duration = get_media_duration_seconds(&probe)?;
        let frame_interval = source_frame_interval(&probe);
        if duration <= frame_interval * 2.0 {
            return Err("The video is too short to split into two parts.".to_owned());
        }
        Ok(Self {
            input,
            probe,
            ffmpeg,
            duration,
            frame_interval,
            two_part_time: duration / 2.0,
            three_part_times: [duration / 3.0, duration * 2.0 / 3.0],
            position: duration / 2.0,
            three_part_mode: false,
            active_cut: 0,
            preview: None,
            preview_error: None,
            preview_generation: 0,
            preview_requested_position: None,
            last_seek: Instant::now() - Duration::from_secs(1),
            playback_generation: 0,
            playback: None,
        })
    }

    fn bounds(&self) -> Result<(f64, f64), String> {
        let minimum = self.frame_interval;
        let maximum = self.duration - self.frame_interval;
        if self.three_part_mode {
            split_point_bounds(
                &self.three_part_times,
                self.active_cut,
                self.frame_interval,
                minimum,
                maximum,
            )
        } else {
            Ok((minimum, maximum))
        }
    }

    fn set_position(&mut self, position: f64) {
        if let Ok((minimum, maximum)) = self.bounds() {
            self.position = position.clamp(minimum, maximum);
            if self.three_part_mode {
                self.three_part_times[self.active_cut] = self.position;
            } else {
                self.two_part_time = self.position;
            }
        }
        self.preview_requested_position = None;
        self.last_seek = Instant::now();
    }

    fn stop_playback(&mut self) {
        if let Some(session) = self.playback.take() {
            session.cancel.store(true, Ordering::Relaxed);
            if let Ok(mut child) = session.child.lock() {
                if let Some(child) = child.as_mut() {
                    let _ = child.kill();
                }
            }
        }
    }
}

struct BluRayPreflightApp {
    sender: mpsc::Sender<UiEvent>,
    receiver: mpsc::Receiver<UiEvent>,
    ffmpeg: String,
    ffprobe: String,
    tsmuxer: String,
    media_path: Option<PathBuf>,
    media_paths: Vec<PathBuf>,
    probe: Option<Value>,
    checks: Vec<Check>,
    all_passed: bool,
    settings: TranscodeSettings,
    summary: String,
    error: Option<String>,
    scanning: bool,
    processing: bool,
    progress: Option<f32>,
    split: Option<SplitState>,
    logo: Option<egui::TextureHandle>,
    shown_tool: Option<usize>,
}

impl BluRayPreflightApp {
    fn new() -> Self {
        let (sender, receiver) = mpsc::channel();
        let default_tsmuxer = Path::new(DEFAULT_TSMUXER);
        Self {
            sender,
            receiver,
            ffmpeg: find_program("ffmpeg")
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            ffprobe: find_program("ffprobe")
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            tsmuxer: if default_tsmuxer.is_file() {
                DEFAULT_TSMUXER.to_owned()
            } else {
                find_program("tsMuxerGUI")
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned()
            },
            media_path: None,
            media_paths: Vec::new(),
            probe: None,
            checks: Vec::new(),
            all_passed: false,
            settings: TranscodeSettings::default(),
            summary: "Select a video file to scan its video and audio streams.".to_owned(),
            error: None,
            scanning: false,
            processing: false,
            progress: None,
            split: None,
            logo: None,
            shown_tool: None,
        }
    }

    fn show_error(&mut self, message: impl Into<String>) {
        self.error = Some(message.into());
    }

    fn choose_video(&mut self) {
        if let Some(path) = FileDialog::new()
            .add_filter(
                "Video files",
                &["mkv", "mp4", "mov", "m2ts", "ts", "avi", "wmv", "dv"],
            )
            .add_filter("All files", &["*"])
            .pick_file()
        {
            self.start_scan(path);
        }
    }

    fn start_scan(&mut self, path: PathBuf) {
        if self.scanning || self.processing {
            return;
        }
        let ffprobe = PathBuf::from(self.ffprobe.trim());
        if !ffprobe.is_file() {
            self.show_error("Set a valid path to ffprobe.exe before scanning.");
            return;
        }
        self.checks.clear();
        self.probe = None;
        self.media_path = None;
        self.media_paths.clear();
        self.all_passed = false;
        self.scanning = true;
        self.error = None;
        self.summary = format!("Scanning {}…", path.display());
        let sender = self.sender.clone();
        thread::spawn(move || {
            let result = probe_file(&ffprobe, &path).map(|probe| {
                let checks = inspect_streams(&probe);
                (probe, checks)
            });
            let _ = sender.send(UiEvent::ScanFinished { path, result });
        });
    }

    fn open_ts_muxer(&mut self) {
        if !self.all_passed || self.media_path.is_none() {
            self.show_error("Run a successful preflight scan first.");
            return;
        }
        let executable = PathBuf::from(self.tsmuxer.trim());
        if !executable.is_file() {
            self.show_error("Set a valid path to tsMuxerGUI.exe.");
            return;
        }
        let parent = executable.parent().unwrap_or_else(|| Path::new("."));
        match Command::new(&executable).current_dir(parent).spawn() {
            Ok(_) => {
                self.summary = format!(
                    "Preflight passed. Add each checked part separately in tsMuxeR and create a \
                     separate Blu-ray output for each disc:\n{}\n\nSelect Blu-ray output and \
                     verify each authored output before burning.",
                    self.media_paths
                        .iter()
                        .map(|path| path.display().to_string())
                        .collect::<Vec<_>>()
                        .join("\n")
                );
            }
            Err(error) => self.show_error(format!("Could not open tsMuxeR: {error}")),
        }
    }

    fn start_transcode(&mut self) {
        if self.scanning || self.processing {
            return;
        }
        let (Some(input), Some(probe)) = (self.media_path.clone(), self.probe.clone()) else {
            self.show_error("Choose and scan a video before transcoding.");
            return;
        };
        let ffmpeg = PathBuf::from(self.ffmpeg.trim());
        if !ffmpeg.is_file() {
            self.show_error("Set a valid path to ffmpeg.exe before transcoding.");
            return;
        }
        let default_output = unique_output_path(&input);
        let output = FileDialog::new()
            .set_directory(input.parent().unwrap_or_else(|| Path::new(".")))
            .set_file_name(
                default_output
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy(),
            )
            .add_filter("Matroska video", &["mkv"])
            .save_file();
        let Some(mut output) = output else {
            return;
        };
        if output.extension().is_none() {
            output.set_extension("mkv");
        }
        if same_path(&input, &output) {
            self.show_error("The recoded copy must use a different file from the source.");
            return;
        }
        if output.exists() {
            self.show_error("Choose a new file name; the existing file will not be overwritten.");
            return;
        }
        let command =
            match create_transcode_command(&ffmpeg, &input, &output, &probe, &self.settings) {
                Ok(command) => command,
                Err(error) => {
                    self.show_error(error);
                    return;
                }
            };
        let duration = get_media_duration_seconds(&probe).ok();
        let denoising = if self.settings.reduce_heavy_grain {
            let passes = self.settings.heavy_grain_passes;
            format!(
                "heavy grain reduction ({passes} {})",
                if passes == 1 { "pass" } else { "passes" }
            )
        } else {
            self.settings.denoising.clone()
        };
        let prompt = format!(
            "Create a separate 720p 59.94 fps H.264 / AC-3 copy at 1280x720, preserving the \
             source display aspect ratio with borders where needed?\n\n\
             Video bitrate: {} Mbps.\nDenoising: {}.\nColor intensity: {}.\nSharpening: {}.\n\
             Interlaced frames will be deinterlaced. All audio tracks will be converted to \
             48 kHz AC-3; audio with more than 6 channels will be downmixed to 5.1. Subtitle \
             and data streams are omitted.\n\nOutput:\n{}",
            self.settings.video_bitrate / 1_000_000,
            denoising,
            self.settings.color_intensity,
            self.settings.sharpening,
            output.display()
        );
        if confirm("Create recoded copy", &prompt) {
            self.start_operation(vec![command], vec![output], duration, true);
        }
    }

    fn start_split_dialog(&mut self) {
        if self.scanning || self.processing {
            return;
        }
        let (Some(input), Some(probe)) = (self.media_path.clone(), self.probe.clone()) else {
            self.show_error("Choose and scan a video before splitting.");
            return;
        };
        let ffmpeg = PathBuf::from(self.ffmpeg.trim());
        if !ffmpeg.is_file() {
            self.show_error("Set a valid path to ffmpeg.exe before splitting.");
            return;
        }
        match SplitState::new(input, probe, ffmpeg) {
            Ok(split) => {
                self.split = Some(split);
                self.error = None;
            }
            Err(error) => self.show_error(error),
        }
    }

    fn create_split(&mut self, split: &SplitState, split_times: Vec<f64>) {
        let part_count = split_times.len() + 1;
        let output_paths = match unique_split_output_paths(&split.input, part_count) {
            Ok(paths) => paths,
            Err(error) => {
                self.show_error(error);
                return;
            }
        };
        let command = match create_split_copy_command(
            &split.ffmpeg,
            &split.input,
            &output_paths,
            &split.probe,
            &split_times,
        ) {
            Ok(command) => command,
            Err(error) => {
                self.show_error(error);
                return;
            }
        };
        let estimates =
            estimate_part_sizes(&split.input, &split.probe, split.duration, &split_times);
        let estimate_text = estimates
            .as_ref()
            .map(|sizes| {
                format!(
                    "Estimated sizes: {}.",
                    sizes
                        .iter()
                        .enumerate()
                        .map(|(index, size)| format!(
                            "Part {} {:.1} GB",
                            index + 1,
                            *size as f64 / 1_000_000_000.0
                        ))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            })
            .unwrap_or_else(|| "Part sizes could not be estimated in advance.".to_owned());
        let warnings: Vec<String> = estimates
            .as_ref()
            .into_iter()
            .flatten()
            .enumerate()
            .filter_map(|(index, size)| disc_size_warning(index + 1, *size))
            .collect();
        let warning_text = if warnings.is_empty() {
            String::new()
        } else {
            "\n\nWARNING: One or more parts exceed the 22 GB safety target or may exceed the \
             nominal 25 GB disc capacity. Stream copy will not reduce file size; you may need \
             more than two discs."
                .to_owned()
        };
        let split_description = if split_times.len() == 1 {
            format!(
                "Split at {}. Stream copy will cut at the next suitable video keyframe, which \
                 may differ from the selected point depending on keyframe spacing.",
                format_timestamp(split_times[0])
            )
        } else {
            format!(
                "Split at {} and {}. Stream copy will cut at nearby suitable video keyframes.",
                format_timestamp(split_times[0]),
                format_timestamp(split_times[1])
            )
        };
        let prompt = format!(
            "{split_description} The main video and audio streams are copied unchanged; subtitle \
             and data streams are omitted.\n\n{estimate_text}{warning_text}\n\n{}\n\nEach part \
             will preserve source streams and must be authored as a separate Blu-ray disc.",
            output_paths
                .iter()
                .enumerate()
                .map(|(index, path)| format!("Part {}:\n{}", index + 1, path.display()))
                .collect::<Vec<_>>()
                .join("\n\n")
        );
        if confirm(&format!("Create {part_count} Blu-ray parts"), &prompt) {
            let duration = Some(split.duration);
            self.split = None;
            self.start_operation(vec![command], output_paths, duration, false);
        }
    }

    fn start_operation(
        &mut self,
        commands: Vec<Vec<String>>,
        output_paths: Vec<PathBuf>,
        duration: Option<f64>,
        use_gpu: bool,
    ) {
        if self.processing {
            return;
        }
        self.processing = true;
        self.progress = duration
            .filter(|duration| duration.is_finite() && *duration > 0.0)
            .map(|_| 0.0);
        self.error = None;
        self.summary = format!("Processing {} output file(s)…", output_paths.len());
        let sender = self.sender.clone();
        let ffprobe = PathBuf::from(self.ffprobe.trim());
        let bitrate = self.settings.video_bitrate;
        thread::spawn(move || {
            let mut ffmpeg_succeeded = false;
            let result = (|| {
                for mut command in commands {
                    if use_gpu && command.iter().any(|arg| arg == "-c:v") {
                        let ffmpeg = PathBuf::from(&command[0]);
                        let encoder =
                            find_hardware_video_encoder(&ffmpeg, bitrate).unwrap_or("libx264");
                        let _ = sender.send(UiEvent::EncoderSelected(encoder.to_owned()));
                        command = configure_video_encoder(&command, encoder)?;
                    }
                    run_ffmpeg_progress(&command, duration, &sender)?;
                }
                for path in &output_paths {
                    if !path.is_file() {
                        return Err(format!(
                            "ffmpeg did not create the expected output file:\n{}",
                            path.display()
                        ));
                    }
                }
                ffmpeg_succeeded = true;
                output_paths
                    .iter()
                    .map(|path| probe_file(&ffprobe, path))
                    .collect::<Result<Vec<_>, _>>()
            })();
            if result.is_err() && !ffmpeg_succeeded {
                for path in &output_paths {
                    let _ = std::fs::remove_file(path);
                }
            }
            let _ = sender.send(UiEvent::OperationFinished {
                paths: output_paths,
                result,
                ffmpeg_succeeded,
            });
        });
    }

    fn poll_events(&mut self, ctx: &egui::Context) {
        while let Ok(event) = self.receiver.try_recv() {
            match event {
                UiEvent::ScanFinished { path, result } => {
                    self.scanning = false;
                    match result {
                        Ok((probe, checks)) => {
                            self.show_report(path, probe, checks);
                        }
                        Err(error) => {
                            self.summary = "Scan failed.".to_owned();
                            self.show_error(error);
                        }
                    }
                }
                UiEvent::PreviewFinished { generation, result } => {
                    let Some(split) = self.split.as_mut() else {
                        continue;
                    };
                    if generation != split.preview_generation {
                        continue;
                    }
                    match result {
                        Ok(bytes) => match decode_texture(ctx, &bytes, "split-preview") {
                            Ok(texture) => {
                                split.preview = Some(texture);
                                split.preview_error = None;
                            }
                            Err(error) => split.preview_error = Some(error),
                        },
                        Err(error) => split.preview_error = Some(error),
                    }
                }
                UiEvent::PlaybackFrame {
                    generation,
                    position,
                    bytes,
                } => {
                    let Some(split) = self.split.as_mut() else {
                        continue;
                    };
                    if split.playback.as_ref().map(|session| session.generation) != Some(generation)
                    {
                        continue;
                    }
                    match decode_texture(ctx, &bytes, "split-playback") {
                        Ok(texture) => {
                            split.preview = Some(texture);
                            split.preview_error = None;
                            split.set_position(position);
                            split.preview_requested_position = Some(position);
                        }
                        Err(error) => split.preview_error = Some(error),
                    }
                }
                UiEvent::PlaybackFinished { generation, error } => {
                    if let Some(split) = self.split.as_mut() {
                        if split.playback.as_ref().map(|session| session.generation)
                            == Some(generation)
                        {
                            split.playback = None;
                            split.preview_error = error;
                        }
                    }
                }
                UiEvent::EncoderSelected(encoder) => {
                    let kind = if encoder == "libx264" { "CPU" } else { "GPU" };
                    self.summary = format!("Using {kind} video encoder ({encoder}).");
                }
                UiEvent::Progress(progress) => {
                    self.progress = progress;
                    if let Some(progress) = progress {
                        self.summary = format!("Processing: {:.0}% complete", progress * 100.0);
                    }
                }
                UiEvent::OperationFinished {
                    paths,
                    result,
                    ffmpeg_succeeded,
                } => {
                    self.processing = false;
                    self.progress = None;
                    match result {
                        Ok(probes) => self.show_output_report(paths, probes),
                        Err(error) => {
                            self.summary = if ffmpeg_succeeded {
                                "Created output, but its report could not be generated.".to_owned()
                            } else {
                                "Media processing failed.".to_owned()
                            };
                            self.show_error(error);
                        }
                    }
                }
            }
        }
    }

    fn show_report(&mut self, path: PathBuf, probe: Value, checks: Vec<Check>) {
        self.media_path = Some(path.clone());
        self.media_paths = vec![path.clone()];
        self.probe = Some(probe);
        self.checks = sort_checks(checks);
        self.all_passed = self.checks.iter().all(|check| check.status == Status::Pass);
        let failures = self
            .checks
            .iter()
            .filter(|check| check.status == Status::Fail)
            .count();
        let reviews = self
            .checks
            .iter()
            .filter(|check| check.status == Status::Review)
            .count();
        let passed = self
            .checks
            .iter()
            .filter(|check| check.status == Status::Pass)
            .count();
        self.summary = if self.all_passed {
            format!(
                "{}: no deficiencies found in the checks performed ({passed} passed). \
                 This is not a full Blu-ray certification.",
                path.file_name().unwrap_or_default().to_string_lossy()
            )
        } else if failures > 0 {
            format!(
                "{}: {failures} deficiency/deficiencies, {reviews} item(s) needing review, \
                 {passed} passed. See the report; tsMuxeR is disabled.",
                path.file_name().unwrap_or_default().to_string_lossy()
            )
        } else {
            format!(
                "{}: no failed checks, but {reviews} item(s) could not be verified \
                 ({passed} passed). See the report; tsMuxeR is disabled.",
                path.file_name().unwrap_or_default().to_string_lossy()
            )
        };
    }

    fn show_output_report(&mut self, paths: Vec<PathBuf>, probes: Vec<Value>) {
        let checks_by_part: Vec<Vec<Check>> = probes.iter().map(inspect_streams).collect();
        self.all_passed = checks_by_part
            .iter()
            .flatten()
            .all(|check| check.status == Status::Pass);
        self.checks = checks_by_part
            .iter()
            .enumerate()
            .flat_map(|(index, checks)| {
                let mut checks = sort_checks(checks.clone());
                if paths.len() > 1 {
                    for check in &mut checks {
                        check.title = format!("Part {} - {}", index + 1, check.title);
                    }
                }
                checks
            })
            .collect();
        self.media_path = paths.first().cloned();
        self.media_paths = paths.clone();
        self.probe = probes.first().cloned();
        if paths.len() == 1 {
            let name = paths[0].file_name().unwrap_or_default().to_string_lossy();
            let failure_count = self
                .checks
                .iter()
                .filter(|c| c.status == Status::Fail)
                .count();
            let review_count = self
                .checks
                .iter()
                .filter(|c| c.status == Status::Review)
                .count();
            self.summary = format!(
                "Transcoded copy rescanned: {name}: {failure_count} failed, \
                 {review_count} need review."
            );
        } else {
            let result = if self.all_passed {
                "passed".to_owned()
            } else {
                let failures = self
                    .checks
                    .iter()
                    .filter(|c| c.status == Status::Fail)
                    .count();
                let reviews = self
                    .checks
                    .iter()
                    .filter(|c| c.status == Status::Review)
                    .count();
                format!("{failures} failed, {reviews} need review")
            };
            self.summary = format!(
                "Created {} parts and rescanned them ({result}). Verify each authored disc/ISO \
                 fits and plays before burning.",
                paths.len()
            );
            let warnings: Vec<String> = paths
                .iter()
                .enumerate()
                .filter_map(|(index, path)| {
                    path.metadata()
                        .ok()
                        .and_then(|metadata| disc_size_warning(index + 1, metadata.len()))
                })
                .collect();
            if !warnings.is_empty() {
                self.show_error(format!(
                    "The stream-copied output sizes exceed the recommended limits:\n\n{}",
                    warnings.join("\n")
                ));
            }
        }
    }

    fn render_split_window(&mut self, ctx: &egui::Context) {
        let Some(mut split) = self.split.take() else {
            return;
        };
        let mut open = true;
        let mut create_times = None;
        let mut cancel = false;
        egui::Window::new("Choose split point")
            .open(&mut open)
            .resizable(true)
            .default_width(760.0)
            .show(ctx, |ui| {
                ui.label(
                    "Choose where the parts end. Three-part mode lets you edit both cuts. \
                     Stream copy places actual cuts at suitable video keyframes.",
                );
                ui.add_space(8.0);
                if let Some(texture) = &split.preview {
                    ui.image((texture.id(), egui::vec2(640.0, 360.0)));
                } else {
                    ui.allocate_ui_with_layout(
                        egui::vec2(640.0, 240.0),
                        egui::Layout::centered_and_justified(egui::Direction::TopDown),
                        |ui| {
                            ui.label(
                                split
                                    .preview_error
                                    .as_deref()
                                    .unwrap_or("Loading preview…"),
                            );
                        },
                    );
                }
                ui.horizontal(|ui| {
                    let is_playing = split.playback.is_some();
                    if ui
                        .button(if is_playing { "Pause" } else { "Play" })
                        .clicked()
                    {
                        if is_playing {
                            split.stop_playback();
                        } else {
                            start_playback(&mut split, self.sender.clone());
                        }
                    }
                    if ui.button("−1 frame").clicked() {
                        let (min, max) = split.bounds().unwrap_or((
                            split.frame_interval,
                            split.duration - split.frame_interval,
                        ));
                        let position = step_split_position(
                            split.position,
                            split.frame_interval,
                            -1,
                            min,
                            max,
                        );
                        split.set_position(position);
                    }
                    if ui.button("+1 frame").clicked() {
                        let (min, max) = split.bounds().unwrap_or((
                            split.frame_interval,
                            split.duration - split.frame_interval,
                        ));
                        let position = step_split_position(
                            split.position,
                            split.frame_interval,
                            1,
                            min,
                            max,
                        );
                        split.set_position(position);
                    }
                    ui.label("Use frame buttons or the slider to set the cut.");
                });
                ui.add_space(4.0);
                let (minimum, maximum) = split.bounds().unwrap_or((
                    split.frame_interval,
                    split.duration - split.frame_interval,
                ));
                let mut position = split.position;
                if ui
                    .add(
                        egui::Slider::new(&mut position, minimum..=maximum)
                            .show_value(false)
                            .text("Split position"),
                    )
                    .changed()
                {
                    split.stop_playback();
                    split.set_position(position);
                }
                ui.horizontal(|ui| {
                    ui.label("Split at (seconds):");
                    let mut position = split.position;
                    if ui
                        .add(
                            egui::DragValue::new(&mut position)
                                .range(minimum..=maximum)
                                .speed(split.frame_interval)
                                .max_decimals(3),
                        )
                        .changed()
                    {
                        split.stop_playback();
                        split.set_position(position);
                    }
                    ui.label(format!("({})", format_timestamp(split.position)));
                });
                let two_estimates = estimate_part_sizes(
                    &split.input,
                    &split.probe,
                    split.duration,
                    &[split.two_part_time],
                );
                let equal_three = equal_split_times(split.duration, 3).unwrap_or_default();
                let three_times = if split.three_part_mode {
                    split.three_part_times.to_vec()
                } else {
                    equal_three
                };
                let three_estimates = estimate_part_sizes(
                    &split.input,
                    &split.probe,
                    split.duration,
                    &three_times,
                );
                let offer_three = two_estimates.as_ref().is_none_or(|sizes| {
                    sizes.iter().any(|size| *size > SAFE_DISC_FILE_SIZE_BYTES)
                });
                let can_make_three = split.duration >= 3.0 * split.frame_interval;
                let toggle_three = split.three_part_mode || (offer_three && can_make_three);
                if split.three_part_mode {
                    ui.horizontal(|ui| {
                        ui.label("3-part cut to edit:");
                        if ui
                            .selectable_value(&mut split.active_cut, 0, "After Part 1")
                            .clicked()
                        {
                            split.set_position(split.three_part_times[0]);
                        }
                        if ui
                            .selectable_value(&mut split.active_cut, 1, "After Part 2")
                            .clicked()
                        {
                            split.set_position(split.three_part_times[1]);
                        }
                    });
                    if let Some(sizes) = three_estimates {
                        ui.label(format!(
                            "Three-part estimate: {}. Cut 1: {}; Cut 2:{}",
                            format_sizes(&sizes),
                            format_timestamp(split.three_part_times[0]),
                            format_timestamp(split.three_part_times[1])
                        ));
                        show_size_warnings(ui, &sizes);
                    } else {
                        ui.label(
                            "Three-part size estimate unavailable; exact sizes will be checked \
                             after splitting.",
                        );
                    }
                } else if let Some(sizes) = two_estimates {
                    ui.label(format!(
                        "Estimated sizes (duration-based): {}. The cut may move to a nearby keyframe.",
                        format_sizes(&sizes)
                    ));
                    show_size_warnings(ui, &sizes);
                    if offer_three {
                        if let Some(sizes) = three_estimates {
                            ui.label(format!("Three equal-duration parts: {}.", format_sizes(&sizes)));
                        }
                    }
                } else {
                    ui.label(
                        "Source size estimate unavailable; exact part sizes will be checked \
                         after splitting.",
                    );
                }
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(toggle_three, egui::Button::new(if split.three_part_mode {
                            "Back to two-part split"
                        } else {
                            "Configure three-part split"
                        }))
                        .clicked()
                    {
                        split.stop_playback();
                        if split.three_part_mode {
                            split.three_part_mode = false;
                            split.active_cut = 0;
                            split.set_position(split.two_part_time);
                        } else {
                            split.three_part_mode = true;
                            split.three_part_times = [split.duration / 3.0, split.duration * 2.0 / 3.0];
                            split.active_cut = 0;
                            split.set_position(split.three_part_times[0]);
                        }
                    }
                    if ui
                        .button(if split.three_part_mode {
                            "Create three parts"
                        } else {
                            "Create two parts"
                        })
                        .clicked()
                    {
                        create_times = Some(if split.three_part_mode {
                            split.three_part_times.to_vec()
                        } else {
                            vec![split.two_part_time]
                        });
                    }
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                });
            });
        if let Some(times) = create_times {
            split.stop_playback();
            self.create_split(&split, times);
        } else if !open || cancel {
            split.stop_playback();
        } else {
            self.schedule_split_preview(&mut split);
            self.split = Some(split);
        }
    }

    fn schedule_split_preview(&self, split: &mut SplitState) {
        if split.playback.is_some()
            || split
                .preview_requested_position
                .is_some_and(|position| (position - split.position).abs() < 0.000_001)
            || split.last_seek.elapsed() < Duration::from_millis(250)
        {
            return;
        }
        split.preview_generation += 1;
        let generation = split.preview_generation;
        let position = split.position;
        split.preview_requested_position = Some(position);
        let sender = self.sender.clone();
        let ffmpeg = split.ffmpeg.clone();
        let input = split.input.clone();
        thread::spawn(move || {
            let result = extract_preview_frame(&ffmpeg, &input, position);
            let _ = sender.send(UiEvent::PreviewFinished { generation, result });
        });
    }
}

fn section_frame(
    ui: &mut egui::Ui,
    title: &str,
    fill: egui::Color32,
    border: egui::Color32,
    add: impl FnOnce(&mut egui::Ui),
) {
    let ink = egui::Color32::from_rgb(20, 40, 90);
    egui::Frame::new()
        .fill(fill)
        .stroke(egui::Stroke::new(2.0_f32, border))
        .corner_radius(egui::CornerRadius::same(8))
        .inner_margin(egui::Margin::same(10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.visuals_mut().widgets.noninteractive.fg_stroke.color = ink;
            ui.label(egui::RichText::new(title).strong().size(16.0).color(ink));
            ui.add_space(4.0);
            add(ui);
        });
}

fn action_button(ui: &mut egui::Ui, enabled: bool, text: &str, fill: egui::Color32) -> bool {
    ui.add_enabled(
        enabled,
        egui::Button::new(
            egui::RichText::new(text)
                .size(16.0)
                .strong()
                .color(egui::Color32::WHITE),
        )
        .fill(fill)
        .min_size(egui::vec2(190.0, 48.0))
        .corner_radius(egui::CornerRadius::same(8)),
    )
    .clicked()
}

impl BluRayPreflightApp {
    fn tools_section(&mut self, ui: &mut egui::Ui) {
        let tools: [(&str, bool, &str, &str); 3] = [
            (
                "ffmpeg",
                Path::new(&self.ffmpeg).is_file(),
                "converts the video. Install: run `winget install Gyan.FFmpeg` in a terminal.",
                "ffmpeg executable",
            ),
            (
                "ffprobe",
                Path::new(&self.ffprobe).is_file(),
                "inspects video and audio streams. It is installed together with ffmpeg \
                 (`winget install Gyan.FFmpeg`).",
                "ffprobe executable",
            ),
            (
                "tsMuxeR",
                Path::new(&self.tsmuxer).is_file(),
                "builds the Blu-ray structure. Download tsMuxeR from \
                 github.com/justdan96/tsMuxer/releases and unzip it.",
                "tsMuxeR GUI",
            ),
        ];
        if tools.iter().all(|tool| tool.1) {
            ui.horizontal(|ui| {
                for (index, tool) in tools.iter().enumerate() {
                    let label = egui::RichText::new(format!("{}  ✔", tool.0));
                    if ui
                        .button(label.color(egui::Color32::from_rgb(120, 230, 150)))
                        .clicked()
                    {
                        self.shown_tool = if self.shown_tool == Some(index) {
                            None
                        } else {
                            Some(index)
                        };
                    }
                }
            });
            if let Some(index) = self.shown_tool {
                let mut path = match index {
                    0 => self.ffmpeg.clone(),
                    1 => self.ffprobe.clone(),
                    _ => self.tsmuxer.clone(),
                };
                ui.add_sized(
                    [ui.available_width(), 22.0],
                    egui::TextEdit::singleline(&mut path),
                );
            }
            return;
        }
        ui.label(
            "This app needs ffmpeg, ffprobe and tsMuxeR. Install the missing ones below, \
             then press Browse to point the app at them.",
        );
        for (index, tool) in tools.iter().enumerate() {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if tool.1 {
                    ui.colored_label(
                        egui::Color32::from_rgb(120, 230, 150),
                        format!("{} ✔", tool.0),
                    );
                } else {
                    ui.colored_label(
                        egui::Color32::from_rgb(255, 120, 120),
                        format!("{} ✖", tool.0),
                    );
                    ui.label(tool.2);
                }
            });
            if !tool.1 {
                ui.horizontal(|ui| {
                    let target = match index {
                        0 => &mut self.ffmpeg,
                        1 => &mut self.ffprobe,
                        _ => &mut self.tsmuxer,
                    };
                    ui.add_sized([560.0, 22.0], egui::TextEdit::singleline(target));
                    if ui.button("Browse…").clicked() {
                        if let Some(path) =
                            FileDialog::new().add_filter(tool.3, &["exe"]).pick_file()
                        {
                            *target = path.to_string_lossy().into_owned();
                        }
                    }
                });
            }
        }
    }
}

impl eframe::App for BluRayPreflightApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_events(ctx);
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.horizontal(|ui| {
                if let Some(logo) = &self.logo {
                    ui.image((logo.id(), egui::vec2(64.0, 64.0)));
                }
                ui.vertical(|ui| {
                    ui.label(
                        egui::RichText::new("Blu-ray Video Preflight")
                            .size(26.0)
                            .strong()
                            .color(ACCENT_LIGHT),
                    );
                    ui.label(
                        "Inspect video/audio streams, create a 720p 59.94 fps H.264 + AC-3 \
                         copy, then review the report before tsMuxeR.",
                    );
                });
            });
            ui.add_space(8.0);
            section_frame(
                ui,
                "Required tools",
                egui::Color32::from_rgb(222, 236, 252),
                egui::Color32::from_rgb(60, 120, 210),
                |ui| self.tools_section(ui),
            );
            ui.add_space(6.0);
            section_frame(
                ui,
                "Actions",
                egui::Color32::from_rgb(222, 244, 230),
                egui::Color32::from_rgb(40, 160, 90),
                |ui| {
                    ui.horizontal(|ui| {
                        let idle = !self.scanning && !self.processing;
                        let has_media = self.media_path.is_some() && idle;
                        if action_button(
                            ui,
                            idle,
                            "Choose video and scan…",
                            egui::Color32::from_rgb(30, 110, 220),
                        ) {
                            self.choose_video();
                        }
                        if action_button(
                            ui,
                            has_media,
                            "Create 720p 59.94 copy",
                            egui::Color32::from_rgb(30, 150, 80),
                        ) {
                            self.start_transcode();
                        }
                        if action_button(
                            ui,
                            has_media,
                            "Create two disc parts",
                            egui::Color32::from_rgb(220, 120, 20),
                        ) {
                            self.start_split_dialog();
                        }
                        if action_button(
                            ui,
                            self.all_passed && !self.processing,
                            "Open tsMuxeR GUI",
                            egui::Color32::from_rgb(140, 60, 190),
                        ) {
                            self.open_ts_muxer();
                        }
                    });
                },
            );
            ui.add_space(6.0);
            section_frame(
                ui,
                "Filters",
                egui::Color32::from_rgb(250, 240, 220),
                egui::Color32::from_rgb(220, 150, 40),
                |ui| {
                    ui.horizontal(|ui| {
                        ui.label("Video bitrate:");
                        egui::ComboBox::from_id_salt("bitrate")
                            .selected_text(format!(
                                "{} Mbps",
                                self.settings.video_bitrate / 1_000_000
                            ))
                            .show_ui(ui, |ui| {
                                for mbps in 16..=22 {
                                    ui.selectable_value(
                                        &mut self.settings.video_bitrate,
                                        mbps * 1_000_000,
                                        format!("{mbps} Mbps"),
                                    );
                                }
                            });
                        ui.label("Denoising:");
                        ui.add_enabled_ui(!self.settings.reduce_heavy_grain, |ui| {
                            choice_combo(
                                ui,
                                "denoising",
                                &mut self.settings.denoising,
                                &["extralight", "light", "medium", "heavy", "very heavy"],
                            );
                        });
                        ui.label("Color intensity:");
                        choice_combo(
                            ui,
                            "color-intensity",
                            &mut self.settings.color_intensity,
                            &["off", "light", "medium", "strong"],
                        );
                        ui.label("Sharpening:");
                        choice_combo(
                            ui,
                            "sharpening",
                            &mut self.settings.sharpening,
                            &["off", "light", "medium", "high"],
                        );
                    });
                    ui.horizontal(|ui| {
                        ui.add(egui::Checkbox::new(
                            &mut self.settings.reduce_heavy_grain,
                            egui::RichText::new("Reduce heavy grain")
                                .color(egui::Color32::from_rgb(20, 40, 90)),
                        ))
                        .on_hover_text(
                            "Use stronger denoising for grainy low-light footage. \
                             This overrides the denoising selection and may soften detail.",
                        );
                        ui.add_enabled_ui(self.settings.reduce_heavy_grain, |ui| {
                            ui.label("Passes:");
                            egui::ComboBox::from_id_salt("heavy-grain-passes")
                                .selected_text(self.settings.heavy_grain_passes.to_string())
                                .show_ui(ui, |ui| {
                                    for passes in 1..=3 {
                                        ui.selectable_value(
                                            &mut self.settings.heavy_grain_passes,
                                            passes,
                                            passes.to_string(),
                                        );
                                    }
                                });
                        })
                        .response
                        .on_hover_text(
                            "More passes reduce more grain but take longer and may soften detail.",
                        );
                    });
                },
            );
            ui.add_space(8.0);
            if self.scanning {
                ui.add(
                    egui::ProgressBar::new(0.0)
                        .animate(true)
                        .text("Scanning with ffprobe…")
                        .desired_width(ui.available_width()),
                );
            } else if self.processing {
                if let Some(progress) = self.progress {
                    ui.add(
                        egui::ProgressBar::new(progress)
                            .text(format!("{:.0}%", progress * 100.0))
                            .desired_width(ui.available_width()),
                    );
                } else {
                    ui.add(
                        egui::ProgressBar::new(0.0)
                            .animate(true)
                            .text("Processing media…")
                            .desired_width(ui.available_width()),
                    );
                }
            }
            if let Some(path) = &self.media_path {
                ui.label(format!("Selected: {}", path.display()));
            }
            egui::Frame::group(ui.style()).show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .max_height(380.0)
                    .show(ui, |ui| {
                        egui::Grid::new("preflight-report")
                            .striped(true)
                            .num_columns(2)
                            .show(ui, |ui| {
                                ui.strong("Result");
                                ui.strong("Check");
                                ui.end_row();
                                for check in &self.checks {
                                    ui.colored_label(
                                        status_color(check.status),
                                        check.status.label(),
                                    );
                                    ui.label(format!("{}: {}", check.title, check.detail));
                                    ui.end_row();
                                }
                            });
                    });
            });
            ui.add_space(8.0);
            ui.label(&self.summary);
            if let Some(error) = &self.error {
                ui.colored_label(egui::Color32::from_rgb(190, 30, 30), error);
            }
        });
        self.render_split_window(ctx);
        if self.scanning || self.processing || self.split.is_some() {
            ctx.request_repaint_after(Duration::from_millis(30));
        }
    }
}

const ACCENT: egui::Color32 = egui::Color32::from_rgb(33, 118, 255);
const ACCENT_LIGHT: egui::Color32 = egui::Color32::from_rgb(225, 240, 255);
const PANEL_BG: egui::Color32 = egui::Color32::from_rgb(52, 108, 190);
const SURFACE_BG: egui::Color32 = egui::Color32::from_rgb(60, 118, 200);

fn apply_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = PANEL_BG;
    visuals.window_fill = SURFACE_BG;
    visuals.extreme_bg_color = egui::Color32::from_rgb(30, 66, 130);
    visuals.faint_bg_color = egui::Color32::from_rgb(58, 114, 196);
    visuals.hyperlink_color = ACCENT_LIGHT;
    visuals.selection.bg_fill = ACCENT;
    visuals.selection.stroke = egui::Stroke::new(1.0_f32, egui::Color32::WHITE);
    visuals.window_stroke = egui::Stroke::new(1.0_f32, ACCENT);
    let rounding = egui::CornerRadius::same(6);
    let widgets = &mut visuals.widgets;
    widgets.noninteractive.bg_stroke =
        egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(110, 160, 230));
    widgets.noninteractive.fg_stroke.color = egui::Color32::from_rgb(205, 218, 240);
    widgets.inactive.bg_fill = egui::Color32::from_rgb(24, 64, 140);
    widgets.inactive.weak_bg_fill = egui::Color32::from_rgb(24, 64, 140);
    widgets.inactive.fg_stroke.color = egui::Color32::WHITE;
    widgets.hovered.bg_fill = egui::Color32::from_rgb(40, 110, 220);
    widgets.hovered.weak_bg_fill = egui::Color32::from_rgb(40, 110, 220);
    widgets.hovered.fg_stroke.color = egui::Color32::WHITE;
    widgets.active.bg_fill = ACCENT;
    widgets.active.weak_bg_fill = ACCENT;
    widgets.active.fg_stroke.color = egui::Color32::WHITE;
    for style in [
        &mut widgets.noninteractive,
        &mut widgets.inactive,
        &mut widgets.hovered,
        &mut widgets.active,
        &mut widgets.open,
    ] {
        style.corner_radius = rounding;
    }
    ctx.set_theme(egui::ThemePreference::Dark);
    ctx.set_visuals_of(egui::Theme::Dark, visuals);
    ctx.style_mut(|style| {
        style.spacing.button_padding = egui::vec2(10.0, 5.0);
        style.spacing.item_spacing = egui::vec2(8.0, 7.0);
    });
}

fn load_logo(ctx: &egui::Context) -> Option<egui::TextureHandle> {
    let image = image::load_from_memory(ICON_PNG).ok()?;
    let image = image::imageops::resize(
        &image.into_rgba8(),
        128,
        128,
        image::imageops::FilterType::Lanczos3,
    );
    let size = [image.width() as usize, image.height() as usize];
    let color_image = egui::ColorImage::from_rgba_unmultiplied(size, image.as_raw());
    Some(ctx.load_texture("app-logo", color_image, egui::TextureOptions::LINEAR))
}

fn status_color(status: Status) -> egui::Color32 {
    match status {
        Status::Pass => egui::Color32::from_rgb(70, 215, 120),
        Status::Review => egui::Color32::from_rgb(255, 196, 61),
        Status::Fail => egui::Color32::from_rgb(255, 96, 96),
    }
}

fn sort_checks(mut checks: Vec<Check>) -> Vec<Check> {
    checks.sort_by_key(|check| check.status.sort_order());
    checks
}

fn choice_combo(ui: &mut egui::Ui, id: &str, value: &mut String, options: &[&str]) {
    egui::ComboBox::from_id_salt(id)
        .selected_text(value.as_str())
        .show_ui(ui, |ui| {
            for option in options {
                ui.selectable_value(value, (*option).to_owned(), *option);
            }
        });
}

fn same_path(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    left.canonicalize().ok() == right.canonicalize().ok() && right.exists()
}

fn confirm(title: &str, description: &str) -> bool {
    MessageDialog::new()
        .set_title(title)
        .set_description(description)
        .set_buttons(MessageButtons::YesNo)
        .show()
        == MessageDialogResult::Yes
}

fn decode_texture(
    ctx: &egui::Context,
    bytes: &[u8],
    name: &str,
) -> Result<egui::TextureHandle, String> {
    let image = ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|error| error.to_string())?
        .decode()
        .map_err(|error| error.to_string())?
        .to_rgba8();
    let size = [image.width() as usize, image.height() as usize];
    let color_image = egui::ColorImage::from_rgba_unmultiplied(size, image.as_raw());
    Ok(ctx.load_texture(name, color_image, egui::TextureOptions::LINEAR))
}

fn run_ffmpeg_progress(
    command: &[String],
    duration: Option<f64>,
    sender: &mpsc::Sender<UiEvent>,
) -> Result<(), String> {
    if command.is_empty() {
        return Err("FFmpeg command is empty.".to_owned());
    }
    let mut args = command[1..].to_vec();
    let output_index = args
        .len()
        .checked_sub(1)
        .ok_or_else(|| "FFmpeg command has no output path.".to_owned())?;
    args.splice(
        output_index..output_index,
        [
            "-progress".to_owned(),
            "pipe:1".to_owned(),
            "-nostats".to_owned(),
        ],
    );
    let mut child = hidden_command(&command[0])
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| error.to_string())?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "Could not read FFmpeg progress.".to_owned())?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "Could not read FFmpeg errors.".to_owned())?;
    let stderr_reader = thread::spawn(move || -> Result<String, String> {
        let mut text = String::new();
        let mut reader = BufReader::new(stderr);
        reader
            .read_to_string(&mut text)
            .map_err(|error| error.to_string())?;
        Ok(text)
    });
    let mut progress_reader = BufReader::new(stdout);
    let mut progress_error = None;
    loop {
        let mut line = String::new();
        match progress_reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(error) => {
                progress_error = Some(error.to_string());
                break;
            }
        }
        if let (Some(duration), Some(value)) = (duration, line.strip_prefix("out_time_ms=")) {
            if let Ok(microseconds) = value.trim().parse::<f64>() {
                let ratio = (microseconds / 1_000_000.0 / duration).clamp(0.0, 1.0) as f32;
                let _ = sender.send(UiEvent::Progress(Some(ratio)));
            }
        }
    }
    if progress_error.is_some() {
        let _ = child.kill();
    }
    let status = child.wait().map_err(|error| error.to_string())?;
    let stderr = stderr_reader
        .join()
        .map_err(|_| "Could not collect FFmpeg errors.".to_owned())??;
    if let Some(error) = progress_error {
        return Err(error);
    }
    if !status.success() {
        return Err(if stderr.trim().is_empty() {
            format!("ffmpeg exited with code {}.", status.code().unwrap_or(-1))
        } else {
            stderr.trim().to_owned()
        });
    }
    Ok(())
}

fn format_sizes(sizes: &[u64]) -> String {
    sizes
        .iter()
        .enumerate()
        .map(|(index, size)| {
            format!(
                "Part {} {:.1} GB",
                index + 1,
                *size as f64 / 1_000_000_000.0
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn show_size_warnings(ui: &mut egui::Ui, sizes: &[u64]) {
    if sizes.iter().any(|size| *size > SAFE_DISC_FILE_SIZE_BYTES) {
        ui.colored_label(
            egui::Color32::from_rgb(180, 90, 0),
            "WARNING: Stream copy will not reduce file size; adjust the split or use more discs.",
        );
    }
}

fn start_playback(split: &mut SplitState, sender: mpsc::Sender<UiEvent>) {
    split.stop_playback();
    split.playback_generation += 1;
    split.preview_generation += 1;
    let generation = split.playback_generation;
    let start_position = split.position;
    let ffmpeg = split.ffmpeg.clone();
    let input = split.input.clone();
    let cancel = Arc::new(AtomicBool::new(false));
    let child_control = Arc::new(Mutex::new(None));
    let session = PlaybackSession {
        generation,
        cancel: Arc::clone(&cancel),
        child: Arc::clone(&child_control),
    };
    split.playback = Some(session);
    split.preview_error = None;
    thread::spawn(move || {
        let result = (|| -> Result<(), String> {
            let mut child = hidden_command(ffmpeg)
                .args([
                    "-hide_banner",
                    "-nostdin",
                    "-v",
                    "error",
                    "-ss",
                ])
                .arg(format!("{start_position:.6}"))
                .args(["-re", "-i"])
                .arg(input)
                .args([
                    "-an",
                    "-sn",
                    "-dn",
                    "-vf",
                    "scale=640:360:force_original_aspect_ratio=decrease,pad=640:360:(ow-iw)/2:(oh-ih)/2:black,fps=10",
                    "-f",
                    "rawvideo",
                    "-pix_fmt",
                    "rgb24",
                    "pipe:1",
                ])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|error| error.to_string())?;
            let mut stdout = child
                .stdout
                .take()
                .ok_or_else(|| "Could not open FFmpeg preview output.".to_owned())?;
            let stderr = child
                .stderr
                .take()
                .ok_or_else(|| "Could not open FFmpeg preview errors.".to_owned())?;
            let stderr_reader = thread::spawn(move || -> Result<String, String> {
                let mut text = String::new();
                let mut reader = BufReader::new(stderr);
                reader
                    .read_to_string(&mut text)
                    .map_err(|error| error.to_string())?;
                Ok(text)
            });
            if let Ok(mut guard) = child_control.lock() {
                *guard = Some(child);
            } else {
                return Err("Could not manage FFmpeg preview playback.".to_owned());
            }
            if cancel.load(Ordering::Relaxed) {
                if let Ok(mut guard) = child_control.lock() {
                    if let Some(child) = guard.as_mut() {
                        let _ = child.kill();
                    }
                }
            }
            let mut frame_index = 0u64;
            loop {
                if cancel.load(Ordering::Relaxed) {
                    break;
                }
                let mut frame = vec![0; PREVIEW_FRAME_BYTES];
                match stdout.read_exact(&mut frame) {
                    Ok(()) => {
                        let position =
                            start_position + frame_index as f64 / PREVIEW_FRAME_RATE as f64;
                        frame_index += 1;
                        if sender
                            .send(UiEvent::PlaybackFrame {
                                generation,
                                position,
                                bytes: frame,
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => break,
                    Err(error) => return Err(error.to_string()),
                }
            }
            let status = if let Ok(mut guard) = child_control.lock() {
                if let Some(mut child) = guard.take() {
                    child.wait().map_err(|error| error.to_string())?
                } else {
                    return Err("FFmpeg preview process exited unexpectedly.".to_owned());
                }
            } else {
                return Err("Could not manage FFmpeg preview playback.".to_owned());
            };
            let stderr = stderr_reader
                .join()
                .map_err(|_| "Could not collect FFmpeg preview errors.".to_owned())??;
            if !cancel.load(Ordering::Relaxed) && !status.success() {
                return Err(if stderr.trim().is_empty() {
                    format!(
                        "FFmpeg playback exited with code {}.",
                        status.code().unwrap_or(-1)
                    )
                } else {
                    stderr.trim().to_owned()
                });
            }
            Ok(())
        })();
        if let Ok(mut guard) = child_control.lock() {
            if let Some(mut child) = guard.take() {
                if child.try_wait().ok().flatten().is_none() {
                    let _ = child.kill();
                }
                let _ = child.wait();
            }
        }
        let error = result.err().filter(|_| !cancel.load(Ordering::Relaxed));
        let _ = sender.send(UiEvent::PlaybackFinished { generation, error });
    });
}

fn install_crash_log() {
    let log_path = std::env::temp_dir().join("BluRayPreflight-crash.log");
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = std::fs::write(
            &log_path,
            format!("{info}\n\n{}", std::backtrace::Backtrace::force_capture()),
        );
        default_hook(info);
    }));
}

fn main() -> eframe::Result<()> {
    install_crash_log();
    let icon = image::load_from_memory(ICON_PNG)
        .map(|image| {
            image::imageops::resize(
                &image.into_rgba8(),
                256,
                256,
                image::imageops::FilterType::Lanczos3,
            )
        })
        .ok();
    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size([1320.0, 760.0])
        .with_min_inner_size([1100.0, 620.0]);
    if let Some(icon) = icon {
        let (width, height) = icon.dimensions();
        viewport = viewport.with_icon(egui::IconData {
            rgba: icon.into_raw(),
            width,
            height,
        });
    }
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    eframe::run_native(
        "Blu-ray Video Preflight",
        options,
        Box::new(|creation_context| {
            apply_theme(&creation_context.egui_ctx);
            let mut app = BluRayPreflightApp::new();
            app.logo = load_logo(&creation_context.egui_ctx);
            Ok(Box::new(app))
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ffmpeg_reports_progress_before_finishing() {
        let Some(ffmpeg) = find_program("ffmpeg") else {
            eprintln!("Skipping FFmpeg integration test: ffmpeg is not on PATH.");
            return;
        };
        let command = vec![
            ffmpeg.to_string_lossy().into_owned(),
            "-hide_banner".to_owned(),
            "-nostdin".to_owned(),
            "-v".to_owned(),
            "error".to_owned(),
            "-stats_period".to_owned(),
            "0.1".to_owned(),
            "-re".to_owned(),
            "-f".to_owned(),
            "lavfi".to_owned(),
            "-i".to_owned(),
            "testsrc=size=32x32:rate=10".to_owned(),
            "-t".to_owned(),
            "2".to_owned(),
            "-f".to_owned(),
            "null".to_owned(),
            "NUL".to_owned(),
        ];
        let (sender, receiver) = mpsc::channel();
        let worker = thread::spawn(move || run_ffmpeg_progress(&command, Some(2.0), &sender));

        let mut saw_intermediate_progress = false;
        while let Ok(event) = receiver.recv() {
            if let UiEvent::Progress(Some(progress)) = event {
                if progress > 0.0 && progress < 1.0 {
                    saw_intermediate_progress = true;
                }
            }
        }
        worker.join().expect("FFmpeg worker panicked").unwrap();
        assert!(
            saw_intermediate_progress,
            "No intermediate progress received"
        );
    }
}
