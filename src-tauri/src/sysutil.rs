use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::io::Read as _;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use tauri::{AppHandle, Manager};

use crate::ffmpeg::{self, MediaInfo};
use crate::sequence::{self, Canvas, ClipPiece, PlannedClip};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FfmpegStatus {
    pub available: bool,
    pub version: Option<String>,
}

#[tauri::command(async)]
pub fn ffmpeg_status(app: AppHandle) -> FfmpegStatus {
    // Every call is a real re-check, so a "missing" verdict cannot outlive its conditions.
    ffmpeg::forget_resolved_tools();

    match ffmpeg::resolve_tool_with_version("ffmpeg") {
        Some((_, text)) => FfmpegStatus {
            available: true,
            version: parse_version_line(&text),
        },
        None => {
            write_check_log(&app);
            FfmpegStatus {
                available: false,
                version: None,
            }
        }
    }
}

// --- The "why did it say missing?" log ---

const CHECK_LOG_NAME: &str = "ffmpeg-check.log";

/// The text of the last negative check, for a UI that wants to show it.
#[tauri::command(async)]
pub fn ffmpeg_check_log(app: AppHandle) -> Option<String> {
    std::fs::read_to_string(check_log_path(&app)?).ok()
}

fn check_log_path(app: &AppHandle) -> Option<PathBuf> {
    app.path()
        .app_config_dir()
        .ok()
        .map(|dir| dir.join(CHECK_LOG_NAME))
}

/// A snapshot of one failed check, not a history: the file is replaced every time.
fn write_check_log(app: &AppHandle) {
    let Some(path) = check_log_path(app) else {
        return;
    };
    if let Some(parent) = path.parent() {
        if std::fs::create_dir_all(parent).is_err() {
            return;
        }
    }
    let rows = probe_candidates("ffmpeg");
    let text = render_check_log(
        &utc_stamp(SystemTime::now()),
        &std::env::var("PATH").unwrap_or_else(|_| "(unset)".to_string()),
        &rows,
    );
    let _ = std::fs::write(path, text);
}

fn render_check_log(
    stamp: &str,
    path_value: &str,
    rows: &[(&'static str, PathBuf, String)],
) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "FlipperClipper ffmpeg check - {stamp}");
    let _ = writeln!(out, "verdict: ffmpeg could not be run");
    let _ = writeln!(out, "inherited PATH: {path_value}");
    let _ = writeln!(out, "tried, in order:");
    for (tier, candidate, outcome) in rows {
        let _ = writeln!(out, "  [{tier}] {} -> {outcome}", candidate.display());
    }
    out
}

/// A second implementation rather than a hook into the resolver, which reports nothing
/// but its final answer.
fn probe_candidates(name: &str) -> Vec<(&'static str, PathBuf, String)> {
    let file_name = format!("{}{}", name, std::env::consts::EXE_SUFFIX);
    let mut seen: HashSet<String> = HashSet::new();
    let mut rows: Vec<(&'static str, PathBuf, String)> = Vec::new();

    for (tier, dir) in diagnostic_dirs() {
        let key = dir
            .to_string_lossy()
            .trim_end_matches(['\\', '/'])
            .to_lowercase();
        if key.is_empty() || !seen.insert(key) {
            continue;
        }
        let candidate = dir.join(&file_name);
        if std::fs::symlink_metadata(&candidate).is_err() {
            rows.push((tier, candidate, "no such file".to_string()));
            continue;
        }
        // Every tier is probed, never stopping at the first that runs: the case this log exists for
        // is the resolver saying missing while a second look says otherwise.
        let (_, outcome) = version_outcome(&candidate);
        rows.push((tier, candidate, outcome));
    }

    let bare = PathBuf::from(&file_name);
    let (_, outcome) = version_outcome(&bare);
    rows.push(("bare", bare, outcome));

    // The resolver's own answer, taken after the walk, so a disagreement is printed as a fact.
    let second = match ffmpeg::resolve_tool_with_version(name) {
        Some((path, _)) => format!("found at {}", path.display()),
        None => "still not found".to_string(),
    };
    rows.push(("resolver", PathBuf::from("(asked again)"), second));
    rows
}

/// Expanded by PowerShell rather than here: the Path of HKCU\Environment is REG_EXPAND_SZ.
fn diagnostic_dirs() -> Vec<(&'static str, PathBuf)> {
    let mut dirs: Vec<(&'static str, PathBuf)> = Vec::new();

    // First here because it is first in the resolver; a log that named a different order would
    // be describing a search the app does not run.
    if let Some(dir) = ffmpeg::managed_dir() {
        dirs.push(("managed", dir));
    }
    if let Some(value) = std::env::var_os("PATH") {
        dirs.extend(
            split_path_list(&value.to_string_lossy())
                .into_iter()
                .map(|dir| ("PATH", dir)),
        );
    }
    for (tier, scope) in [("registry User", "User"), ("registry Machine", "Machine")] {
        if let Some(value) = registry_path_value(scope) {
            dirs.extend(split_path_list(&value).into_iter().map(|dir| (tier, dir)));
        }
    }
    dirs.extend(
        known_install_dirs()
            .into_iter()
            .map(|dir| ("known dir", dir)),
    );
    dirs
}

fn known_install_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut push = |var: &str, tail: &[&str]| {
        if let Some(root) = std::env::var_os(var) {
            let mut dir = PathBuf::from(root);
            for part in tail {
                dir.push(part);
            }
            dirs.push(dir);
        }
    };
    push("LOCALAPPDATA", &["Microsoft", "WinGet", "Links"]);
    push("ProgramFiles", &["ffmpeg", "bin"]);
    push("ProgramData", &["chocolatey", "bin"]);
    push("LOCALAPPDATA", &["Programs", "ffmpeg", "bin"]);
    dirs
}

fn registry_path_value(scope: &str) -> Option<String> {
    let script = format!(
        "[Console]::OutputEncoding=[Text.Encoding]::UTF8; \
         [Environment]::ExpandEnvironmentVariables(\
         [Environment]::GetEnvironmentVariable('Path','{scope}'))"
    );
    let output = ffmpeg::hidden_command("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", script.as_str()])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if value.is_empty() {
        None
    } else {
        Some(value)
    }
}

fn split_path_list(value: &str) -> Vec<PathBuf> {
    value
        .split(';')
        .map(|part| part.trim().trim_matches('"'))
        .filter(|part| !part.is_empty())
        .map(PathBuf::from)
        .collect()
}

/// Runs `-version` the way the resolver validates a candidate. The bool is "would have been accepted".
fn version_outcome(path: &Path) -> (bool, String) {
    let result = ffmpeg::hidden_command(path.to_string_lossy().as_ref())
        .arg("-version")
        .stdin(Stdio::null())
        .output();

    match result {
        Ok(output) if output.status.success() => (true, "ran, exit 0".to_string()),
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let detail = match last_meaningful_line(&stderr) {
                Some(line) => format!("{}, {}", output.status, clip_to(&line, 160)),
                None => output.status.to_string(),
            };
            (false, detail)
        }
        Err(error) => (false, format!("could not start: {error}")),
    }
}

fn clip_to(text: &str, max_chars: usize) -> String {
    match text.char_indices().nth(max_chars) {
        Some((cut, _)) => format!("{}...", &text[..cut]),
        None => text.to_string(),
    }
}

/// Hinnant's civil-from-days. Its era starts in March, which is why the month is rotated back.
fn utc_stamp(now: SystemTime) -> String {
    let secs = now
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let tod = secs % 86_400;

    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);

    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        tod / 3_600,
        tod / 60 % 60,
        tod % 60
    )
}

/// The third whitespace-separated token is the version in every build FFmpeg has shipped.
fn parse_version_line(text: &str) -> Option<String> {
    let mut parts = text.lines().next()?.split_whitespace();
    if parts.next()? != "ffmpeg" || parts.next()? != "version" {
        return None;
    }
    parts.next().map(|version| version.to_string())
}

fn last_meaningful_line(text: &str) -> Option<String> {
    text.lines()
        .map(|line| line.trim())
        .filter(|line| !line.is_empty())
        .next_back()
        .map(|line| line.to_string())
}

/// What loudnorm's analysis pass says about a file, so the preview can approximate with a
/// single gain what the export does with the real filter.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Loudness {
    /// Integrated loudness, LUFS.
    pub integrated: f64,
    /// True peak, dBTP. What is left of it once the gain is applied is the clipping headroom.
    pub true_peak: f64,
    /// The gain that would take this file to the target, as a linear multiplier.
    pub gain: f64,
}

/// Measures the whole file rather than the trim: it is one pass either way, and the difference
/// a trim makes is a fraction of a LU, which is under what anyone can hear on a preview.
#[tauri::command(async)]
pub fn measure_loudness(
    path: String,
    audio_tracks: Option<Vec<ffmpeg::AudioTrackEdit>>,
    clips: Option<Vec<ClipPiece>>,
) -> Result<Loudness, String> {
    let tracks = audio_tracks.unwrap_or_default();
    let mut indices = HashSet::new();
    if tracks.len() > 6 || tracks.iter().any(|track| track.index >= 6
        || !indices.insert(track.index) || !track.volume.is_finite()
        || !(0.0..=10.0).contains(&track.volume)) {
        return Err("The audio track settings are invalid.".to_string());
    }
    let mut command = ffmpeg::hidden_command("ffmpeg");
    let clips = clips.unwrap_or_default();
    if !clips.is_empty() {
        // The timeline the clips make, measured as the one thing the export will be.
        let (planned, timeline) = plan_clips(&clips)?;
        if !timeline.has_audio {
            return Err("None of these clips has any audio to measure.".to_string());
        }
        let needed: Vec<usize> = if tracks.len() > 1 {
            tracks.iter().filter(|track| !track.mute).map(|track| track.index).collect()
        } else {
            vec![0]
        };
        let mut graph = sequence::graph(&planned, None, &needed);
        let label = if tracks.len() > 1 {
            let (mix, label) = ffmpeg::audio_mix_filter_from(&tracks, |index| format!("[sa{index}]"))
                .ok_or_else(|| "That mix has no audible tracks.".to_string())?;
            graph.push(';');
            graph.push_str(&mix);
            label
        } else {
            "[sa0]".to_string()
        };
        graph.push_str(&format!(";{label}{}:print_format=json[measured]", ffmpeg::LOUDNORM));
        command.args(["-hide_banner", "-nostats"]);
        command.args(sequence::input_args(&planned));
        command.args(["-filter_complex", &graph, "-map", "[measured]"]);
    } else if tracks.len() > 1 {
        command.args(["-hide_banner", "-nostats", "-i"]).arg(&path);
        let (graph, label) = ffmpeg::audio_mix_filter(&tracks)
            .ok_or_else(|| "That mix has no audible tracks.".to_string())?;
        command.args(["-filter_complex", &format!("{graph};{label}{}:print_format=json[measured]", ffmpeg::LOUDNORM),
            "-map", "[measured]"]);
    } else {
        command.args(["-hide_banner", "-nostats", "-i"]).arg(&path);
        command.args([
            "-af",
            &format!("{}:print_format=json", ffmpeg::LOUDNORM),
            "-map", "0:a:0",
        ]);
    }
    command.args(["-vn", "-f", "null", "-"]);
    let (status, stderr) = run_superseding(&LOUDNESS_RUN, command)
        .map_err(|_| "FFmpeg could not be started to measure the audio.".to_string())?
        .ok_or_else(|| "A newer audio measurement replaced this one.".to_string())?;

    if !status.success() {
        return Err("FFmpeg could not measure that audio mix.".to_string());
    }

    // loudnorm prints its analysis to stderr, after everything else ffmpeg has to say.
    parse_loudness(&stderr)
}

/// The measurement still running. Each one decodes the whole file, so a newer request stops it.
struct MeasureSlot {
    latest: u64,
    child: Option<Child>,
}

static LOUDNESS_RUN: Mutex<MeasureSlot> = Mutex::new(MeasureSlot { latest: 0, child: None });

/// Kills the run the slot holds, then runs `command` to the end and returns its stderr.
/// None when a newer run killed this one before it finished.
fn run_superseding(slot: &Mutex<MeasureSlot>, mut command: Command) -> std::io::Result<Option<(ExitStatus, String)>> {
    let lock = || slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
    let (id, mut stderr) = {
        let mut run = lock();
        if let Some(mut previous) = run.child.take() {
            let _ = previous.kill();
            let _ = previous.wait();
        }
        run.latest += 1;
        let mut child = command.spawn()?;
        let stderr = child.stderr.take().ok_or_else(|| std::io::Error::other("no stderr pipe"))?;
        run.child = Some(child);
        (run.latest, stderr)
    };
    let mut bytes = Vec::new();
    let _ = stderr.read_to_end(&mut bytes);
    let child = {
        let mut run = lock();
        if run.latest != id {
            return Ok(None);
        }
        run.child.take()
    };
    let Some(mut child) = child else { return Ok(None) };
    Ok(Some((child.wait()?, String::from_utf8_lossy(&bytes).into_owned())))
}

fn parse_loudness(text: &str) -> Result<Loudness, String> {
    let start = text
        .rfind('{')
        .ok_or_else(|| "The audio measurement printed nothing to read.".to_string())?;
    let end = text[start..]
        .find('}')
        .ok_or_else(|| "The audio measurement was cut short.".to_string())?;
    let value: serde_json::Value = serde_json::from_str(&text[start..=start + end])
        .map_err(|_| "The audio measurement could not be read.".to_string())?;

    // Every number in that block is a JSON string, and a silent track reports -inf.
    let number = |key: &str| -> Option<f64> {
        value
            .get(key)
            .and_then(|v| v.as_str())
            .and_then(|s| s.trim().parse::<f64>().ok())
            .filter(|n| n.is_finite())
    };

    let integrated =
        number("input_i").ok_or_else(|| "That clip has no measurable loudness.".to_string())?;
    let true_peak = number("input_tp").unwrap_or(0.0);
    let gain = 10f64.powf((ffmpeg::LOUDNORM_TARGET_LUFS - integrated) / 20.0);
    Ok(Loudness {
        integrated,
        true_peak,
        gain,
    })
}

#[tauri::command(async)]
pub fn probe(app: AppHandle, path: String) -> Result<MediaInfo, String> {
    let info = probe_media(&path)?;

    // The asset protocol serves nothing outside its scope, and tauri.conf.json ships that scope
    // empty on purpose, so each file earns its entry at the moment it is opened.
    app.asset_protocol_scope().allow_file(&path).map_err(|_| {
        "FlipperClipper could not give itself permission to play that file.".to_string()
    })?;

    Ok(info)
}

/// The probe without the scope side effect, so the export path can ask what is in a file
/// without handing the webview access to it.
pub fn probe_media(path: &str) -> Result<MediaInfo, String> {
    let size_bytes = std::fs::metadata(path)
        .map_err(|_| "That file could not be opened. It may have been moved or deleted.".to_string())?
        .len();

    let output = ffmpeg::hidden_command("ffprobe")
        .args([
            "-v",
            "quiet",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
            path,
        ])
        .stdin(Stdio::null())
        .output()
        .map_err(|_| {
            "FFmpeg is not installed, so FlipperClipper cannot read that video.".to_string()
        })?;

    if !output.status.success() {
        return Err("That is not a video file FlipperClipper can read.".to_string());
    }

    ffmpeg::parse_probe(&String::from_utf8_lossy(&output.stdout), path, size_bytes)
}

/// Probes every file on a timeline once, and describes the timeline as one source: the largest
/// clip's frame (made even) and frame rate, so the order of the clips does not change the size, the most audio tracks any clip has, and whether any
/// has sound.
pub fn plan_clips(pieces: &[ClipPiece]) -> Result<(Vec<PlannedClip>, MediaInfo), String> {
    if pieces.is_empty() {
        return Err("The timeline has no clips.".to_string());
    }
    sequence::validate_clips(pieces)?;
    let mut probed: HashMap<String, MediaInfo> = HashMap::new();
    let mut clips = Vec::with_capacity(pieces.len());
    for piece in pieces {
        if !probed.contains_key(&piece.path) {
            probed.insert(piece.path.clone(), probe_media(&piece.path)?);
        }
        let info = &probed[&piece.path];
        clips.push(PlannedClip {
            path: piece.path.clone(),
            start: piece.start.min(info.duration.max(0.0)),
            end: piece.end.min(info.duration.max(0.0)),
            audio_tracks: info.audio_tracks.len(),
            sample_aspect: info.sample_aspect,
        });
    }
    let first = pieces
        .iter()
        .map(|piece| &probed[&piece.path])
        .fold(&probed[&pieces[0].path], |best, info| if bigger_frame(info, best) { info } else { best });
    let (width, height) = sequence::square_size(first.width, first.height, first.sample_aspect);
    let canvas = Canvas::new(width, height, first.fps);
    let richest = pieces
        .iter()
        .map(|piece| &probed[&piece.path])
        .max_by_key(|info| info.audio_tracks.len())
        .unwrap_or(first);
    let timeline = MediaInfo {
        duration: sequence::total_duration(&clips),
        width: canvas.width,
        height: canvas.height,
        fps: canvas.fps,
        sample_aspect: 1.0,
        has_audio: probed.values().any(|info| info.has_audio),
        audio_codec: richest.audio_codec.clone(),
        audio_tracks: richest.audio_tracks.clone(),
        ..first.clone()
    };
    Ok((clips, timeline))
}

/// Larger area wins, then the wider frame, the higher rate and the path, so the choice does not
/// depend on the order of the clips. sequence.ts timelineMedia makes the same choice.
fn bigger_frame(a: &MediaInfo, b: &MediaInfo) -> bool {
    let key = |m: &MediaInfo| {
        let (width, height) = sequence::square_size(m.width, m.height, m.sample_aspect);
        (width * height, width)
    };
    match key(a).cmp(&key(b)) {
        std::cmp::Ordering::Equal => match a.fps.partial_cmp(&b.fps) {
            Some(std::cmp::Ordering::Equal) | None => a.path < b.path,
            Some(order) => order == std::cmp::Ordering::Greater,
        },
        order => order == std::cmp::Ordering::Greater,
    }
}

/// From here on the strip is pulled with a seek per frame. Decoding a 20-minute 1440p60 replay
/// end to end took 2 min 40 s with every core busy, and seeking to 16 frames of it took 12 s.
const SEEK_FILMSTRIP_SECONDS: f64 = 60.0;

#[tauri::command(async)]
pub fn make_filmstrip(path: String, count: u32, height: u32) -> Result<Vec<String>, String> {
    let count = count.clamp(1, 64);
    let height = height.clamp(16, 240);

    let info = probe_media(&path)?;
    if info.duration <= 0.0 || !info.duration.is_finite() {
        return Err("That video has no duration to draw a filmstrip from.".to_string());
    }

    let dir = temp_subdir("filmstrip")?;
    let seeked = if info.duration >= SEEK_FILMSTRIP_SECONDS {
        let whole = PlannedClip {
            path: path.clone(),
            start: 0.0,
            end: info.duration,
            audio_tracks: 0,
            sample_aspect: info.sample_aspect,
        };
        let args = clips_filmstrip_args(&[whole], count, height, &dir);
        render_frames(&args, &dir).ok().filter(|strip| strip.len() == count as usize)
    } else {
        None
    };
    // One decode of the whole file, for a short clip and for one that cannot be seeked.
    let frames = match seeked {
        Some(strip) => Ok(strip),
        None => render_filmstrip(&path, &dir, count, height, info.duration),
    };
    let _ = std::fs::remove_dir_all(&dir);
    frames
}

/// The filmstrip of a timeline of clips: a frame from the middle of each even step along it,
/// each pulled with its own seek, so a 20-minute file costs a seek rather than a decode.
#[tauri::command(async)]
pub fn make_clips_filmstrip(clips: Vec<ClipPiece>, count: u32, height: u32) -> Result<Vec<String>, String> {
    let count = count.clamp(1, 64);
    let height = height.clamp(16, 240);
    let (planned, timeline) = plan_clips(&clips)?;
    if timeline.duration <= 0.0 || !timeline.duration.is_finite() {
        return Err("Those clips have no duration to draw a filmstrip from.".to_string());
    }
    let dir = temp_subdir("filmstrip")?;
    let args = clips_filmstrip_args(&planned, count, height, &dir);
    let frames = render_frames(&args, &dir);
    let _ = std::fs::remove_dir_all(&dir);
    frames
}

fn clips_filmstrip_args(clips: &[PlannedClip], count: u32, height: u32, dir: &Path) -> Vec<String> {
    let total = sequence::total_duration(clips);
    let mut inputs: Vec<String> = Vec::new();
    let mut outputs: Vec<String> = Vec::new();
    for i in 0..count {
        let t = (f64::from(i) + 0.5) / f64::from(count) * total;
        let piece = sequence::window(clips, t, total);
        let Some(clip) = piece.first() else { continue };
        inputs.extend([
            // Left to itself each of the inputs starts a decoder thread per core.
            "-threads".to_string(),
            "2".to_string(),
            "-ss".to_string(),
            format!("{:.3}", clip.start),
            "-i".to_string(),
            clip.path.clone(),
        ]);
        let index = outputs.iter().filter(|a| a.as_str() == "-map").count();
        outputs.extend([
            "-map".to_string(),
            format!("{index}:v:0"),
            "-frames:v".to_string(),
            "1".to_string(),
            "-vf".to_string(),
            format!("scale=-2:{height}"),
            "-q:v".to_string(),
            "6".to_string(),
            dir.join(format!("frame{i:04}.jpg")).to_string_lossy().into_owned(),
        ]);
    }
    let mut args: Vec<String> = ["-hide_banner", "-loglevel", "error", "-y"].map(str::to_string).to_vec();
    args.extend(inputs);
    args.extend(outputs);
    args
}

fn render_frames(args: &[String], dir: &Path) -> Result<Vec<String>, String> {
    let status = ffmpeg::hidden_command("ffmpeg")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|_| "FFmpeg is not installed, so FlipperClipper cannot draw the filmstrip.".to_string())?;
    if !status.success() {
        return Err("FFmpeg could not read frames from those clips.".to_string());
    }
    read_frames(dir)
}

fn read_frames(dir: &Path) -> Result<Vec<String>, String> {
    let entries = std::fs::read_dir(dir)
        .map_err(|_| "The filmstrip frames could not be read back.".to_string())?;
    let mut files: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|file| file.extension().and_then(|ext| ext.to_str()) == Some("jpg"))
        .collect();
    files.sort();
    let mut strip = Vec::with_capacity(files.len());
    for file in files {
        let bytes = std::fs::read(&file)
            .map_err(|_| "The filmstrip frames could not be read back.".to_string())?;
        strip.push(format!("data:image/jpeg;base64,{}", base64_encode(&bytes)));
    }
    Ok(strip)
}

fn render_filmstrip(
    path: &str,
    dir: &Path,
    count: u32,
    height: u32,
    duration: f64,
) -> Result<Vec<String>, String> {
    // One decode pass: an -ss invocation per thumbnail costs a process start and a seek each.
    let rate = format!("{:.6}", (count as f64) / duration);
    let filter = format!("fps={rate},scale=-2:{height}");
    let frames = count.to_string();
    let pattern = dir.join("frame%04d.jpg");

    let status = ffmpeg::hidden_command("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y", "-i", path])
        .args(["-vf", filter.as_str()])
        .args(["-frames:v", frames.as_str()])
        .args(["-an", "-sn", "-q:v", "6"])
        .arg(&pattern)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|_| {
            "FFmpeg is not installed, so FlipperClipper cannot draw the filmstrip.".to_string()
        })?;

    if !status.success() {
        return Err("FFmpeg could not read frames from that video.".to_string());
    }

    let entries = std::fs::read_dir(dir)
        .map_err(|_| "The filmstrip frames could not be read back.".to_string())?;
    let mut files: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|file| file.extension().and_then(|ext| ext.to_str()) == Some("jpg"))
        .collect();
    // read_dir order is whatever NTFS feels like; the zero-padded names sort into playback order.
    files.sort();

    let mut strip = Vec::with_capacity(files.len());
    for file in files {
        let bytes = std::fs::read(&file)
            .map_err(|_| "The filmstrip frames could not be read back.".to_string())?;
        strip.push(format!("data:image/jpeg;base64,{}", base64_encode(&bytes)));
    }
    Ok(strip)
}

#[tauri::command(async)]
pub fn make_preview_proxy(app: AppHandle, path: String) -> Result<String, String> {
    if !Path::new(&path).is_file() {
        return Err("That file is no longer there.".to_string());
    }

    // Named after the source path rather than the clock, so reopening the same clip overwrites
    // one temp file instead of leaving a new proxy behind each time.
    let output = std::env::temp_dir().join(format!("{PROXY_PREFIX}{}.mp4", path_key(&path)));
    PROXIES.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).push(output.clone());

    let status = ffmpeg::hidden_command("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y", "-i", path.as_str()])
        // The quotes keep libavfilter from reading the comma in min(960,iw) as the end of the filter.
        .args(["-vf", "scale=w='min(960,iw)':h=-2"])
        .args(["-c:v", "libx264", "-preset", "ultrafast", "-crf", "28"])
        .args(["-pix_fmt", "yuv420p", "-c:a", "aac", "-b:a", "128k"])
        .args(["-movflags", "+faststart"])
        .arg(&output)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|_| {
            "FFmpeg is not installed, so FlipperClipper cannot build a preview.".to_string()
        })?;

    if !status.success() {
        return Err("FlipperClipper could not build a playable preview of that video.".to_string());
    }

    let output = output.to_string_lossy().to_string();
    app.asset_protocol_scope()
        .allow_file(&output)
        .map_err(|_| "FlipperClipper could not give itself permission to play the preview.".to_string())?;
    Ok(output)
}

/// Case-folded: Windows treats two spellings of a path as one file and would build two proxies.
fn path_key(path: &str) -> String {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    path.to_lowercase().hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioPreviewWindow {
    pub paths: Vec<String>,
    pub start: f64,
    pub duration: f64,
}

#[derive(Default)]
struct AudioPreviewCache {
    entries: std::collections::VecDeque<(String, AudioPreviewWindow)>,
}

fn cached_audio_preview(
    cache: &std::sync::Mutex<AudioPreviewCache>,
    key: String,
    render: impl FnOnce() -> Result<AudioPreviewWindow, String>,
) -> Result<AudioPreviewWindow, String> {
    let mut cache = cache
        .lock()
        .map_err(|_| "The audio preview cache could not be opened.".to_string())?;
    if let Some(index) = cache.entries.iter().position(|(stored, window)| {
        stored == &key && window.paths.iter().all(|path| Path::new(path).is_file())
    }) {
        let entry = cache.entries.remove(index).unwrap();
        let window = entry.1.clone();
        cache.entries.push_back(entry);
        return Ok(window);
    }
    let window = render()?;
    cache.entries.push_back((key, window.clone()));
    while cache.entries.len() > 8 {
        if let Some((_, expired)) = cache.entries.pop_front() {
            remove_audio_previews(&expired.paths);
        }
    }
    Ok(window)
}

#[tauri::command(async)]
pub fn make_audio_previews(
    app: AppHandle,
    path: String,
    start: f64,
    clips: Option<Vec<ClipPiece>>,
) -> Result<AudioPreviewWindow, String> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<AudioPreviewCache>> = std::sync::OnceLock::new();
    if !start.is_finite() || start < 0.0 {
        return Err("The audio preview position is invalid.".to_string());
    }
    let clips = clips.unwrap_or_default();
    if !clips.is_empty() {
        let pieces = serde_json::to_string(&clips).unwrap_or_default();
        let key = format!("clips:{}:{start}", path_key(&pieces));
        let window = cached_audio_preview(CACHE.get_or_init(Default::default), key, || {
            render_clip_audio_previews(&clips, start)
        })?;
        for output in &window.paths {
            app.asset_protocol_scope()
                .allow_file(output)
                .map_err(|_| "The audio preview could not be opened for playback.".to_string())?;
        }
        return Ok(window);
    }
    let canonical = std::fs::canonicalize(&path)
        .map_err(|_| "That file is no longer there.".to_string())?;
    let metadata = std::fs::metadata(&canonical)
        .map_err(|_| "That file is no longer there.".to_string())?;
    let key = format!(
        "{}:{}:{:?}:{start}",
        path_key(&canonical.to_string_lossy()),
        metadata.len(),
        metadata.modified().ok()
    );
    let window = cached_audio_preview(CACHE.get_or_init(Default::default), key, || {
        let media = probe_media(&path)?;
        let start = start.min(media.duration.max(0.0));
        let duration = (media.duration - start).clamp(0.0, 60.0);
        if media.audio_tracks.len() < 2 || duration == 0.0 {
            return Ok(AudioPreviewWindow {
                paths: Vec::new(),
                start,
                duration,
            });
        }
        let dir = temp_subdir("audio")?;
        let outputs: Vec<PathBuf> = (0..media.audio_tracks.len())
            .map(|index| dir.join(format!("track-{index}.m4a")))
            .collect();
        if let Err(error) = render_audio_previews(&path, &outputs, start, duration) {
            let _ = std::fs::remove_dir_all(&dir);
            return Err(error);
        }
        Ok(AudioPreviewWindow {
            paths: outputs
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect(),
            start,
            duration,
        })
    })?;
    for output in &window.paths {
        app.asset_protocol_scope()
            .allow_file(output)
            .map_err(|_| "The audio preview could not be opened for playback.".to_string())?;
    }
    Ok(window)
}

/// The same window across a timeline of clips: every track joined over the clips the window
/// covers, with silence where a clip lacks a track.
fn render_clip_audio_previews(clips: &[ClipPiece], start: f64) -> Result<AudioPreviewWindow, String> {
    let (planned, timeline) = plan_clips(clips)?;
    let start = start.min(timeline.duration.max(0.0));
    let duration = (timeline.duration - start).clamp(0.0, 60.0);
    let tracks = sequence::track_count(&planned).min(6);
    if tracks < 2 || duration == 0.0 {
        return Ok(AudioPreviewWindow { paths: Vec::new(), start, duration });
    }
    let windowed = sequence::window(&planned, start, start + duration);
    let dir = temp_subdir("audio")?;
    let outputs: Vec<PathBuf> = (0..tracks).map(|index| dir.join(format!("track-{index}.m4a"))).collect();
    let args = clip_audio_preview_args(&windowed, &outputs);
    let result = ffmpeg::hidden_command("ffmpeg")
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .output()
        .map_err(|_| "FFmpeg could not be started to prepare the audio tracks.".to_string());
    match result {
        Ok(out) if out.status.success() => {}
        _ => {
            let _ = std::fs::remove_dir_all(&dir);
            return Err("FFmpeg could not prepare the audio tracks for playback.".to_string());
        }
    }
    Ok(AudioPreviewWindow {
        paths: outputs.iter().map(|p| p.to_string_lossy().into_owned()).collect(),
        start,
        duration,
    })
}

fn clip_audio_preview_args(clips: &[PlannedClip], outputs: &[PathBuf]) -> Vec<String> {
    let tracks: Vec<usize> = (0..outputs.len()).collect();
    let mut args: Vec<String> = ["-hide_banner", "-loglevel", "error", "-y"].map(str::to_string).to_vec();
    args.extend(sequence::input_args(clips));
    args.push("-filter_complex".to_string());
    args.push(sequence::graph(clips, None, &tracks));
    for (index, output) in outputs.iter().enumerate() {
        args.extend([
            "-map".to_string(),
            format!("[sa{index}]"),
            "-c:a".to_string(),
            "aac".to_string(),
            "-b:a".to_string(),
            "192k".to_string(),
            "-movflags".to_string(),
            "+faststart".to_string(),
        ]);
        args.push(output.to_string_lossy().into_owned());
    }
    args
}

fn remove_audio_previews(paths: &[String]) {
    for path in paths {
        let _ = std::fs::remove_file(path);
    }
    if let Some(dir) = paths.first().and_then(|path| Path::new(path).parent()) {
        let _ = std::fs::remove_dir(dir);
    }
}

fn render_audio_previews(
    path: &str,
    outputs: &[PathBuf],
    start: f64,
    duration: f64,
) -> Result<(), String> {
    let args = audio_preview_args(path, outputs, start, duration);
    let mut command = ffmpeg::hidden_command("ffmpeg");
    command.args(args);
    let result = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .output()
        .map_err(|_| "FFmpeg could not be started to prepare the audio tracks.".to_string())?;
    if !result.status.success() {
        return Err("FFmpeg could not prepare the audio tracks for playback.".to_string());
    }
    Ok(())
}

fn audio_preview_args(path: &str, outputs: &[PathBuf], start: f64, duration: f64) -> Vec<String> {
    let mut args = [
        "-hide_banner",
        "-loglevel",
        "error",
        "-y",
        "-copyts",
        "-start_at_zero",
        "-ss",
    ]
    .into_iter()
    .map(str::to_string)
    .collect::<Vec<_>>();
    args.extend([
        start.to_string(),
        "-threads".to_string(),
        "1".to_string(),
        "-i".to_string(),
        path.to_string(),
    ]);
    for (index, output) in outputs.iter().enumerate() {
        args.extend([
            "-map".to_string(),
            format!("0:a:{index}"),
            "-vn".to_string(),
            "-sn".to_string(),
            "-dn".to_string(),
        ]);
        args.extend([
            "-af".to_string(),
            format!("asetpts=PTS-{start}/TB,aresample=async=1:first_pts=0,apad"),
            "-t".to_string(),
            duration.clamp(0.0, 60.0).to_string(),
        ]);
        args.extend([
            "-ac".to_string(),
            "2".to_string(),
            "-ar".to_string(),
            "48000".to_string(),
            "-c:a".to_string(),
            "aac".to_string(),
            "-threads".to_string(),
            "1".to_string(),
            "-b:a".to_string(),
            "192k".to_string(),
            "-movflags".to_string(),
            "+faststart".to_string(),
        ]);
        args.push(output.to_string_lossy().into_owned());
    }
    args
}

#[tauri::command(async)]
pub fn copy_file_to_clipboard(path: String) -> Result<(), String> {
    if !Path::new(&path).is_file() {
        return Err("That file is no longer there.".to_string());
    }

    // Set-Clipboard -LiteralPath puts the *file* on the clipboard, which is what makes Ctrl+V
    // attach the clip. The path travels in an environment variable because PowerShell re-parses
    // everything after -Command, and a space or an apostrophe in the path breaks that.
    let status = ffmpeg::hidden_command("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Sta",
            "-Command",
            "Set-Clipboard -LiteralPath $env:FLIPPERCLIPPER_CLIPBOARD_PATH",
        ])
        .env("FLIPPERCLIPPER_CLIPBOARD_PATH", &path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|_| {
            "Windows PowerShell could not be started, so the file was not copied.".to_string()
        })?;

    if !status.success() {
        return Err("Windows would not let FlipperClipper put that file on the clipboard.".to_string());
    }
    Ok(())
}

#[tauri::command(async)]
pub fn reveal_in_explorer(path: String) -> Result<(), String> {
    if !Path::new(&path).exists() {
        return Err("That file is no longer there.".to_string());
    }

    // explorer.exe /select,"<path>" has to be handed over as one raw command line - Explorer
    // parses it itself, and Rust's quoting produces a form it answers by opening Documents.
    tauri_plugin_opener::reveal_item_in_dir(&path)
        .map_err(|_| "Windows could not open Explorer for that file.".to_string())
}

/// The smallest the window may be made, in logical pixels.
///
/// Set from the frontend rather than from tauri.conf.json because the answer is a property of
/// the control row, which changes whenever a control is added to it - a number written into
/// the config is correct only until the next button lands. The caller measures what the row
/// needs and clamps it to the screen; this only applies the result.
///
/// Windows does not resize a window that is already smaller than a new minimum - the
/// constraint is consulted on the next resize - so a window under the new floor is grown here.
#[tauri::command]
pub fn set_min_window_size(window: tauri::Window, width: f64, height: f64) -> Result<(), String> {
    if !width.is_finite() || !height.is_finite() || width <= 0.0 || height <= 0.0 {
        return Err("The window minimum has to be a positive size.".to_string());
    }
    let wanted = tauri::LogicalSize::new(width, height);
    window
        .set_min_size(Some(wanted))
        .map_err(|_| "The window minimum size could not be set.".to_string())?;

    let scale = window.scale_factor().unwrap_or(1.0);
    if let Ok(current) = window.inner_size() {
        let current = current.to_logical::<f64>(scale);
        if current.width < width || current.height < height {
            let _ = window.set_size(tauri::LogicalSize::new(
                current.width.max(width),
                current.height.max(height),
            ));
        }
    }
    Ok(())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MixerWindowResize {
    pub added_height: u32,
    pub original_y: Option<i32>,
    pub opened_y: Option<i32>,
}

#[tauri::command]
pub fn grow_window_for_mixer(
    window: tauri::Window,
    added_height: f64,
) -> Result<MixerWindowResize, String> {
    if !added_height.is_finite() || added_height <= 0.0 {
        return Ok(MixerWindowResize {
            added_height: 0,
            original_y: None,
            opened_y: None,
        });
    }
    if window.is_maximized().unwrap_or(false) || window.is_fullscreen().unwrap_or(false) {
        return Ok(MixerWindowResize {
            added_height: 0,
            original_y: None,
            opened_y: None,
        });
    }

    let scale = window.scale_factor().unwrap_or(1.0);
    let outer = window
        .outer_size()
        .map_err(|_| "The window size could not be read.".to_string())?;
    let inner = window
        .inner_size()
        .map_err(|_| "The window size could not be read.".to_string())?;
    let requested = (added_height * scale).ceil().max(0.0) as u32;
    let position = window
        .outer_position()
        .map_err(|_| "The window position could not be read.".to_string())?;
    let work_area = window
        .current_monitor()
        .ok()
        .flatten()
        .map(|monitor| {
            let area = monitor.work_area();
            (area.position.y, area.size.height)
        });
    let wanted_outer_height = outer.height.saturating_add(requested);
    let (target_outer_height, opened_y) = match work_area {
        Some((work_top, work_height)) => {
            let work_top = i64::from(work_top);
            let work_bottom = work_top + i64::from(work_height);
            let wanted_bottom = i64::from(position.y) + i64::from(wanted_outer_height);
            let shift = (wanted_bottom - work_bottom).max(0);
            let opened_y = (i64::from(position.y) - shift).max(work_top);
            let room = u32::try_from(work_bottom - opened_y).unwrap_or(outer.height);
            (wanted_outer_height.min(room).max(outer.height), opened_y as i32)
        }
        None => (wanted_outer_height, position.y),
    };
    let frame_height = outer.height.saturating_sub(inner.height);
    let target_inner_height = target_outer_height.saturating_sub(frame_height).max(1);
    if opened_y != position.y {
        window
            .set_position(tauri::PhysicalPosition::new(position.x, opened_y))
            .map_err(|_| "The window position could not be changed.".to_string())?;
    }
    if target_inner_height != inner.height {
        if let Err(error) = window.set_size(tauri::PhysicalSize::new(inner.width, target_inner_height)) {
            if opened_y != position.y {
                let _ = window.set_position(tauri::PhysicalPosition::new(position.x, position.y));
            }
            return Err(error.to_string());
        }
    }
    Ok(MixerWindowResize {
        added_height: target_outer_height.saturating_sub(outer.height),
        original_y: Some(position.y),
        opened_y: Some(opened_y),
    })
}

#[tauri::command]
pub fn shrink_window_after_mixer(
    window: tauri::Window,
    added_height: u32,
    original_y: Option<i32>,
    opened_y: Option<i32>,
) -> Result<(), String> {
    if added_height == 0
        || window.is_maximized().unwrap_or(false)
        || window.is_fullscreen().unwrap_or(false)
    {
        return Ok(());
    }
    let outer = window
        .outer_size()
        .map_err(|_| "The window size could not be read.".to_string())?;
    let inner = window
        .inner_size()
        .map_err(|_| "The window size could not be read.".to_string())?;
    let frame_height = outer.height.saturating_sub(inner.height);
    let target_outer_height = outer.height.saturating_sub(added_height).max(frame_height + 1);
    let target_inner_height = target_outer_height.saturating_sub(frame_height).max(1);
    window
        .set_size(tauri::PhysicalSize::new(inner.width, target_inner_height))
        .map_err(|_| "The window size could not be changed.".to_string())?;
    if let (Some(original_y), Some(opened_y)) = (original_y, opened_y) {
        if let Ok(position) = window.outer_position() {
            if position.y != opened_y {
                return Ok(());
            }
            window
                .set_position(tauri::PhysicalPosition::new(position.x, original_y))
                .map_err(|_| "The window position could not be changed.".to_string())?;
        }
    }
    Ok(())
}

#[tauri::command]
pub fn app_version(app: AppHandle) -> String {
    app.package_info().version.to_string()
}

#[tauri::command]
pub fn cli_file_path() -> Option<String> {
    // The path is not at a fixed position: a dev launch adds flags ahead of the user's argument,
    // so the first argument naming a file on disk is the only reliable identification. args_os
    // because args panics on a path Windows stores as bytes that are not valid UTF-8.
    std::env::args_os()
        .skip(1)
        .map(PathBuf::from)
        .find(|arg| arg.is_file())
        .map(|arg| arg.to_string_lossy().into_owned())
}

/// The app's temp files start with one of these, and the process id follows in all but the
/// preview copies, which are named after the video they stand in for.
const TEMP_PREFIX: &str = "flipperclipper-";
const PROXY_PREFIX: &str = "flipperclipper-proxy-";

/// Another open window may still be playing from files younger than this.
const TEMP_KEPT: std::time::Duration = std::time::Duration::from_secs(2 * 24 * 60 * 60);

/// Preview copies this process made, for clear_own_temp.
static PROXIES: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

/// What this process left in the temp folder: about 70 MB of audio previews after a session with
/// a six-track recording, and a preview copy of each video that needed one.
pub fn clear_own_temp() {
    let mut proxies = PROXIES.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    for path in proxies.drain(..) {
        let _ = std::fs::remove_file(path);
    }
    let pid = std::process::id().to_string();
    sweep_temp(&std::env::temp_dir(), |name, _| {
        ["audio", "filmstrip", "overlay", "diagnostic"].iter().any(|kind| {
            name.strip_prefix(TEMP_PREFIX)
                .and_then(|rest| rest.strip_prefix(kind))
                .and_then(|rest| rest.strip_prefix('-'))
                .is_some_and(|rest| rest.split('-').next() == Some(pid.as_str()))
        })
    });
}

/// What earlier runs left behind: a crash, an update, or a version that never cleared up.
pub fn clear_old_temp() {
    sweep_temp(&std::env::temp_dir(), |name, age| {
        let ours = ["audio-", "filmstrip-", "overlay-", "diagnostic-"]
            .iter()
            .any(|kind| name.strip_prefix(TEMP_PREFIX).is_some_and(|rest| rest.starts_with(kind)))
            || name.starts_with(PROXY_PREFIX);
        ours && age > TEMP_KEPT
    });
}

fn sweep_temp(dir: &Path, remove: impl Fn(&str, std::time::Duration) -> bool) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str().filter(|name| name.starts_with(TEMP_PREFIX)) else { continue };
        let Ok(meta) = entry.metadata() else { continue };
        let age = meta.modified().ok().and_then(|at| at.elapsed().ok()).unwrap_or_default();
        if !remove(name, age) {
            continue;
        }
        let path = entry.path();
        let _ = if meta.is_dir() { std::fs::remove_dir_all(path) } else { std::fs::remove_file(path) };
    }
}

fn temp_subdir(kind: &str) -> Result<PathBuf, String> {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "flipperclipper-{kind}-{}-{stamp}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir)
        .map_err(|_| "Windows would not let FlipperClipper write to the temp folder.".to_string())?;
    Ok(dir)
}

/// Twenty lines against another crate in the tree. The filmstrip is the only caller and needs
/// plain standard base64 for a data: URI, with no line wrapping.
fn base64_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

    let mut encoded = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let packed = (chunk[0] as u32) << 16
            | (*chunk.get(1).unwrap_or(&0) as u32) << 8
            | (*chunk.get(2).unwrap_or(&0) as u32);

        encoded.push(ALPHABET[(packed >> 18 & 63) as usize] as char);
        encoded.push(ALPHABET[(packed >> 12 & 63) as usize] as char);
        encoded.push(if chunk.len() > 1 {
            ALPHABET[(packed >> 6 & 63) as usize] as char
        } else {
            '='
        });
        encoded.push(if chunk.len() > 2 {
            ALPHABET[(packed & 63) as usize] as char
        } else {
            '='
        });
    }
    encoded
}

#[cfg(test)]
mod tests {

    #[test]
    fn a_new_loudness_run_kills_the_one_still_running() {
        let slot = std::sync::Arc::new(Mutex::new(MeasureSlot { latest: 0, child: None }));
        let (long, short) = if cfg!(windows) {
            let mut long = Command::new("ping");
            long.args(["-n", "30", "127.0.0.1"]);
            let mut short = Command::new("cmd");
            short.args(["/C", "echo done 1>&2"]);
            (long, short)
        } else {
            let mut long = Command::new("sleep");
            long.arg("30");
            let mut short = Command::new("sh");
            short.args(["-c", "echo done >&2"]);
            (long, short)
        };
        let started = std::time::Instant::now();
        let first = {
            let slot = slot.clone();
            std::thread::spawn(move || run_superseding(&slot, long).unwrap())
        };
        while slot.lock().unwrap().child.is_none() {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let (status, stderr) = run_superseding(&slot, short).unwrap().expect("the newest run finishes");
        assert!(status.success());
        assert_eq!(stderr.trim(), "done");
        assert!(first.join().unwrap().is_none(), "the replaced run reports no result");
        assert!(started.elapsed().as_secs() < 10, "the replaced run was left going for {:?}", started.elapsed());
    }

    #[test]
    fn the_loudness_block_is_read_from_the_tail_of_ffmpeg_stderr() {
        // Exactly what ffmpeg 9.0 printed for the integration fixture, surrounding noise and all.
        let text = "  handler_name : SoundHandler
[Parsed_loudnorm_0 @ 0001] 
{
	\"input_i\" : \"-21.75\",
	\"input_tp\" : \"-14.46\",
	\"input_lra\" : \"0.00\",
	\"normalization_type\" : \"dynamic\"
}
frame=  600 fps=0.0
";
        let m = parse_loudness(text).expect("the block parses");
        assert!((m.integrated - -21.75).abs() < 1e-9);
        assert!((m.true_peak - -14.46).abs() < 1e-9);
        // -16 - -21.75 = 5.75 dB of gain, which is 1.9387x.
        assert!((m.gain - 1.9387).abs() < 0.0001, "{}", m.gain);
    }

    #[test]
    fn a_track_with_no_measurable_loudness_is_refused_rather_than_guessed() {
        // Silence reports -inf, which would otherwise become an infinite gain.
        let text = "{
	\"input_i\" : \"-inf\",
	\"input_tp\" : \"-inf\"
}";
        assert!(parse_loudness(text).is_err());
        assert!(parse_loudness("no json here").is_err());
    }
    use super::*;

    #[test]
    #[ignore]
    fn audio_previews_preserve_delayed_tracks_and_pad_to_video_duration() {
        let dir = temp_subdir("audio-test").unwrap();
        let source = dir.join("source.mkv");
        let fixture = ffmpeg::hidden_command("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=size=160x90:rate=10:duration=3",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=3",
                "-itsoffset",
                "1",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=880:duration=1",
                "-map",
                "0:v",
                "-map",
                "1:a",
                "-map",
                "2:a",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-c:a",
                "pcm_s16le",
            ])
            .arg(&source)
            .output()
            .unwrap();
        assert!(
            fixture.status.success(),
            "{}",
            String::from_utf8_lossy(&fixture.stderr)
        );
        let outputs = vec![dir.join("first.m4a"), dir.join("delayed.m4a")];
        render_audio_previews(source.to_str().unwrap(), &outputs, 0.0, 3.0).unwrap();
        let decoded = ffmpeg::hidden_command("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-i"])
            .arg(&outputs[1])
            .args(["-ac", "1", "-ar", "8000", "-f", "f32le", "-"])
            .output()
            .unwrap();
        assert!(decoded.status.success());
        let samples: Vec<f32> = decoded
            .stdout
            .chunks_exact(4)
            .map(|bytes| f32::from_le_bytes(bytes.try_into().unwrap()))
            .collect();
        assert!((24_000..24_400).contains(&samples.len()));
        assert!(samples[0..4_000].iter().all(|sample| sample.abs() < 0.001));
        assert!(samples[10_000..14_000].iter().any(|sample| sample.abs() > 0.02));
        assert!(samples[20_000..23_000].iter().all(|sample| sample.abs() < 0.001));
        render_audio_previews(source.to_str().unwrap(), &outputs, 1.25, 1.75).unwrap();
        let decoded = ffmpeg::hidden_command("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-i"])
            .arg(&outputs[1])
            .args(["-ac", "1", "-ar", "8000", "-f", "f32le", "-"])
            .output()
            .unwrap();
        assert!(decoded.status.success());
        let samples: Vec<f32> = decoded
            .stdout
            .chunks_exact(4)
            .map(|bytes| f32::from_le_bytes(bytes.try_into().unwrap()))
            .collect();
        assert!((14_000..14_400).contains(&samples.len()));
        assert!(samples[1_000..4_000].iter().any(|sample| sample.abs() > 0.02));
        assert!(samples[8_000..13_000].iter().all(|sample| sample.abs() < 0.001));
        for output in outputs {
            std::fs::remove_file(output).unwrap();
        }
        std::fs::remove_file(source).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn audio_preview_work_is_bounded_for_long_media() {
        let outputs: Vec<PathBuf> = (0..6)
            .map(|index| PathBuf::from(format!("track-{index}.m4a")))
            .collect();
        let args = audio_preview_args("long.mkv", &outputs, 45.0, 20.0 * 60.0);
        let durations: Vec<f64> = args
            .windows(2)
            .filter(|pair| pair[0] == "-t")
            .map(|pair| pair[1].parse().unwrap())
            .collect();
        assert_eq!(durations.len(), 6);
        assert!(durations.iter().all(|duration| *duration <= 60.0));
    }
    #[test]
    fn concurrent_preview_requests_share_one_render() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Barrier, Mutex};
        let dir = temp_subdir("audio-cache-test").unwrap();
        let output = dir.join("track.m4a");
        std::fs::write(&output, b"cached").unwrap();
        let cache = Arc::new(Mutex::new(AudioPreviewCache::default()));
        let renders = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(Barrier::new(8));
        let workers: Vec<_> = (0..8)
            .map(|_| {
                let cache = Arc::clone(&cache);
                let renders = Arc::clone(&renders);
                let barrier = Arc::clone(&barrier);
                let output = output.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    cached_audio_preview(&cache, "same-window".to_string(), || {
                        renders.fetch_add(1, Ordering::SeqCst);
                        std::thread::sleep(Duration::from_millis(20));
                        Ok(AudioPreviewWindow {
                            paths: vec![output.to_string_lossy().into_owned()],
                            start: 0.0,
                            duration: 60.0,
                        })
                    })
                    .unwrap()
                })
            })
            .collect();
        for worker in workers {
            assert_eq!(worker.join().unwrap().duration, 60.0);
        }
        assert_eq!(renders.load(Ordering::SeqCst), 1);
        std::fs::remove_file(&output).unwrap();
        let window = cached_audio_preview(&cache, "same-window".to_string(), || {
            renders.fetch_add(1, Ordering::SeqCst);
            std::fs::write(&output, b"rebuilt").unwrap();
            Ok(AudioPreviewWindow {
                paths: vec![output.to_string_lossy().into_owned()],
                start: 0.0,
                duration: 60.0,
            })
        })
        .unwrap();
        assert_eq!(renders.load(Ordering::SeqCst), 2);
        remove_audio_previews(&window.paths);
    }

    #[test]
    fn preview_seek_happens_before_input_and_rebases_audio_timestamps() {
        let args = audio_preview_args("long.mkv", &[PathBuf::from("track.m4a")], 900.0, 60.0);
        assert!(
            args.iter().position(|arg| arg == "-ss").unwrap()
                < args.iter().position(|arg| arg == "-i").unwrap()
        );
        assert!(args
            .iter()
            .any(|arg| arg == "asetpts=PTS-900/TB,aresample=async=1:first_pts=0,apad"));
    }

    use std::time::Duration;

    #[test]
    fn the_temp_sweep_takes_only_what_it_is_told_to() {
        let dir = std::env::temp_dir().join(format!("fc-sweep-test-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("flipperclipper-audio-1-2")).unwrap();
        std::fs::write(dir.join("flipperclipper-audio-1-2").join("track-0.m4a"), "x").unwrap();
        std::fs::write(dir.join("flipperclipper-proxy-abc.mp4"), "x").unwrap();
        std::fs::create_dir_all(dir.join("flipperclipper-audio-3-4")).unwrap();
        std::fs::write(dir.join("holiday.mp4"), "x").unwrap();
        sweep_temp(&dir, |name, _| name.starts_with("flipperclipper-audio-1-") || name.contains("proxy") || name == "holiday.mp4");
        let mut left: Vec<String> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        left.sort();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(left, ["flipperclipper-audio-3-4", "holiday.mp4"], "a file that is not the app's is never offered");
    }

    fn at(secs: u64) -> String {
        utc_stamp(UNIX_EPOCH + Duration::from_secs(secs))
    }

    #[test]
    fn the_stamp_is_utc_and_survives_leap_years() {
        assert_eq!(at(0), "1970-01-01T00:00:00Z");
        // 2000 is a leap year under the 400 rule the era arithmetic exists to get right.
        assert_eq!(at(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(at(1_700_000_000), "2023-11-14T22:13:20Z");
    }

    #[test]
    fn the_log_names_the_tier_and_the_reason_for_every_candidate() {
        let rows = vec![
            (
                "PATH",
                PathBuf::from("C:\\Windows\\System32\\ffmpeg.exe"),
                "no such file".to_string(),
            ),
            (
                "known dir",
                PathBuf::from("C:\\Links\\ffmpeg.exe"),
                "exit code: 3221225781".to_string(),
            ),
        ];
        let text = render_check_log("2026-08-17T09:00:00Z", "C:\\Windows\\System32", &rows);

        assert!(text.starts_with("FlipperClipper ffmpeg check - 2026-08-17T09:00:00Z\n"));
        assert!(text.contains("inherited PATH: C:\\Windows\\System32\n"));
        assert!(text.contains("  [PATH] C:\\Windows\\System32\\ffmpeg.exe -> no such file\n"));
        assert!(text.contains("  [known dir] C:\\Links\\ffmpeg.exe -> exit code: 3221225781\n"));
    }

    #[test]
    fn a_long_stderr_line_is_clipped_rather_than_dumped() {
        assert_eq!(clip_to("short", 160), "short");
        assert_eq!(clip_to("abcdef", 3), "abc...");
    }

    #[test]
    fn the_path_list_splits_the_way_windows_writes_it() {
        assert_eq!(
            split_path_list("C:\\a; \"C:\\b b\" ;;C:\\c"),
            vec![
                PathBuf::from("C:\\a"),
                PathBuf::from("C:\\b b"),
                PathBuf::from("C:\\c"),
            ]
        );
    }

    #[test]
    fn the_winget_links_dir_is_the_first_known_dir_tried() {
        if std::env::var_os("LOCALAPPDATA").is_none() {
            return;
        }
        let first = known_install_dirs()
            .into_iter()
            .next()
            .expect("a known dir");
        assert!(
            first.ends_with("Microsoft\\WinGet\\Links"),
            "{}",
            first.display()
        );
    }

    fn frame(path: &str, width: i64, height: i64, fps: f64) -> MediaInfo {
        MediaInfo {
            path: path.to_string(),
            duration: 5.0,
            width,
            height,
            fps,
            sample_aspect: 1.0,
            rotation: 0,
            has_audio: true,
            video_codec: "h264".to_string(),
            audio_codec: None,
            audio_tracks: Vec::new(),
            size_bytes: 0,
        }
    }

    #[test]
    fn the_timeline_frame_does_not_depend_on_clip_order() {
        let wide = frame("a.mp4", 1920, 1080, 60.0);
        let tall = frame("b.mp4", 1080, 1920, 30.0);
        let small = frame("c.mp4", 1280, 720, 30.0);
        assert!(bigger_frame(&wide, &tall) && !bigger_frame(&tall, &wide));
        assert!(bigger_frame(&tall, &small) && !bigger_frame(&small, &tall));
        let slower = frame("d.mp4", 1920, 1080, 30.0);
        assert!(bigger_frame(&wide, &slower) && !bigger_frame(&slower, &wide));
    }
}
