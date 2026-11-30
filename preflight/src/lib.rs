use serde_json::Value;
use std::env;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// Spawns a helper process without flashing a console window on Windows.
pub fn hidden_command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    #[allow(unused_mut)]
    let mut command = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

pub const TARGET_VIDEO_RATE: &str = "60000/1001";
pub const TARGET_VIDEO_BITRATE: u64 = 18_000_000;
pub const MIN_VIDEO_BITRATE: u64 = 16_000_000;
pub const MAX_VIDEO_BITRATE: u64 = 22_000_000;
pub const SAFE_DISC_FILE_SIZE_BYTES: u64 = 22_000_000_000;
pub const MAX_DISC_FILE_SIZE_BYTES: u64 = 25_000_000_000;
pub const PREVIEW_WIDTH: u32 = 640;
pub const PREVIEW_HEIGHT: u32 = 360;
pub const PREVIEW_FRAME_RATE: u32 = 10;
pub const PREVIEW_FRAME_BYTES: usize = PREVIEW_WIDTH as usize * PREVIEW_HEIGHT as usize * 3;

const HARDWARE_VIDEO_ENCODERS: [(&str, &str); 3] = [
    ("h264_nvenc", "p4"),
    ("h264_qsv", "medium"),
    ("h264_amf", "balanced"),
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Status {
    Pass,
    Review,
    Fail,
}

impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Review => "REVIEW",
            Self::Fail => "FAIL",
        }
    }

    pub fn sort_order(self) -> u8 {
        match self {
            Self::Fail => 0,
            Self::Review => 1,
            Self::Pass => 2,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Check {
    pub status: Status,
    pub title: String,
    pub detail: String,
}

impl Check {
    fn new(status: Status, title: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            status,
            title: title.into(),
            detail: detail.into(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct TranscodeSettings {
    pub video_bitrate: u64,
    pub denoising: String,
    pub reduce_heavy_grain: bool,
    pub heavy_grain_passes: u8,
    pub color_intensity: String,
    pub sharpening: String,
}

impl Default for TranscodeSettings {
    fn default() -> Self {
        Self {
            video_bitrate: TARGET_VIDEO_BITRATE,
            denoising: "medium".to_owned(),
            reduce_heavy_grain: false,
            heavy_grain_passes: 1,
            color_intensity: "off".to_owned(),
            sharpening: "off".to_owned(),
        }
    }
}

fn value_text<'a>(value: &'a Value) -> Option<&'a str> {
    value.as_str()
}

fn number(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_str().and_then(|text| text.parse::<i64>().ok()))
}

fn field_text<'a>(value: &'a Value, field: &str) -> Option<&'a str> {
    value.get(field).and_then(value_text)
}

pub fn parse_rate(value: Option<&str>) -> Option<f64> {
    let value = value?;
    if value.is_empty() || value == "0/0" || value == "N/A" {
        return None;
    }
    let (numerator, denominator) = value.split_once('/')?;
    let numerator = numerator.parse::<f64>().ok()?;
    let denominator = denominator.parse::<f64>().ok()?;
    if denominator == 0.0 {
        return None;
    }
    let rate = numerator / denominator;
    rate.is_finite().then_some(rate)
}

fn check_video_codec(stream: &Value, label: &str) -> Vec<Check> {
    let codec = field_text(stream, "codec_name").unwrap_or("unknown");
    if !["h264", "mpeg2video", "vc1"].contains(&codec) {
        return vec![Check::new(
            Status::Fail,
            format!("{label} codec"),
            format!("{codec} is not a supported Blu-ray video codec."),
        )];
    }
    let mut checks = vec![Check::new(
        Status::Pass,
        format!("{label} codec"),
        format!("{codec} is in the supported Blu-ray video codec list."),
    )];
    let profile = field_text(stream, "profile");
    if codec == "h264" {
        match profile {
            None | Some("") => checks.push(Check::new(
                Status::Review,
                format!("{label} profile"),
                "AVC profile information is missing.",
            )),
            Some(profile) if !profile.eq_ignore_ascii_case("high") => checks.push(Check::new(
                Status::Fail,
                format!("{label} profile"),
                format!("AVC profile is {profile}; High is required."),
            )),
            Some(_) => checks.push(Check::new(
                Status::Pass,
                format!("{label} profile"),
                "AVC High profile is supported.",
            )),
        }
        match stream.get("level").and_then(number) {
            None => checks.push(Check::new(
                Status::Review,
                format!("{label} level"),
                "AVC level information is missing.",
            )),
            Some(level) if level > 41 => checks.push(Check::new(
                Status::Fail,
                format!("{label} level"),
                format!("AVC level {:.1} exceeds 4.1.", level as f64 / 10.0),
            )),
            Some(level) => checks.push(Check::new(
                Status::Pass,
                format!("{label} level"),
                format!("AVC level {:.1} is within 4.1.", level as f64 / 10.0),
            )),
        }
    } else if codec == "mpeg2video" {
        match profile {
            None | Some("") => checks.push(Check::new(
                Status::Review,
                format!("{label} profile"),
                "MPEG-2 profile information is missing.",
            )),
            Some(profile) if !profile.to_ascii_lowercase().contains("main") => {
                checks.push(Check::new(
                    Status::Fail,
                    format!("{label} profile"),
                    format!("MPEG-2 profile is {profile}; Main is expected."),
                ))
            }
            Some(profile) => checks.push(Check::new(
                Status::Pass,
                format!("{label} profile"),
                format!("MPEG-2 {profile} profile is supported."),
            )),
        }
    } else {
        match profile {
            None | Some("") => checks.push(Check::new(
                Status::Review,
                format!("{label} profile"),
                "VC-1 profile information is missing.",
            )),
            Some(profile) if !profile.to_ascii_lowercase().contains("advanced") => {
                checks.push(Check::new(
                    Status::Fail,
                    format!("{label} profile"),
                    format!("VC-1 profile is {profile}; Advanced is expected."),
                ))
            }
            Some(profile) => checks.push(Check::new(
                Status::Pass,
                format!("{label} profile"),
                format!("VC-1 {profile} profile is supported."),
            )),
        }
    }
    checks
}

fn check_audio_stream(stream: &Value, label: &str) -> Vec<Check> {
    const AUDIO_CODECS: &[&str] = &[
        "ac3",
        "dts",
        "eac3",
        "truehd",
        "mlp",
        "pcm_bluray",
        "pcm_s16be",
        "pcm_s24be",
    ];
    let codec = field_text(stream, "codec_name").unwrap_or("unknown");
    if !AUDIO_CODECS.contains(&codec) {
        return vec![Check::new(
            Status::Fail,
            format!("{label} codec"),
            format!("{codec} is not in the checked Blu-ray audio codec list."),
        )];
    }
    let mut checks = vec![Check::new(
        Status::Pass,
        format!("{label} codec"),
        format!("{codec} is in the checked Blu-ray audio codec list."),
    )];

    let sample_rate = stream.get("sample_rate").and_then(number);
    let supported_rates: &[i64] = match codec {
        "ac3" | "eac3" => &[48_000],
        _ => &[48_000, 96_000, 192_000],
    };
    match sample_rate {
        None => checks.push(Check::new(
            Status::Review,
            format!("{label} sample rate"),
            "Audio sample-rate information is missing.",
        )),
        Some(rate) if !supported_rates.contains(&rate) => checks.push(Check::new(
            Status::Fail,
            format!("{label} sample rate"),
            format!("{rate} Hz is not supported for {codec}."),
        )),
        Some(rate) => checks.push(Check::new(
            Status::Pass,
            format!("{label} sample rate"),
            format!("{} kHz is supported for {codec}.", rate / 1000),
        )),
    }

    if codec.starts_with("pcm") {
        let bit_depth = stream
            .get("bits_per_raw_sample")
            .and_then(number)
            .filter(|depth| *depth != 0)
            .or_else(|| stream.get("bits_per_sample").and_then(number));
        match bit_depth {
            None => checks.push(Check::new(
                Status::Review,
                format!("{label} bit depth"),
                "LPCM bit-depth information is missing.",
            )),
            Some(depth) if depth != 16 && depth != 24 => checks.push(Check::new(
                Status::Fail,
                format!("{label} bit depth"),
                format!("{depth}-bit LPCM is outside the checked 16/24-bit formats."),
            )),
            Some(depth) => checks.push(Check::new(
                Status::Pass,
                format!("{label} bit depth"),
                format!("{depth}-bit LPCM is supported."),
            )),
        }
    }

    let channels = stream.get("channels").and_then(number);
    match channels {
        None => checks.push(Check::new(
            Status::Review,
            format!("{label} channels"),
            "Audio channel count is missing.",
        )),
        Some(count) if count < 1 || count > 8 => checks.push(Check::new(
            Status::Fail,
            format!("{label} channels"),
            format!("{count} channels is outside the checked 1–8 channel range."),
        )),
        Some(count) if codec == "ac3" && count > 6 => checks.push(Check::new(
            Status::Fail,
            format!("{label} channels"),
            format!("AC-3 supports up to 6 channels; found {count}."),
        )),
        Some(count) if codec.starts_with("pcm") && sample_rate == Some(192_000) && count > 2 => {
            checks.push(Check::new(
                Status::Fail,
                format!("{label} channels"),
                format!("192 kHz Blu-ray LPCM is limited to 2 channels; found {count}."),
            ))
        }
        Some(count) => checks.push(Check::new(
            Status::Pass,
            format!("{label} channels"),
            format!("{count} channel(s) is within the checked limit."),
        )),
    }
    checks
}

fn check_scan_type(stream: &Value, label: &str, size: (i64, i64), rate: f64) -> Check {
    let interlaced_rates: &[f64] = match size {
        (1920, 1080) | (1440, 1080) => &[25.0, 30_000.0 / 1001.0],
        (720, 480) | (704, 480) => &[30_000.0 / 1001.0],
        (720, 576) | (704, 576) => &[25.0],
        _ => &[],
    };
    let interlaced = interlaced_rates
        .iter()
        .any(|allowed| (rate - allowed).abs() < 0.02);
    let field_order = field_text(stream, "field_order");
    if field_order.is_none() || field_order == Some("unknown") || field_order == Some("") {
        return Check::new(
            Status::Review,
            format!("{label} scan type"),
            "Interlaced/progressive scan information is missing.",
        );
    }
    let field_order = field_order.unwrap_or_default();
    let valid = if interlaced {
        ["tt", "bb", "tb", "bt"].contains(&field_order)
    } else {
        field_order == "progressive"
    };
    if !valid {
        let expected = if interlaced {
            "interlaced"
        } else {
            "progressive"
        };
        return Check::new(
            Status::Fail,
            format!("{label} scan type"),
            format!("{field_order} does not match the checked {expected} mode."),
        );
    }
    let mode = if interlaced {
        "Interlaced"
    } else {
        "Progressive"
    };
    Check::new(
        Status::Pass,
        format!("{label} scan type"),
        format!("{mode} scan matches the checked frame mode."),
    )
}

pub fn inspect_streams(probe: &Value) -> Vec<Check> {
    const SUPPORTED_SIZES: &[(i64, i64)] = &[
        (1920, 1080),
        (1440, 1080),
        (1280, 720),
        (720, 480),
        (704, 480),
        (720, 576),
        (704, 576),
    ];
    let streams = probe
        .get("streams")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let videos: Vec<&Value> = streams
        .iter()
        .filter(|stream| field_text(stream, "codec_type") == Some("video"))
        .collect();
    let audios: Vec<&Value> = streams
        .iter()
        .filter(|stream| field_text(stream, "codec_type") == Some("audio"))
        .collect();
    let mut checks = Vec::new();
    if videos.is_empty() {
        checks.push(Check::new(
            Status::Fail,
            "Video stream",
            "No video stream was found.",
        ));
    }
    if audios.is_empty() {
        checks.push(Check::new(
            Status::Fail,
            "Audio stream",
            "No audio stream was found.",
        ));
    }

    for (index, stream) in videos.iter().enumerate() {
        let label = format!("Video {}", index + 1);
        checks.extend(check_video_codec(stream, &label));
        let width = stream.get("width").and_then(number);
        let height = stream.get("height").and_then(number);
        match (width, height) {
            (None, _) | (_, None) => checks.push(Check::new(
                Status::Review,
                format!("{label} resolution"),
                "Resolution information is missing.",
            )),
            (Some(width), Some(height)) if !SUPPORTED_SIZES.contains(&(width, height)) => checks
                .push(Check::new(
                    Status::Fail,
                    format!("{label} resolution"),
                    format!("{width}x{height} is not a supported Blu-ray frame size."),
                )),
            (Some(width), Some(height)) => checks.push(Check::new(
                Status::Pass,
                format!("{label} resolution"),
                format!("{width}x{height} is a supported frame size."),
            )),
        }

        let rate = parse_rate(field_text(stream, "avg_frame_rate"))
            .filter(|rate| *rate != 0.0)
            .or_else(|| parse_rate(field_text(stream, "r_frame_rate")));
        let allowed_rates: &[f64] = match (width, height) {
            (Some(1920), Some(1080)) | (Some(1440), Some(1080)) => {
                &[24_000.0 / 1001.0, 24.0, 25.0, 30_000.0 / 1001.0]
            }
            (Some(1280), Some(720)) => &[24_000.0 / 1001.0, 24.0, 50.0, 60_000.0 / 1001.0],
            (Some(720), Some(480)) | (Some(704), Some(480)) => {
                &[24_000.0 / 1001.0, 30_000.0 / 1001.0]
            }
            (Some(720), Some(576)) | (Some(704), Some(576)) => &[25.0],
            _ => &[],
        };
        match rate {
            None => checks.push(Check::new(
                Status::Review,
                format!("{label} frame rate"),
                "Frame-rate information is missing.",
            )),
            Some(rate)
                if !allowed_rates
                    .iter()
                    .any(|allowed| (rate - allowed).abs() < 0.02) =>
            {
                checks.push(Check::new(
                    Status::Fail,
                    format!("{label} frame rate"),
                    format!("{rate:.3} fps is outside the checked Blu-ray rates."),
                ))
            }
            Some(rate) => checks.push(Check::new(
                Status::Pass,
                format!("{label} frame rate"),
                format!("{rate:.3} fps matches the checked frame size."),
            )),
        }
        if let (Some(width), Some(height), Some(rate)) = (width, height, rate) {
            checks.push(check_scan_type(stream, &label, (width, height), rate));
        }

        match field_text(stream, "pix_fmt") {
            None | Some("") => checks.push(Check::new(
                Status::Review,
                format!("{label} pixel format"),
                "Pixel-format information is missing.",
            )),
            Some("yuv420p") => checks.push(Check::new(
                Status::Pass,
                format!("{label} pixel format"),
                "yuv420p is the checked 8-bit 4:2:0 format.",
            )),
            Some(format) => checks.push(Check::new(
                Status::Fail,
                format!("{label} pixel format"),
                format!("{format} is not the checked 8-bit 4:2:0 format."),
            )),
        }

        let bitrate = stream
            .get("bit_rate")
            .and_then(number)
            .or_else(|| {
                stream
                    .get("tags")
                    .and_then(|tags| tags.get("BPS"))
                    .and_then(number)
            })
            .or_else(|| {
                stream
                    .get("tags")
                    .and_then(|tags| tags.get("BPS-eng"))
                    .and_then(number)
            });
        match bitrate {
            None => checks.push(Check::new(
                Status::Review,
                format!("{label} bitrate"),
                "Video bitrate is unavailable; the bitrate limit cannot be checked.",
            )),
            Some(rate) if rate > 40_000_000 => checks.push(Check::new(
                Status::Fail,
                format!("{label} bitrate"),
                format!(
                    "{:.1} Mbps exceeds the 40 Mbps video limit.",
                    rate as f64 / 1_000_000.0
                ),
            )),
            Some(rate) => checks.push(Check::new(
                Status::Pass,
                format!("{label} bitrate"),
                format!(
                    "{:.1} Mbps is within the checked limit.",
                    rate as f64 / 1_000_000.0
                ),
            )),
        }
    }

    for (index, stream) in audios.iter().enumerate() {
        checks.extend(check_audio_stream(stream, &format!("Audio {}", index + 1)));
    }
    if checks.is_empty() {
        checks.push(Check::new(
            Status::Fail,
            "Media streams",
            "No audio or video streams were found.",
        ));
    }
    checks
}

fn denoising_filter(name: &str) -> Option<&'static str> {
    match name {
        "extralight" => Some("1.0:1.0:2.0:2.0"),
        "light" => Some("1.5:1.5:3.0:3.0"),
        "medium" => Some("2.0:2.0:4.0:4.0"),
        "heavy" => Some("3.0:3.0:6.0:6.0"),
        "very heavy" => Some("4.0:4.0:8.0:8.0"),
        _ => None,
    }
}

fn color_filter(name: &str) -> Option<Option<&'static str>> {
    match name {
        "off" => Some(None),
        "light" => Some(Some("1.1")),
        "medium" => Some(Some("1.2")),
        "strong" => Some(Some("1.3")),
        _ => None,
    }
}

fn sharpening_filter(name: &str) -> Option<Option<&'static str>> {
    match name {
        "off" => Some(None),
        "light" => Some(Some("0.4")),
        "medium" => Some(Some("0.8")),
        "high" => Some(Some("1.2")),
        _ => None,
    }
}

pub fn create_transcode_command(
    ffmpeg: &Path,
    input: &Path,
    output: &Path,
    probe: &Value,
    settings: &TranscodeSettings,
) -> Result<Vec<String>, String> {
    if !(MIN_VIDEO_BITRATE..=MAX_VIDEO_BITRATE).contains(&settings.video_bitrate) {
        return Err("Video bitrate must be between 16 and 22 Mbps.".to_owned());
    }
    let denoising = denoising_filter(&settings.denoising)
        .ok_or_else(|| "Choose a supported denoising amount.".to_owned())?;
    let denoising = if settings.reduce_heavy_grain {
        if !(1..=3).contains(&settings.heavy_grain_passes) {
            return Err("Choose between 1 and 3 heavy grain reduction passes.".to_owned());
        }
        "hqdn3d=6.0:6.0:12.0:12.0,".repeat(usize::from(settings.heavy_grain_passes))
    } else {
        format!("hqdn3d={denoising},")
    };
    let saturation = color_filter(&settings.color_intensity)
        .ok_or_else(|| "Choose a supported color intensity.".to_owned())?;
    let sharpness = sharpening_filter(&settings.sharpening)
        .ok_or_else(|| "Choose a supported sharpening amount.".to_owned())?;
    let color = saturation
        .map(|value| format!("eq=saturation={value},"))
        .unwrap_or_default();
    let sharpen = sharpness
        .map(|value| format!("unsharp=5:5:{value}:5:5:0,"))
        .unwrap_or_default();
    let max_video_bitrate = if settings.video_bitrate == TARGET_VIDEO_BITRATE {
        38_000_000
    } else {
        38_000_000.min(settings.video_bitrate)
    };
    let video_filter = format!(
        "bwdif=mode=send_field:parity=auto:deint=interlaced,\
         {denoising}{color}fps={TARGET_VIDEO_RATE},\
         scale=w='max(2,trunc(min(1280,720*dar)/2)*2)':\
         h='max(2,trunc(min(720,1280/dar)/2)*2)',\
         setsar=1,{sharpen}pad=1280:720:(ow-iw)/2:(oh-ih)/2"
    )
    .split_whitespace()
    .collect::<Vec<_>>()
    .join("");
    let mut command = vec![
        ffmpeg.to_string_lossy().into_owned(),
        "-hide_banner".to_owned(),
        "-nostdin".to_owned(),
        "-v".to_owned(),
        "error".to_owned(),
        "-n".to_owned(),
        "-i".to_owned(),
        input.to_string_lossy().into_owned(),
    ];
    command.extend([
        "-map".to_owned(),
        "0:v:0".to_owned(),
        "-map".to_owned(),
        "0:a?".to_owned(),
        "-map_metadata".to_owned(),
        "0".to_owned(),
        "-vf".to_owned(),
        video_filter,
        "-c:v".to_owned(),
        "libx264".to_owned(),
        "-preset".to_owned(),
        "medium".to_owned(),
        "-profile:v".to_owned(),
        "high".to_owned(),
        "-level:v".to_owned(),
        "4.1".to_owned(),
        "-pix_fmt".to_owned(),
        "yuv420p".to_owned(),
        "-b:v".to_owned(),
        format!("{}k", settings.video_bitrate / 1000),
        "-maxrate".to_owned(),
        format!("{}k", max_video_bitrate / 1000),
        "-bufsize".to_owned(),
        format!("{}k", settings.video_bitrate / 1000),
        "-metadata:s:v:0".to_owned(),
        format!("BPS={}", settings.video_bitrate),
        "-c:a".to_owned(),
        "ac3".to_owned(),
        "-b:a".to_owned(),
        "256k".to_owned(),
        "-ar".to_owned(),
        "48000".to_owned(),
    ]);
    let audio_streams = probe
        .get("streams")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|stream| field_text(stream, "codec_type") == Some("audio"));
    for (audio_index, stream) in audio_streams.enumerate() {
        match stream.get("channels").and_then(number) {
            None => command.extend([format!("-ac:a:{audio_index}"), "2".to_owned()]),
            Some(channels) if channels > 6 => {
                command.extend([format!("-ac:a:{audio_index}"), "6".to_owned()])
            }
            _ => {}
        }
    }
    command.extend([
        "-sn".to_owned(),
        "-dn".to_owned(),
        "-f".to_owned(),
        "matroska".to_owned(),
        output.to_string_lossy().into_owned(),
    ]);
    Ok(command)
}

pub fn find_hardware_video_encoder(ffmpeg: &Path, bitrate: u64) -> Option<&'static str> {
    let maxrate = if bitrate == TARGET_VIDEO_BITRATE {
        38_000_000
    } else {
        38_000_000.min(bitrate)
    };
    for (encoder, preset) in HARDWARE_VIDEO_ENCODERS {
        let mut command = hidden_command(ffmpeg);
        command.args([
            "-hide_banner",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=black:s=1280x720:r=1",
            "-frames:v",
            "1",
            "-an",
            "-c:v",
            encoder,
            "-preset",
            preset,
            "-profile:v",
            "high",
            "-level:v",
            "4.1",
            "-pix_fmt",
            "yuv420p",
            "-b:v",
            &format!("{}k", bitrate / 1000),
            "-maxrate",
            &format!("{}k", maxrate / 1000),
            "-bufsize",
            &format!("{}k", bitrate / 1000),
            "-f",
            "null",
            "-",
        ]);
        if output_with_timeout(&mut command, Duration::from_secs(5))
            .is_ok_and(|result| result.status.success())
        {
            return Some(encoder);
        }
    }
    None
}

pub fn configure_video_encoder(command: &[String], encoder: &str) -> Result<Vec<String>, String> {
    let preset = HARDWARE_VIDEO_ENCODERS
        .iter()
        .find_map(|(candidate, preset)| (*candidate == encoder).then_some(*preset))
        .or_else(|| (encoder == "libx264").then_some("medium"))
        .ok_or_else(|| format!("Unsupported video encoder: {encoder}"))?;
    let mut configured = command.to_vec();
    let codec_index = configured
        .iter()
        .position(|argument| argument == "-c:v")
        .ok_or_else(|| "Transcode command has no video codec option.".to_owned())?;
    let preset_index = configured
        .iter()
        .position(|argument| argument == "-preset")
        .ok_or_else(|| "Transcode command has no preset option.".to_owned())?;
    configured[codec_index + 1] = encoder.to_owned();
    configured[preset_index + 1] = preset.to_owned();
    Ok(configured)
}

pub fn get_media_duration_seconds(probe: &Value) -> Result<f64, String> {
    let format_duration = probe
        .get("format")
        .and_then(|format| format.get("duration"));
    let mut values = vec![format_duration];
    if let Some(streams) = probe.get("streams").and_then(Value::as_array) {
        values.extend(
            streams
                .iter()
                .filter(|stream| field_text(stream, "codec_type") == Some("video"))
                .map(|stream| stream.get("duration")),
        );
    }
    for value in values.into_iter().flatten() {
        let parsed = value
            .as_f64()
            .or_else(|| value.as_str().and_then(|text| text.parse::<f64>().ok()));
        if let Some(duration) = parsed.filter(|duration| duration.is_finite() && *duration > 0.0) {
            return Ok(duration);
        }
    }
    Err("The video's duration is unavailable; it cannot be split safely.".to_owned())
}

pub fn create_split_copy_command(
    ffmpeg: &Path,
    input: &Path,
    output_paths: &[PathBuf],
    probe: &Value,
    split_times: &[f64],
) -> Result<Vec<String>, String> {
    let duration = get_media_duration_seconds(probe)?;
    let mut boundaries = vec![0.0];
    boundaries.extend_from_slice(split_times);
    boundaries.push(duration);
    if output_paths.len() != split_times.len() + 1
        || split_times.is_empty()
        || split_times.iter().any(|time| !time.is_finite())
        || boundaries.windows(2).any(|pair| pair[0] >= pair[1])
    {
        return Err(
            "Split points must be ordered inside the video and match the part count.".to_owned(),
        );
    }
    let first_name = output_paths
        .first()
        .and_then(|path| path.file_name())
        .map(|name| name.to_string_lossy())
        .ok_or_else(|| "Split output paths are missing.".to_owned())?;
    let suffix = "_part1.mkv";
    let base = first_name
        .strip_suffix(suffix)
        .ok_or_else(|| "Split output names must start with a _part1.mkv file.".to_owned())?;
    let pattern = output_paths[0].with_file_name(format!("{base}_part%d.mkv"));
    let times = split_times
        .iter()
        .map(|time| format!("{time:.6}"))
        .collect::<Vec<_>>()
        .join(",");
    Ok(vec![
        ffmpeg.to_string_lossy().into_owned(),
        "-hide_banner".to_owned(),
        "-nostdin".to_owned(),
        "-v".to_owned(),
        "error".to_owned(),
        "-n".to_owned(),
        "-i".to_owned(),
        input.to_string_lossy().into_owned(),
        "-map".to_owned(),
        "0:v:0".to_owned(),
        "-map".to_owned(),
        "0:a?".to_owned(),
        "-c".to_owned(),
        "copy".to_owned(),
        "-map_metadata".to_owned(),
        "0".to_owned(),
        "-f".to_owned(),
        "segment".to_owned(),
        "-segment_format".to_owned(),
        "matroska".to_owned(),
        "-segment_times".to_owned(),
        times,
        "-segment_start_number".to_owned(),
        "1".to_owned(),
        "-reset_timestamps".to_owned(),
        "1".to_owned(),
        pattern.to_string_lossy().into_owned(),
    ])
}

pub fn format_timestamp(seconds: f64) -> String {
    let milliseconds = (seconds * 1000.0).round().max(0.0) as u64;
    let hours = milliseconds / 3_600_000;
    let minutes = (milliseconds % 3_600_000) / 60_000;
    let whole_seconds = (milliseconds % 60_000) / 1000;
    let remainder = milliseconds % 1000;
    format!("{hours:02}:{minutes:02}:{whole_seconds:02}.{remainder:03}")
}

pub fn estimate_part_sizes(
    input_path: &Path,
    probe: &Value,
    duration: f64,
    split_times: &[f64],
) -> Option<Vec<u64>> {
    let source_size = probe
        .get("format")
        .and_then(|format| format.get("size"))
        .and_then(number)
        .and_then(|size| u64::try_from(size).ok())
        .or_else(|| fs::metadata(input_path).ok().map(|metadata| metadata.len()))?;
    let mut boundaries = vec![0.0];
    boundaries.extend_from_slice(split_times);
    boundaries.push(duration);
    if source_size == 0
        || !duration.is_finite()
        || duration <= 0.0
        || split_times.is_empty()
        || split_times.iter().any(|time| !time.is_finite())
        || boundaries.windows(2).any(|pair| pair[0] >= pair[1])
    {
        return None;
    }
    let mut previous_total = 0u64;
    let mut sizes = Vec::with_capacity(split_times.len() + 1);
    for boundary in boundaries.into_iter().skip(1) {
        let cumulative = (source_size as f64 * boundary / duration).round() as u64;
        sizes.push(cumulative.saturating_sub(previous_total));
        previous_total = cumulative;
    }
    Some(sizes)
}

pub fn equal_split_times(duration: f64, part_count: usize) -> Result<Vec<f64>, String> {
    if !duration.is_finite() || duration <= 0.0 || part_count < 2 {
        return Err("A positive duration and at least two parts are required.".to_owned());
    }
    Ok((1..part_count)
        .map(|part| duration * part as f64 / part_count as f64)
        .collect())
}

pub fn disc_size_warning(part_number: usize, size_bytes: u64) -> Option<String> {
    let size_gb = size_bytes as f64 / 1_000_000_000.0;
    if size_bytes > MAX_DISC_FILE_SIZE_BYTES {
        Some(format!(
            "Part {part_number}: {size_gb:.1} GB exceeds the nominal 25 GB disc capacity."
        ))
    } else if size_bytes > SAFE_DISC_FILE_SIZE_BYTES {
        Some(format!(
            "Part {part_number}: {size_gb:.1} GB is above the 22 GB safety target; Blu-ray authoring overhead may make it too large."
        ))
    } else {
        None
    }
}

pub fn source_frame_interval(probe: &Value) -> f64 {
    probe
        .get("streams")
        .and_then(Value::as_array)
        .and_then(|streams| {
            streams
                .iter()
                .find(|stream| field_text(stream, "codec_type") == Some("video"))
        })
        .and_then(|stream| {
            ["avg_frame_rate", "r_frame_rate"]
                .into_iter()
                .filter_map(|key| parse_rate(field_text(stream, key)))
                .find(|rate| rate.is_finite() && *rate > 0.0)
        })
        .map(|rate| 1.0 / rate)
        .unwrap_or(1.0 / 30.0)
}

pub fn step_split_position(
    position: f64,
    frame_interval: f64,
    direction: i32,
    minimum: f64,
    maximum: f64,
) -> f64 {
    let frame_number = (position / frame_interval).round() + direction as f64;
    (frame_number * frame_interval).clamp(minimum, maximum)
}

pub fn split_point_bounds(
    split_points: &[f64],
    cut_index: usize,
    frame_interval: f64,
    minimum: f64,
    maximum: f64,
) -> Result<(f64, f64), String> {
    if split_points.len() != 2
        || cut_index > 1
        || !frame_interval.is_finite()
        || frame_interval <= 0.0
        || !minimum.is_finite()
        || !maximum.is_finite()
        || minimum > maximum
    {
        return Err("Two cut points and valid frame and video bounds are required.".to_owned());
    }
    let (lower, upper) = if cut_index == 0 {
        (minimum, maximum.min(split_points[1] - frame_interval))
    } else {
        (minimum.max(split_points[0] + frame_interval), maximum)
    };
    if lower > upper {
        return Err("The cut points must be at least one source frame apart.".to_owned());
    }
    Ok((lower, upper))
}

pub fn unique_output_path(input_path: &Path) -> PathBuf {
    let parent = input_path.parent().unwrap_or_else(|| Path::new("."));
    let base = input_path.file_stem().unwrap_or_default().to_string_lossy();
    let mut candidate = parent.join(format!("{base}_bluray_ready.mkv"));
    let mut suffix = 2;
    while candidate.exists() {
        candidate = parent.join(format!("{base}_bluray_ready_{suffix}.mkv"));
        suffix += 1;
    }
    candidate
}

pub fn unique_split_output_paths(
    input_path: &Path,
    part_count: usize,
) -> Result<Vec<PathBuf>, String> {
    if part_count < 2 {
        return Err("At least two split output files are required.".to_owned());
    }
    let parent = input_path.parent().unwrap_or_else(|| Path::new("."));
    let stem = input_path.file_stem().unwrap_or_default().to_string_lossy();
    let mut suffix = 1;
    loop {
        let base = if suffix == 1 {
            format!("{stem}_bluray")
        } else {
            format!("{stem}_bluray_{suffix}")
        };
        let paths: Vec<PathBuf> = (1..=part_count)
            .map(|part| parent.join(format!("{base}_part{part}.mkv")))
            .collect();
        if paths.iter().all(|path| !path.exists()) {
            return Ok(paths);
        }
        suffix += 1;
    }
}

pub fn find_program(name: &str) -> Option<PathBuf> {
    let path_name = if cfg!(windows) && !name.to_ascii_lowercase().ends_with(".exe") {
        format!("{name}.exe")
    } else {
        name.to_owned()
    };
    env::split_paths(&env::var_os("PATH")?).find_map(|directory| {
        let candidate = directory.join(&path_name);
        candidate.is_file().then_some(candidate)
    })
}

pub fn probe_file(ffprobe: &Path, media_path: &Path) -> Result<Value, String> {
    let mut command = hidden_command(ffprobe);
    command
        .args([
            "-v",
            "error",
            "-show_streams",
            "-show_format",
            "-of",
            "json",
        ])
        .arg(media_path);
    let result = output_with_timeout(&mut command, Duration::from_secs(120))?;
    if !result.status.success() {
        let details = String::from_utf8_lossy(&result.stderr).trim().to_owned();
        return Err(if details.is_empty() {
            "ffprobe could not read this file.".to_owned()
        } else {
            details
        });
    }
    serde_json::from_slice(&result.stdout).map_err(|_| "ffprobe returned invalid JSON.".to_owned())
}

pub fn extract_preview_frame(
    ffmpeg: &Path,
    input_path: &Path,
    position: f64,
) -> Result<Vec<u8>, String> {
    let mut command = hidden_command(ffmpeg);
    command
        .args(["-hide_banner", "-nostdin", "-v", "error", "-ss"])
        .arg(format!("{position:.6}"))
        .args(["-i"])
        .arg(input_path)
        .args([
            "-frames:v",
            "1",
            "-vf",
            "scale=640:360:force_original_aspect_ratio=decrease",
            "-f",
            "image2pipe",
            "-vcodec",
            "ppm",
            "pipe:1",
        ]);
    let result = output_with_timeout(&mut command, Duration::from_secs(30))?;
    if !result.status.success() || result.stdout.is_empty() {
        let details = String::from_utf8_lossy(&result.stderr).trim().to_owned();
        return Err(if details.is_empty() {
            "ffmpeg could not create a preview frame.".to_owned()
        } else {
            details
        });
    }
    Ok(result.stdout)
}

fn output_with_timeout(command: &mut Command, timeout: Duration) -> Result<Output, String> {
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| error.to_string())?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| "Could not read process output.".to_owned())?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| "Could not read process errors.".to_owned())?;
    let stdout_reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        stdout.read_to_end(&mut bytes).map(|_| bytes)
    });
    let stderr_reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        stderr.read_to_end(&mut bytes).map(|_| bytes)
    });
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if start.elapsed() < timeout => {
                thread::sleep(Duration::from_millis(25));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_reader.join();
                let _ = stderr_reader.join();
                return Err(format!(
                    "Process timed out after {} seconds.",
                    timeout.as_secs()
                ));
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_reader.join();
                let _ = stderr_reader.join();
                return Err(error.to_string());
            }
        }
    };
    let stdout = stdout_reader
        .join()
        .map_err(|_| "Could not collect process output.".to_owned())?
        .map_err(|error| error.to_string())?;
    let stderr = stderr_reader
        .join()
        .map_err(|_| "Could not collect process errors.".to_owned())?
        .map_err(|error| error.to_string())?;
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::process::Command;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new() -> Self {
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = env::temp_dir().join(format!(
                "blu-ray-preflight-test-{}-{unique}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn parses_fractional_and_invalid_rates() {
        assert!((parse_rate(Some("24000/1001")).unwrap() - 23.976).abs() < 0.01);
        assert_eq!(parse_rate(Some("0/0")), None);
        assert_eq!(parse_rate(Some("bad")), None);
    }

    #[test]
    fn supported_avc_and_ac3_pass_all_checks() {
        let probe = json!({"streams":[
            {"codec_type":"video","codec_name":"h264","profile":"High","level":41,
             "width":1920,"height":1080,"avg_frame_rate":"24000/1001",
             "field_order":"progressive","pix_fmt":"yuv420p","bit_rate":"20000000"},
            {"codec_type":"audio","codec_name":"ac3","sample_rate":"48000","channels":6}
        ]});
        let checks = inspect_streams(&probe);
        assert!(!checks.is_empty());
        assert!(checks.iter().all(|check| check.status == Status::Pass));
    }

    #[test]
    fn missing_video_bitrate_is_review_and_unsupported_codec_fails() {
        let probe = json!({"streams":[
            {"codec_type":"video","codec_name":"hevc","width":1920,"height":1080,
             "avg_frame_rate":"24/1","field_order":"progressive","pix_fmt":"yuv420p"}
        ]});
        let checks = inspect_streams(&probe);
        assert!(checks.iter().any(|check| check.status == Status::Fail));
        assert!(checks
            .iter()
            .any(|check| check.title == "Video 1 bitrate" && check.status == Status::Review));
    }

    #[test]
    fn pcm_192khz_channel_limit_is_checked() {
        let checks = check_audio_stream(
            &json!({"codec_name":"pcm_s24be","sample_rate":"192000","channels":6,"bits_per_sample":24}),
            "Audio 1",
        );
        assert!(checks
            .iter()
            .any(|check| check.title == "Audio 1 channels" && check.status == Status::Fail));
    }

    #[test]
    fn transcode_command_preserves_filters_bitrate_and_audio_downmix() {
        let command = create_transcode_command(
            Path::new("ffmpeg.exe"),
            Path::new("source.mp4"),
            Path::new("output.mkv"),
            &json!({"streams":[{"codec_type":"audio","channels":8}]}),
            &TranscodeSettings {
                video_bitrate: 16_000_000,
                color_intensity: "strong".to_owned(),
                sharpening: "high".to_owned(),
                ..TranscodeSettings::default()
            },
        )
        .unwrap();
        let filter = &command[command.iter().position(|arg| arg == "-vf").unwrap() + 1];
        assert!(filter.contains("hqdn3d=2.0:2.0:4.0:4.0"));
        assert!(filter.contains("eq=saturation=1.3"));
        assert!(filter.contains("unsharp=5:5:1.2"));
        assert_eq!(
            command[command.iter().position(|arg| arg == "-c:v").unwrap() + 1],
            "libx264"
        );
        assert_eq!(
            command[command.iter().position(|arg| arg == "-b:v").unwrap() + 1],
            "16000k"
        );
        assert_eq!(
            command[command.iter().position(|arg| arg == "-ac:a:0").unwrap() + 1],
            "6"
        );
    }

    #[test]
    fn heavy_grain_reduction_overrides_selected_denoising_only_when_enabled() {
        let mut settings = TranscodeSettings {
            denoising: "very heavy".to_owned(),
            ..TranscodeSettings::default()
        };
        let filter_for = |settings: &TranscodeSettings| {
            let command = create_transcode_command(
                Path::new("ffmpeg.exe"),
                Path::new("source.mp4"),
                Path::new("output.mkv"),
                &json!({"streams": []}),
                settings,
            )
            .unwrap();
            command[command.iter().position(|arg| arg == "-vf").unwrap() + 1].clone()
        };
        assert!(filter_for(&settings).contains("hqdn3d=4.0:4.0:8.0:8.0"));
        settings.reduce_heavy_grain = true;
        for passes in 1..=3 {
            settings.heavy_grain_passes = passes;
            let filter = filter_for(&settings);
            assert_eq!(
                filter.matches("hqdn3d=6.0:6.0:12.0:12.0").count(),
                usize::from(passes)
            );
            assert_eq!(filter.matches("hqdn3d=").count(), usize::from(passes));
        }
        settings.reduce_heavy_grain = false;
        let filter = filter_for(&settings);
        assert!(filter.contains("hqdn3d=4.0:4.0:8.0:8.0"));
        assert_eq!(filter.matches("hqdn3d=").count(), 1);
    }

    #[test]
    fn heavy_grain_reduction_rejects_invalid_pass_counts() {
        for passes in [0, 4] {
            let settings = TranscodeSettings {
                reduce_heavy_grain: true,
                heavy_grain_passes: passes,
                ..TranscodeSettings::default()
            };
            assert!(create_transcode_command(
                Path::new("ffmpeg.exe"),
                Path::new("source.mp4"),
                Path::new("output.mkv"),
                &json!({"streams": []}),
                &settings,
            )
            .is_err());
        }
    }

    #[test]
    fn ffmpeg_heavy_grain_reduction_reduces_noise() {
        let Some(ffmpeg) = find_program("ffmpeg") else {
            eprintln!("Skipping FFmpeg integration test: ffmpeg is not on PATH.");
            return;
        };
        let directory = TestDirectory::new();
        let input = directory.path().join("noisy.mkv");
        let generated = Command::new(&ffmpeg)
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=gray:s=320x180:r=25:d=0.4,noise=alls=25:allf=t+u",
                "-c:v",
                "ffv1",
            ])
            .arg(&input)
            .status()
            .unwrap();
        assert!(generated.success(), "failed to generate noisy source");

        let mut variances = Vec::new();
        for passes in 0..=3 {
            let output = directory.path().join(format!("grain-{passes}.mkv"));
            let settings = TranscodeSettings {
                denoising: "very heavy".to_owned(),
                reduce_heavy_grain: passes > 0,
                heavy_grain_passes: passes.max(1),
                ..TranscodeSettings::default()
            };
            let command = create_transcode_command(
                &ffmpeg,
                &input,
                &output,
                &json!({"streams": []}),
                &settings,
            )
            .unwrap();
            assert!(
                Command::new(&command[0])
                    .args(&command[1..])
                    .status()
                    .unwrap()
                    .success(),
                "failed to transcode with {passes} heavy grain reduction passes"
            );
            let frame = Command::new(&ffmpeg)
                .args(["-v", "error", "-ss", "0.2", "-i"])
                .arg(&output)
                .args(["-frames:v", "1", "-pix_fmt", "gray", "-f", "rawvideo", "-"])
                .output()
                .unwrap();
            assert!(frame.status.success(), "failed to read output frame");
            assert_eq!(frame.stdout.len(), 1280 * 720);
            let mean =
                frame.stdout.iter().map(|&v| f64::from(v)).sum::<f64>() / frame.stdout.len() as f64;
            let variance = frame
                .stdout
                .iter()
                .map(|&v| (f64::from(v) - mean).powi(2))
                .sum::<f64>()
                / frame.stdout.len() as f64;
            variances.push(variance);
        }
        assert!(
            variances[1] < variances[0] * 0.9,
            "expected less noise with heavy grain reduction, got {variances:?}"
        );
        for passes in 2..=3 {
            assert!(
                variances[passes] < variances[passes - 1] * 0.98,
                "expected less noise with {passes} passes, got {variances:?}"
            );
        }
    }

    #[test]
    fn split_command_copies_streams_and_estimates_part_sizes() {
        let paths = vec![
            PathBuf::from("source_bluray_part1.mkv"),
            PathBuf::from("source_bluray_part2.mkv"),
        ];
        let probe = json!({"format":{"duration":"14400","size":"58000000000"},"streams":[]});
        let command = create_split_copy_command(
            Path::new("ffmpeg.exe"),
            Path::new("source.mkv"),
            &paths,
            &probe,
            &[3600.0],
        )
        .unwrap();
        assert_eq!(
            command[command.iter().position(|arg| arg == "-c").unwrap() + 1],
            "copy"
        );
        assert_eq!(
            command[command
                .iter()
                .position(|arg| arg == "-segment_times")
                .unwrap()
                + 1],
            "3600.000000"
        );
        assert_eq!(
            estimate_part_sizes(Path::new("missing"), &probe, 14400.0, &[3600.0]).unwrap(),
            vec![14_500_000_000, 43_500_000_000]
        );
        assert!(disc_size_warning(2, 43_500_000_000).is_some());
    }

    #[test]
    fn three_part_bounds_keep_cuts_separated_by_a_frame() {
        let frame = 1.0 / 25.0;
        let points = [40.0, 80.0];
        assert!(
            (split_point_bounds(&points, 0, frame, frame, 99.0)
                .unwrap()
                .1
                - (80.0 - frame))
                .abs()
                < 0.001
        );
        assert!(split_point_bounds(&[0.05, 0.07], 0, frame, frame, 99.0).is_err());
        assert!((step_split_position(10.0, frame, 1, frame, 99.0) - 10.04).abs() < 0.001);
    }

    #[test]
    fn output_names_are_generated_from_source_stem() {
        assert_eq!(
            unique_output_path(Path::new("clip.mp4")),
            PathBuf::from("clip_bluray_ready.mkv")
        );
        assert_eq!(
            unique_split_output_paths(Path::new("clip.mp4"), 3).unwrap(),
            vec![
                PathBuf::from("clip_bluray_part1.mkv"),
                PathBuf::from("clip_bluray_part2.mkv"),
                PathBuf::from("clip_bluray_part3.mkv")
            ]
        );
    }

    #[test]
    fn ffmpeg_transcode_preserves_display_aspect_ratio() {
        let Some(ffmpeg) = find_program("ffmpeg") else {
            eprintln!("Skipping FFmpeg integration test: ffmpeg is not on PATH.");
            return;
        };
        let directory = TestDirectory::new();
        let cases = [
            ("widescreen", "320x180", "1/1", (1280, 720)),
            ("standard", "320x240", "1/1", (960, 720)),
            ("anamorphic", "720x480", "32/27", (1280, 720)),
            ("wide", "480x240", "1/1", (1280, 640)),
            ("portrait", "180x320", "1/1", (404, 720)),
        ];
        for (name, dimensions, sar, expected) in cases {
            let input = directory.path().join(format!("{name}.mkv"));
            let generated = Command::new(&ffmpeg)
                .args([
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    &format!("color=white:s={dimensions}:r=25:d=0.04,setsar={sar}"),
                    "-c:v",
                    "ffv1",
                ])
                .arg(&input)
                .status()
                .unwrap();
            assert!(generated.success(), "failed to generate {name} source");
            for intensity in ["off", "medium"] {
                let output = directory.path().join(format!("{name}-{intensity}.mkv"));
                let settings = TranscodeSettings {
                    color_intensity: intensity.to_owned(),
                    ..TranscodeSettings::default()
                };
                let command = create_transcode_command(
                    &ffmpeg,
                    &input,
                    &output,
                    &json!({"streams": []}),
                    &settings,
                )
                .unwrap();
                let transcoded = Command::new(&command[0])
                    .args(&command[1..])
                    .status()
                    .unwrap();
                assert!(
                    transcoded.success(),
                    "failed to transcode {name} ({intensity})"
                );
                let frame = Command::new(&ffmpeg)
                    .args(["-v", "error", "-i"])
                    .arg(&output)
                    .args(["-frames:v", "1", "-pix_fmt", "gray", "-f", "rawvideo", "-"])
                    .output()
                    .unwrap();
                assert!(frame.status.success(), "failed to read {name} output frame");
                assert_eq!(frame.stdout.len(), 1280 * 720);
                let row = &frame.stdout[360 * 1280..361 * 1280];
                let column = (640..frame.stdout.len())
                    .step_by(1280)
                    .filter(|index| frame.stdout[*index] > 200)
                    .count();
                let row = row.iter().filter(|pixel| **pixel > 200).count();
                assert_eq!((row, column), expected, "{name} ({intensity})");
            }
        }
    }

    #[test]
    fn detected_gpu_encoder_creates_a_blu_ray_profile_copy() {
        let (Some(ffmpeg), Some(ffprobe)) = (find_program("ffmpeg"), find_program("ffprobe"))
        else {
            eprintln!("Skipping GPU integration test: FFmpeg tools are not on PATH.");
            return;
        };
        let directory = TestDirectory::new();
        let input = directory.path().join("gpu-source.mkv");
        let output = directory.path().join("gpu-output.mkv");
        let generated = Command::new(&ffmpeg)
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x240:rate=30000/1001",
                "-t",
                "1",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&input)
            .status()
            .unwrap();
        assert!(generated.success(), "failed to generate GPU test input");
        let Some(encoder) = find_hardware_video_encoder(&ffmpeg, 16_000_000) else {
            eprintln!("Skipping GPU integration test: no usable hardware encoder was found.");
            return;
        };
        let command = create_transcode_command(
            &ffmpeg,
            &input,
            &output,
            &json!({"streams": []}),
            &TranscodeSettings {
                video_bitrate: 16_000_000,
                ..TranscodeSettings::default()
            },
        )
        .unwrap();
        let command = configure_video_encoder(&command, encoder).unwrap();
        let encoded = Command::new(&command[0])
            .args(&command[1..])
            .status()
            .unwrap();
        assert!(encoded.success(), "hardware encoder {encoder} failed");
        let probe = probe_file(&ffprobe, &output).unwrap();
        let video = probe["streams"]
            .as_array()
            .unwrap()
            .iter()
            .find(|stream| stream["codec_type"] == "video")
            .unwrap();
        assert_eq!(video["codec_name"], "h264");
        assert_eq!(video["profile"], "High");
        assert_eq!(video["level"], 41);
        assert_eq!(video["width"], 1280);
        assert_eq!(video["height"], 720);
    }
}
