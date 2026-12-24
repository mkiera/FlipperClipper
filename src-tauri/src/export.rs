use std::collections::VecDeque;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};

use crate::export_output::{validate_destination, PendingOutput};
use crate::ffmpeg::{self, DistortFrom, DistortTo, Effects, ExportFormat, ExportJob, QualityPreset};
use crate::ramp;
use crate::settings::EncoderPreference;
use crate::{AppState, ExportSlot};

const EVENT_PROGRESS: &str = "export-progress";
const EVENT_DONE: &str = "export-done";
const EVENT_ERROR: &str = "export-error";

/// ffmpeg writes several hundred progress blocks a second on a hardware encoder.
const MIN_EMIT_INTERVAL: Duration = Duration::from_millis(50);

/// Enough for the real complaint; a thousand DTS warnings must not push it out.
const STDERR_TAIL_LINES: usize = 40;

/// Ordered by how much CPU they leave free. A missing GPU fails at run time rather than
/// being absent from `-encoders`, which is why each one is test-run.
const ENCODER_CANDIDATES: [&str; 3] = ["h264_nvenc", "h264_qsv", "h264_amf"];

/// The only thing keeping an arbitrary height out of a job that arrives over IPC.
pub(crate) const OUTPUT_HEIGHTS: [i64; 6] = [2160, 1440, 1080, 720, 480, 360];

/// Long enough for a caption or two lines of credits. drawtext draws every character whether
/// or not the frame is wide enough to hold them, so this only guards the temp file.
const TEXT_MAX_CHARS: usize = 500;

/// Tried in order. Arial is on every Windows install and is the family overlay.ts names in its
/// CSS, so the preview and the export are at least the same typeface at the same size.
const OVERLAY_FONTS: [&str; 3] = ["arial.ttf", "segoeui.ttf", "tahoma.ttf"];

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ExportProgress {
    percent: f64,
    speed: Option<f64>,
    eta_seconds: Option<f64>,
}

/// A poisoned lock here holds a process handle and two ids, none half-writable, so taking
/// the value out beats refusing to export until the app restarts.
fn lock_slot(slot: &Mutex<ExportSlot>) -> MutexGuard<'_, ExportSlot> {
    slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl ExportSlot {
    fn is_cancelled(&self, job: u64) -> bool {
        self.cancelled_jobs.contains(&job)
    }

    fn cancel(&mut self, job: u64) {
        self.cancelled_jobs.insert(job);
        if self.job == Some(job) {
            if let Some(child) = self.child.as_mut() {
                let _ = child.kill();
            }
        }
    }

    // Stored even when already cancelled, so the watcher reaps it and removes the temp file.
    fn attach(&mut self, job: u64, mut child: Child) {
        if self.is_cancelled(job) {
            let _ = child.kill();
        }
        self.child = Some(child);
    }
}

/// One export's hold on the slot, released on every return path including errors.
struct Claim {
    slot: Arc<Mutex<ExportSlot>>,
    job: u64,
    overlay_text: Option<PathBuf>,
    commands: Option<PathBuf>,
}

impl Claim {
    fn take(slot: &Arc<Mutex<ExportSlot>>, job: u64) -> Result<Self, String> {
        let mut guard = lock_slot(slot);
        if guard.closing {
            guard.cancelled_jobs.remove(&job);
            return Err("FlipperClipper is closing.".to_string());
        }
        // Two ffmpegs on one output write a corrupt file and neither of them reports an error.
        if guard.job.is_some() {
            guard.cancelled_jobs.remove(&job);
            return Err("An export is already running. Cancel it first.".to_string());
        }
        guard.job = Some(job);
        Ok(Self {
            slot: Arc::clone(slot),
            job,
            overlay_text: None,
            commands: None,
        })
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        // ffmpeg has read all of it by now, and the words are the user's.
        if let Some(path) = self.overlay_text.take() {
            let _ = std::fs::remove_file(path);
        }
        if let Some(path) = self.commands.take() {
            let _ = std::fs::remove_file(path);
        }
        let mut slot = lock_slot(&self.slot);
        slot.cancelled_jobs.remove(&self.job);
        if slot.job == Some(self.job) {
            slot.job = None;
        }
    }
}

#[tauri::command(async)]
pub fn detect_encoder(app: AppHandle) -> String {
    // "Force software" is usually picked because the probes hang or wake a discrete GPU.
    if crate::settings::load(&app).encoder != EncoderPreference::Auto {
        return "libx264".to_string();
    }
    resolve_encoder(&app.state::<AppState>())
}

pub fn resolve_encoder(state: &AppState) -> String {
    {
        let cached = state
            .encoder
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(name) = cached.as_ref() {
            return name.clone();
        }
    }

    // Not cached when nothing validated: FFmpeg may not be reachable yet at startup.
    let Some(picked) = ENCODER_CANDIDATES.iter().find(|name| test_encode(name)) else {
        return "libx264".to_string();
    };
    let picked = picked.to_string();

    let mut cached = state
        .encoder
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *cached = Some(picked.clone());
    picked
}

/// h264_nvenc is compiled into every full build whether or not the machine has the card,
/// so `-encoders` would list it and the real export would fail on the missing DLL.
fn test_encode(encoder: &str) -> bool {
    ffmpeg::hidden_command("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "nullsrc=s=256x144",
            "-frames:v",
            "1",
            "-c:v",
            encoder,
            "-f",
            "null",
            "-",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

/// Where ffmpeg is run from when there is a text overlay, holding nothing but the overlay
/// text. build_args names that file relative to this folder rather than by path, because a
/// filtergraph path has to be quoted and a quoted one cannot express an apostrophe - which a
/// Windows user name is allowed to contain. One folder per process, reused across exports.
fn overlay_dir() -> Result<PathBuf, String> {
    let dir = overlay_dir_path();
    std::fs::create_dir_all(&dir)
        .map_err(|_| "Windows would not let FlipperClipper write to the temp folder.".to_string())?;
    Ok(dir)
}

fn overlay_dir_path() -> PathBuf {
    std::env::temp_dir().join(format!("flipperclipper-overlay-{}", std::process::id()))
}

fn overlay_font() -> Option<PathBuf> {
    let root = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".to_string());
    let fonts = Path::new(&root).join("Fonts");
    OVERLAY_FONTS
        .iter()
        .map(|name| fonts.join(name))
        .find(|path| path.is_file())
}

/// Everything the text overlay needs on disk, settled before a frame is encoded: refusing now
/// costs a second, refusing at the end of a long export costs the whole export.
fn prepare_overlay(text: &str) -> Result<(PathBuf, PathBuf), String> {
    if !ffmpeg::has_filter("drawtext") {
        return Err(
            "This copy of FFmpeg was built without text support, so the overlay cannot be drawn. Switch the text overlay off, or install a full FFmpeg build."
                .to_string(),
        );
    }
    let font =
        overlay_font().ok_or_else(|| "No font could be found to draw the text with.".to_string())?;
    let dir = overlay_dir()?;
    std::fs::write(dir.join(ffmpeg::OVERLAY_TEXT_FILE), text.as_bytes())
        .map_err(|_| "The overlay text could not be written to a temporary file.".to_string())?;
    Ok((dir, font))
}

#[tauri::command(async)]
pub fn start_export(app: AppHandle, job: ExportJob, job_id: u64) -> Result<(), String> {
    validate(&job)?;

    let state = app.state::<AppState>();
    let slot_arc = Arc::clone(&state.export);
    let mut claim = Claim::take(&slot_arc, job_id)?;

    // The job carries what the user asked for, not what is in the file. Without this probe a
    // clip recorded with the mic off fails on "Stream map '0:a:0' matches no streams".
    // A timeline of clips is described as one source: the largest clip's frame, and the most
    // audio tracks any clip has.
    let (clips, info) = if job.clips.is_empty() {
        (None, crate::sysutil::probe_media(&job.input)?)
    } else {
        let (clips, info) = crate::sysutil::plan_clips(&job.clips)?;
        (Some(clips), info)
    };
    validate_audio_tracks(&job, info.audio_tracks.len())?;
    if is_audio_format(&job.format) && !info.has_audio {
        return Err("This video has no audio track to export.".to_string());
    }
    // Only the h264 containers read the encoder, and resolving it test-runs an ffmpeg per candidate.
    let hardware_allowed = crate::settings::load(&app).encoder == EncoderPreference::Auto;
    let encoder = if hardware_allowed
        && matches!(
            job.format,
            ExportFormat::Mp4 | ExportFormat::Mov | ExportFormat::Mkv
        ) {
        resolve_encoder(&state)
    } else {
        "libx264".to_string()
    };
    let encoder = ffmpeg::encoder_for(&job, &encoder, info.has_audio, info.width, info.height, info.fps);
    let overlay = match job.effects.text.as_ref() {
        Some(text) => Some(prepare_overlay(&text.text)?),
        None => None,
    };
    claim.overlay_text = overlay
        .as_ref()
        .map(|(dir, _)| dir.join(ffmpeg::OVERLAY_TEXT_FILE));

    let commands = match ffmpeg::filter_commands(&job, info.width, info.height, info.fps) {
        Some(text) => {
            let dir = overlay_dir()?;
            let path = dir.join(ffmpeg::COMMANDS_FILE);
            std::fs::write(&path, text.as_bytes()).map_err(|_| {
                "The keyframes could not be written to a temporary file.".to_string()
            })?;
            claim.commands = Some(path);
            Some(dir)
        }
        None => None,
    };

    let mut encoding_job = job.clone();
    let (mut command, pending_output) = prepare_export(
        &mut encoding_job,
        encoder,
        &info,
        overlay.as_ref(),
        commands.as_deref(),
        clips.as_deref(),
    )?;

    // The probe and the encoder test runs above can take seconds, and Cancel is live throughout.
    if lock_slot(&slot_arc).is_cancelled(job_id) {
        return Ok(());
    }

    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| {
            "FFmpeg could not be started. It may have been uninstalled or removed from PATH."
                .to_string()
        })?;

    let (stdout, stderr) = match (child.stdout.take(), child.stderr.take()) {
        (Some(out), Some(err)) => (out, err),
        _ => {
            let _ = child.kill();
            let _ = child.wait();
            return Err("FFmpeg started but FlipperClipper could not read from it.".to_string());
        }
    };

    lock_slot(&slot_arc).attach(job_id, child);

    let stderr_reader = std::thread::spawn(move || collect_stderr_tail(stderr));

    let total = ffmpeg::output_duration(&job);
    let output_path = job.output.clone();
    let watcher_app = app.clone();
    let watcher_slot = Arc::clone(&slot_arc);

    std::thread::spawn(move || {
        read_progress(&watcher_app, stdout, total);

        let tail = stderr_reader.join().unwrap_or_default();

        let (child, cancelled) = {
            let mut slot = lock_slot(&watcher_slot);
            (slot.child.take(), slot.is_cancelled(job_id))
        };
        // Reaped even when cancelled, or the killed ffmpeg lingers as a zombie.
        let status = child.map(|mut child| child.wait());

        let outcome = finish_export(pending_output, status, cancelled, &tail);
        // Released before the UI hears, or an Export clicked on the toast finds the slot taken.
        drop(claim);
        match outcome {
            Ok(true) => {
                let _ = watcher_app.emit(EVENT_DONE, output_path);
            }
            Ok(false) => {}
            Err(failure) => {
                let _ = watcher_app.emit(EVENT_ERROR, failure);
            }
        }
    });

    Ok(())
}

fn prepare_export(
    job: &mut ExportJob,
    encoder: &str,
    info: &ffmpeg::MediaInfo,
    overlay: Option<&(PathBuf, PathBuf)>,
    work_dir: Option<&Path>,
    clips: Option<&[crate::sequence::PlannedClip]>,
) -> Result<(Command, PendingOutput), String> {
    let pending_output = PendingOutput::new(job)?;
    let args = ffmpeg::build_args_with_clips(
        job,
        encoder,
        info.has_audio,
        info.width,
        info.height,
        info.fps,
        overlay.map(|(_, font)| font.as_path()),
        clips,
    );
    if !fits_command_line(&args) {
        return Err(if clips.is_some() {
            "This edit is too long to export in one go. Remove some clips or keyframes and try again.".to_string()
        } else {
            "This edit has too many keyframes to export. Remove some and try again.".to_string()
        });
    }
    let mut command = ffmpeg::hidden_command("ffmpeg");
    command.args(&args);
    // The overlay text and the redaction commands are named relative to this directory. Both
    // live in overlay_dir(), so either one's folder serves for both.
    if let Some(dir) = overlay.map(|(dir, _)| dir.as_path()).or(work_dir) {
        command.current_dir(dir);
    }
    Ok((command, pending_output))
}

/// Windows refuses a command line past 32,767 characters before ffmpeg starts. Each argument
/// may be quoted and is followed by a space, and the rest leaves room for ffmpeg's path.
fn fits_command_line(args: &[String]) -> bool {
    args.iter().map(|a| a.len() + 3).sum::<usize>() <= 32_000
}

fn finish_export(
    mut output: PendingOutput,
    status: Option<std::io::Result<ExitStatus>>,
    cancelled: bool,
    tail: &VecDeque<String>,
) -> Result<bool, ExportFailure> {
    if cancelled {
        output.discard();
        return Ok(false);
    }
    let message = match status {
        Some(Ok(status)) if status.success() => match output.publish() {
            Ok(()) => return Ok(true),
            // The encode is complete, so it is kept where it is rather than thrown away.
            Err(message) => {
                let kept = output.keep();
                let message = match kept.as_ref().and_then(|path| path.file_name()) {
                    Some(name) => format!(
                        "{message} The new export was kept in the same folder as {}.",
                        name.to_string_lossy()
                    ),
                    None => message,
                };
                return Err(ExportFailure::new(message, tail, false));
            }
        },
        Some(Ok(_)) => explain_failure(tail),
        _ => "FFmpeg stopped unexpectedly and the export did not finish.".to_string(),
    };
    Err(ExportFailure::new(message, tail, output.discard()))
}

/// What a failed export tells the UI.
///
/// The message is the one line worth putting in a toast; `detail` is the tail ffmpeg actually
/// printed, which goes to the debug panel and is what a report needs. Sending only the
/// message throws away the one thing that explains an unfamiliar failure.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportFailure {
    pub message: String,
    pub detail: String,
    // Cleanup refers only to this export's temporary file.
    pub cleaned_up: bool,
}

impl ExportFailure {
    fn new(message: String, tail: &VecDeque<String>, cleaned_up: bool) -> Self {
        Self {
            message,
            detail: tail.iter().cloned().collect::<Vec<_>>().join("
"),
            cleaned_up,
        }
    }
}

#[tauri::command]
pub fn cancel_export(app: AppHandle, job_id: u64) {
    lock_slot(&app.state::<AppState>().export).cancel(job_id);
}

/// Stops any export and returns once its watcher has removed the part-written file, or after
/// `limit`. The process exits as soon as the last window is gone, which ends the watcher
/// thread wherever it has got to. True when the slot emptied in time.
pub fn close_export(slot: &Mutex<ExportSlot>, limit: Duration) -> bool {
    {
        let mut slot = lock_slot(slot);
        slot.closing = true;
        if let Some(job) = slot.job {
            slot.cancel(job);
        }
    }
    let deadline = Instant::now() + limit;
    let idle = loop {
        if lock_slot(slot).job.is_none() {
            break true;
        }
        if Instant::now() >= deadline {
            break false;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let _ = std::fs::remove_dir_all(overlay_dir_path());
    idle
}

/// Matched here rather than imported, so a new container fails to compile in this match
/// instead of silently defaulting to video.
fn is_audio_format(format: &ExportFormat) -> bool {
    match format {
        ExportFormat::Mp3
        | ExportFormat::M4a
        | ExportFormat::Wav
        | ExportFormat::Flac
        | ExportFormat::Ogg
        | ExportFormat::Opus => true,
        ExportFormat::Mp4
        | ExportFormat::Mkv
        | ExportFormat::Mov
        | ExportFormat::Webm
        | ExportFormat::Gif => false,
    }
}

fn validate(job: &ExportJob) -> Result<(), String> {
    if !job.in_point.is_finite() || !job.out_point.is_finite() {
        return Err("The trim points are not valid numbers.".to_string());
    }
    if job.in_point < 0.0 {
        return Err("The in point is before the start of the clip.".to_string());
    }
    if job.out_point <= job.in_point {
        return Err("The trim range is empty. Move the out point after the in point.".to_string());
    }
    // Wider than the slider on purpose: the number input goes to 0.05..20.
    if !job.speed.is_finite() || !(0.05..=20.0).contains(&job.speed) {
        return Err("Speed has to be between 0.05x and 20x.".to_string());
    }
    if !job.volume.is_finite() || !(0.0..=10.0).contains(&job.volume) {
        return Err("Volume has to be between 0% and 1000%.".to_string());
    }
    if job.audio_tracks.len() > 6 {
        return Err("An export can use at most 6 audio tracks.".to_string());
    }
    let mut audio_indexes = std::collections::HashSet::new();
    for track in &job.audio_tracks {
        if track.index >= 6 {
            return Err("Audio track indexes have to be between 0 and 5.".to_string());
        }
        if !audio_indexes.insert(track.index) {
            return Err("Each audio track can only be included once.".to_string());
        }
        if !track.volume.is_finite() || !(0.0..=10.0).contains(&track.volume) {
            return Err("Audio track volume has to be between 0% and 1000%.".to_string());
        }
    }

    if matches!(job.quality, QualityPreset::Fit) {
        // gif's size is a function of its content, and wav/flac encode every sample at full fidelity.
        if matches!(job.format, ExportFormat::Gif) {
            return Err("A GIF cannot be fitted under a size target.".to_string());
        }
        if matches!(job.format, ExportFormat::Wav | ExportFormat::Flac) {
            return Err("WAV and FLAC cannot be fitted under a size target.".to_string());
        }
        match job.target_mb {
            Some(mb) if mb.is_finite() && (0.5..=10_000.0).contains(&mb) => {}
            _ => {
                return Err("The target size has to be between 0.5 and 10000 MB.".to_string());
            }
        }
    }

    if let Some(height) = job.output_height {
        if !OUTPUT_HEIGHTS.contains(&height) {
            return Err(
                "The output size has to be 2160, 1440, 1080, 720, 480 or 360.".to_string(),
            );
        }
    }
    if let Some(kbps) = job.video_kbps {
        if !(50..=200_000).contains(&kbps) {
            return Err("The video bitrate has to be between 50 and 200000 kbps.".to_string());
        }
        if matches!(job.quality, QualityPreset::Fit) {
            return Err(
                "A size target works out its own bitrate, so it cannot be given one as well."
                    .to_string(),
            );
        }
    }

    if job.mute && is_audio_format(&job.format) {
        return Err("A muted audio export would be silence.".to_string());
    }
    if is_audio_format(&job.format)
        && !job.audio_tracks.is_empty()
        && job.audio_tracks.iter().all(|track| track.mute)
    {
        return Err("An audio export needs at least one unmuted track.".to_string());
    }

    validate_effects(&job.effects)?;
    validate_ramp(job)?;

    // A job arrives over IPC, so the UI greying these combinations out is not a guarantee.
    if job.lossless
        && (job.reverse
            || (job.speed - 1.0).abs() > 1e-9
            || ramp::has_ramp(&job.ramp)
            || job.normalize
            || job.volume != 1.0
            || job
                .audio_tracks
                .iter()
                .any(|track| track.mute || (track.volume - 1.0).abs() > 1e-9)
            || job.effects.any()
            || is_audio_format(&job.format)
            || matches!(job.format, ExportFormat::Gif))
    {
        return Err(
            "A lossless export copies the video as it is, so it cannot reverse, change the speed, apply an effect, change or normalise the volume, or change to an audio or GIF format.".to_string(),
        );
    }
    if !Path::new(&job.input).is_file() {
        return Err("The source video is no longer there. It may have been moved or deleted."
            .to_string());
    }

    validate_destination(Path::new(&job.input), Path::new(&job.output))?;

    if !job.clips.is_empty() {
        crate::sequence::validate_clips(&job.clips)?;
        if job.lossless {
            return Err("Joining clips re-encodes them, so a timeline of clips cannot be exported losslessly.".to_string());
        }
        for clip in &job.clips {
            validate_destination(Path::new(&clip.path), Path::new(&job.output))?;
        }
    }

    match Path::new(&job.output).parent() {
        None => return Err("The export path is not a file path.".to_string()),
        Some(dir) if dir.as_os_str().is_empty() => {}
        Some(dir) if !dir.is_dir() => {
            return Err(format!(
                "The folder for the exported file does not exist: {}",
                dir.display()
            ))
        }
        Some(_) => {}
    }

    if let Some(crop) = job.crop {
        // A negative origin is the ordinary result of dragging past an edge, and build_args trims
        // the rectangle back inside the frame.
        if crop.w <= 0 || crop.h <= 0 {
            return Err("The crop rectangle is empty.".to_string());
        }
    }

    if let Some(lens) = job.lens {
        let finite = [
            lens.cx, lens.cy, lens.r, lens.lens_fov, lens.in_h_fov, lens.in_v_fov, lens.yaw, lens.pitch,
            lens.roll, lens.h_fov, lens.v_fov,
        ]
        .iter()
        .all(|v| v.is_finite());
        if !finite {
            return Err("The Distortion settings are not usable.".to_string());
        }
        if lens.from == DistortFrom::Fisheye && (lens.r < 1.0 || !(1.0..=360.0).contains(&lens.lens_fov)) {
            return Err("The fisheye lens circle is not usable.".to_string());
        }
        if lens.from == DistortFrom::Normal
            && (!(1.0..180.0).contains(&lens.in_h_fov) || !(1.0..180.0).contains(&lens.in_v_fov))
        {
            return Err("The source's field must be between 1 and 179 degrees.".to_string());
        }
        // A normal view's tangent plane cannot reach 180 degrees; the curved views go round.
        let most = if lens.to == DistortTo::Normal { 179.9 } else { 360.0 };
        if !(1.0..=most).contains(&lens.h_fov) || !(1.0..=most).contains(&lens.v_fov) {
            return Err("The Distortion view's field is out of range.".to_string());
        }
    }

    Ok(())
}

fn validate_audio_tracks(job: &ExportJob, available: usize) -> Result<(), String> {
    if let Some(track) = job
        .audio_tracks
        .iter()
        .find(|track| track.index >= available)
    {
        return Err(format!(
            "Audio track {} is not present in this media file.",
            track.index + 1
        ));
    }
    Ok(())
}

/// The bounds the sliders travel between, restated because a job arrives over IPC and a
/// greyed-out control is not a guarantee. Every dial is optional; None is switched off.
/// The speed curve, which is the one input that arrives as a list rather than a number. The
/// points are bounded the way the slider is, and the effective speed - the slider with the
/// curve folded in - is bounded the same way, so no combination of the two escapes the range
/// the app says it works over.
fn validate_ramp(job: &ExportJob) -> Result<(), String> {
    if job.ramp.is_empty() {
        return Ok(());
    }
    if job.ramp.len() > ramp::MAX_POINTS {
        return Err(format!(
            "A speed curve can hold at most {} points.",
            ramp::MAX_POINTS
        ));
    }

    let mut previous = f64::NEG_INFINITY;
    for point in &job.ramp {
        if !point.t.is_finite() || point.t < 0.0 {
            return Err("A speed curve point sits outside the clip.".to_string());
        }
        if !point.speed.is_finite()
            || !(ramp::RAMP_MIN..=ramp::RAMP_MAX).contains(&point.speed)
        {
            return Err("Every speed curve point has to be between 0.05x and 20x.".to_string());
        }
        // Two points at one instant would make two speeds true at once, and the segment
        // between them integrates to nothing the expression can express.
        if point.t < previous + ramp::RAMP_EPSILON {
            return Err("The speed curve points have to be in order and apart.".to_string());
        }
        previous = point.t;
    }

    let segments = ramp::segments(&job.ramp, job.speed, job.in_point, job.out_point);
    let Some((lo, hi)) = ramp::speed_bounds(&segments) else {
        return Ok(());
    };
    if !(ramp::RAMP_MIN..=ramp::RAMP_MAX).contains(&lo)
        || !(ramp::RAMP_MIN..=ramp::RAMP_MAX).contains(&hi)
    {
        return Err(
            "The speed slider and the curve together take the clip outside 0.05x to 20x."
                .to_string(),
        );
    }
    // Only atempo has a span it cannot follow. It carries the curve on one driven stage that
    // takes up to 100 and starts at ramp::AUDIO_DRIVEN_FLOOR rather than 1, leaving forty-fold
    // for the curve; past that the chain would have to change shape mid-clip. rubberband takes
    // the whole range in one stage, so a build that has it has no limit to report.
    if !job.mute && !ffmpeg::surely_has_filter("rubberband") && hi / lo > ramp::MAX_AUDIO_SPAN {
        return Err(format!(
            "A speed curve this wide cannot carry its audio. Keep the fastest point within {}x of the slowest, or mute the clip.",
            ramp::MAX_AUDIO_SPAN as i64
        ));
    }
    Ok(())
}

/// The most redactions the frontend allows. Each is a full-frame pass, so the count bounds the
/// export's cost.
const REDACT_MAX_ITEMS: usize = 8;

fn validate_effects(fx: &Effects) -> Result<(), String> {
    bounded(fx.brightness, 0.2, 2.0, "Brightness")?;
    bounded(fx.contrast, 0.2, 3.0, "Contrast")?;
    bounded(fx.saturation, 0.0, 3.0, "Saturation")?;
    bounded(fx.hue, -180.0, 180.0, "The hue shift")?;
    bounded(fx.blur, 0.5, 50.0, "Blur")?;
    bounded(fx.vignette, 0.0, 1.0, "The vignette")?;
    bounded(fx.fade_in, 0.0, 60.0, "The fade in")?;
    bounded(fx.fade_out, 0.0, 60.0, "The fade out")?;

    if fx.redact.len() > REDACT_MAX_ITEMS {
        return Err(format!("An export can use at most {REDACT_MAX_ITEMS} redactions."));
    }
    for redact in &fx.redact {
        bounded(Some(redact.strength), 2.0, 100.0, "The redact strength")?;
        if redact.keys.is_empty() {
            return Err("A redaction needs at least one keyframe.".to_string());
        }
        for k in &redact.keys {
            let inside = [k.t, k.x, k.y, k.w, k.h].iter().all(|v| v.is_finite())
                && k.t >= 0.0
                && k.x >= 0.0
                && k.y >= 0.0
                && k.w > 0.0
                && k.h > 0.0
                && k.x + k.w <= 1.0 + 1e-9
                && k.y + k.h <= 1.0 + 1e-9;
            if !inside {
                return Err("The redacted region has to sit inside the frame.".to_string());
            }
        }
    }

    let k = &fx.keys;
    for (keys, low, high, name) in [
        (&k.brightness, 0.2, 2.0, "Brightness"),
        (&k.contrast, 0.2, 3.0, "Contrast"),
        (&k.saturation, 0.0, 3.0, "Saturation"),
        (&k.hue, -180.0, 180.0, "The hue shift"),
        (&k.blur, 0.5, 50.0, "Blur"),
        (&k.vignette, 0.0, 1.0, "The vignette"),
        (&k.text, 0.0, 1.0, "The text opacity"),
    ] {
        for key in keys {
            if !key.t.is_finite() || key.t < 0.0 {
                return Err("A keyframe has to sit on the clip's timeline.".to_string());
            }
            bounded(Some(key.v), low, high, name)?;
        }
    }

    if let Some(text) = fx.text.as_ref() {
        if text.text.trim().is_empty() {
            return Err("The text overlay has nothing to draw.".to_string());
        }
        if text.text.chars().count() > TEXT_MAX_CHARS {
            return Err(format!(
                "The overlay text is longer than {TEXT_MAX_CHARS} characters."
            ));
        }
        bounded(Some(text.size), 0.02, 0.3, "The text size")?;
        bounded(Some(text.opacity), 0.0, 1.0, "The text opacity")?;
    }
    Ok(())
}

fn bounded(value: Option<f64>, low: f64, high: f64, name: &str) -> Result<(), String> {
    match value {
        None => Ok(()),
        Some(v) if v.is_finite() && (low..=high).contains(&v) => Ok(()),
        Some(_) => Err(format!("{name} has to be between {low} and {high}.")),
    }
}

fn read_progress<R: std::io::Read>(app: &AppHandle, stdout: R, total: f64) {
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    let mut last_emit: Option<Instant> = None;
    let mut out_seconds = 0.0f64;
    let mut speed: Option<f64> = None;
    // Some builds report only `out_time`; once a microsecond key has been seen the text one is ignored.
    let mut micros_seen = false;

    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }

        let Some((key, value)) = line.trim().split_once('=') else {
            continue;
        };

        match key {
            // Both keys carry microseconds - `out_time_ms` being microseconds is a quirk of the progress writer.
            "out_time_us" | "out_time_ms" => {
                if let Ok(micros) = value.parse::<f64>() {
                    out_seconds = micros / 1_000_000.0;
                    micros_seen = true;
                }
            }
            "out_time" => {
                if !micros_seen {
                    if let Some(seconds) = parse_timestamp(value) {
                        out_seconds = seconds;
                    }
                }
            }
            "speed" => {
                speed = value.trim().trim_end_matches('x').parse::<f64>().ok();
            }
            // Every progress block is terminated by this key, so it is where the values belong together.
            "progress" => {
                let ended = value.trim() == "end";
                if !ended {
                    if let Some(previous) = last_emit {
                        if previous.elapsed() < MIN_EMIT_INTERVAL {
                            continue;
                        }
                    }
                }
                last_emit = Some(Instant::now());

                let percent = if ended {
                    1.0
                } else if total > 0.0 {
                    (out_seconds / total).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let eta_seconds = match speed {
                    _ if ended => Some(0.0),
                    Some(rate) if rate > 0.0 => Some((total - out_seconds).max(0.0) / rate),
                    _ => None,
                };

                let _ = app.emit(
                    EVENT_PROGRESS,
                    ExportProgress {
                        percent,
                        speed,
                        eta_seconds,
                    },
                );
            }
            _ => {}
        }
    }
}

/// "00:01:02.345678" -> 62.345678, and the "N/A" before the first frame by failing to parse.
fn parse_timestamp(value: &str) -> Option<f64> {
    let mut seconds = 0.0f64;
    for part in value.trim().split(':') {
        seconds = seconds * 60.0 + part.parse::<f64>().ok()?;
    }
    Some(seconds)
}

fn collect_stderr_tail<R: std::io::Read>(stderr: R) -> VecDeque<String> {
    let mut tail: VecDeque<String> = VecDeque::with_capacity(STDERR_TAIL_LINES);
    let mut reader = BufReader::new(stderr);
    let mut bytes = Vec::new();
    loop {
        bytes.clear();
        match reader.read_until(b'\n', &mut bytes) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        // Metadata in Latin-1, or a line ffmpeg cut mid-character, is not UTF-8.
        let line = String::from_utf8_lossy(&bytes)
            .trim_end_matches(['\r', '\n'])
            .to_string();
        // Stored raw: the leading whitespace is what tells ffmpeg's indented metadata dump apart
        // from a real error message.
        if line.trim().is_empty() {
            continue;
        }
        if tail.len() == STDERR_TAIL_LINES {
            tail.pop_front();
        }
        tail.push_back(line);
    }
    tail
}

/// The last line is usually the real complaint, but "Conversion failed!" is the last line of
/// most failures and says nothing, so three are kept.
fn explain_failure(tail: &VecDeque<String>) -> String {
    let inventory = |line: &&String| {
        let line = line.as_str();
        // Everything ffmpeg indents is part of the stream inventory it prints on the way in.
        !(line.starts_with(char::is_whitespace)
            || line.starts_with("ffmpeg version")
            || line.starts_with("built with")
            || line.starts_with("configuration:")
            || line.starts_with("lib")
            || line.starts_with("Input #")
            || line.starts_with("Output #")
            || line.starts_with("Stream #")
            || line.starts_with("Stream mapping:")
            || line.starts_with("Metadata:")
            || line.starts_with("Duration:")
            || line.starts_with("frame=")
            || line.starts_with("Press ["))
    };

    let mut picked: Vec<&str> = tail
        .iter()
        .rev()
        .filter(inventory)
        .take(3)
        .map(|line| line.trim())
        .collect();
    picked.reverse();

    if picked.is_empty() {
        return "FFmpeg failed without saying why. The source file may be damaged.".to_string();
    }
    picked.join("\n")
}

#[cfg(test)]
#[path = "export_output_tests.rs"]
mod output_tests;

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn job() -> ExportJob {
        ExportJob {
            input: "C:\\clips\\a.mp4".to_string(),
            output: "C:\\clips\\b.mp4".to_string(),
            in_point: 0.0,
            out_point: 10.0,
            speed: 1.0,
            ramp: Vec::new(),
            orientation: ffmpeg::Orientation::default(),
            crop: None,
            lens: None,
            mute: false,
            reverse: false,
            normalize: false,
            volume: 1.0,
            audio_tracks: Vec::new(),
            format: ExportFormat::Mp4,
            quality: QualityPreset::Balanced,
            target_mb: None,
            lossless: false,
            output_height: None,
            video_kbps: None,
            effects: Effects::default(),
            clips: Vec::new(),
        }
    }

    fn empty_slot() -> Arc<Mutex<ExportSlot>> {
        Arc::new(Mutex::new(ExportSlot {
            child: None,
            job: None,
            cancelled_jobs: Default::default(),
            closing: false,
        }))
    }

    fn long_running_child() -> Child {
        Command::new("ping")
            .args(["-n", "60", "127.0.0.1"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap()
    }

    fn exits_within(child: &mut Child, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        while Instant::now() < deadline {
            if child.try_wait().unwrap().is_some() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = child.kill();
        let _ = child.wait();
        false
    }

    #[test]
    fn a_cancel_before_ffmpeg_is_stored_still_stops_that_export() {
        let slot = empty_slot();
        let claim = Claim::take(&slot, 7).unwrap();
        // Lands while start_export is still probing, before any child exists.
        lock_slot(&slot).cancel(7);
        assert!(lock_slot(&slot).is_cancelled(7));

        lock_slot(&slot).attach(7, long_running_child());
        assert!(lock_slot(&slot).is_cancelled(7), "storing the child reset the cancel");
        let mut child = lock_slot(&slot).child.take().unwrap();
        assert!(exits_within(&mut child, Duration::from_secs(5)), "the child was not killed");

        assert!(Claim::take(&slot, 8).is_err(), "a second export started beside the first");
        drop(claim);
        let _next = Claim::take(&slot, 8).unwrap();
        assert!(!lock_slot(&slot).is_cancelled(8), "the next export inherited the cancel");
    }

    #[test]
    fn a_cancel_that_lands_before_the_claim_is_kept() {
        let slot = empty_slot();
        lock_slot(&slot).cancel(3);
        let _claim = Claim::take(&slot, 3).unwrap();
        assert!(lock_slot(&slot).is_cancelled(3));
    }

    #[test]
    fn a_cancel_for_a_rejected_export_keeps_the_running_one_cancelled() {
        let slot = empty_slot();
        let _running = Claim::take(&slot, 10).unwrap();
        lock_slot(&slot).cancel(10);
        // The UI cancels the next export before its start reaches the backend and is turned away.
        lock_slot(&slot).cancel(11);
        assert!(Claim::take(&slot, 11).is_err());
        assert!(lock_slot(&slot).is_cancelled(10), "a later cancel undid the first one");
        assert!(!lock_slot(&slot).is_cancelled(11), "the rejected export left its cancel behind");
    }

    #[test]
    fn a_cancel_for_an_earlier_export_does_not_stop_the_current_one() {
        let slot = empty_slot();
        lock_slot(&slot).cancel(1);
        let _claim = Claim::take(&slot, 2).unwrap();
        lock_slot(&slot).attach(2, long_running_child());
        let mut child = lock_slot(&slot).child.take().unwrap();
        assert!(!exits_within(&mut child, Duration::from_millis(300)));
    }

    #[test]
    fn closing_waits_until_the_cancelled_export_has_removed_its_temp_file() {
        let slot = empty_slot();
        let dir = tempfile::tempdir().unwrap();
        let partial = dir.path().join(".flipperclipper-export-test.mp4");
        std::fs::write(&partial, b"part-written").unwrap();
        let claim = Claim::take(&slot, 5).unwrap();
        lock_slot(&slot).attach(5, long_running_child());

        // Does what the real watcher does after ffmpeg's pipes close: reap, clean up, release.
        let watcher_slot = Arc::clone(&slot);
        let watcher_partial = partial.clone();
        let watcher = std::thread::spawn(move || {
            loop {
                let exited = lock_slot(&watcher_slot)
                    .child
                    .as_mut()
                    .is_some_and(|child| child.try_wait().unwrap().is_some());
                if exited {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let _ = lock_slot(&watcher_slot).child.take().map(|mut child| child.wait());
            std::thread::sleep(Duration::from_millis(200));
            std::fs::remove_file(watcher_partial).unwrap();
            drop(claim);
        });

        std::fs::write(overlay_dir().unwrap().join(ffmpeg::OVERLAY_TEXT_FILE), b"words").unwrap();

        assert!(close_export(&slot, Duration::from_secs(10)));
        assert!(!partial.exists(), "the window closed before the temp file was removed");
        assert!(!overlay_dir_path().exists(), "the overlay text outlived the app");
        assert!(Claim::take(&slot, 6).is_err(), "an export started while closing");
        watcher.join().unwrap();
    }

    #[test]
    fn stderr_after_a_line_that_is_not_utf8_is_still_collected() {
        let stderr: &[u8] =
            b"  title           : Caf\xe9 replay\r\nUnknown encoder 'nope'\r\nConversion failed!\n";
        let tail = collect_stderr_tail(stderr);
        assert_eq!(tail.len(), 3);
        assert_eq!(tail[0], "  title           : Caf\u{fffd} replay");
        assert_eq!(tail[1], "Unknown encoder 'nope'");
        assert_eq!(explain_failure(&tail), "Unknown encoder 'nope'\nConversion failed!");
    }

    #[test]
    fn only_the_offered_output_sizes_are_accepted() {
        for height in [2160, 1440, 1080, 720, 480, 360] {
            let mut j = job();
            j.output_height = Some(height);
            assert_ne!(
                validate(&j).unwrap_err(),
                "The output size has to be 2160, 1440, 1080, 720, 480 or 360."
            );
        }
        for height in [1081, 0, -720, 4320] {
            let mut j = job();
            j.output_height = Some(height);
            assert_eq!(
                validate(&j).unwrap_err(),
                "The output size has to be 2160, 1440, 1080, 720, 480 or 360."
            );
        }
    }

    #[test]
    fn the_volume_reaches_past_the_slider_but_not_past_the_validator() {
        // The slider stops at 200%; a barely-audible source needs more than that, and the
        // typed field is what reaches it.
        for volume in [0.0, 1.0, 2.5, 10.0] {
            let mut j = job();
            j.volume = volume;
            assert_ne!(
                validate(&j).unwrap_err(),
                "Volume has to be between 0% and 1000%."
            );
        }
        for volume in [-0.1, 10.1, f64::NAN, f64::INFINITY] {
            let mut j = job();
            j.volume = volume;
            assert_eq!(
                validate(&j).unwrap_err(),
                "Volume has to be between 0% and 1000%."
            );
        }
    }

    #[test]
    fn audio_track_edits_validate_count_indexes_uniqueness_and_volume() {
        let mut j = job();
        j.input = std::env::current_exe().unwrap().to_string_lossy().into_owned();
        j.output = std::env::temp_dir()
            .join("audio-track-validation.mp4")
            .to_string_lossy()
            .into_owned();
        j.audio_tracks = (0..6)
            .map(|index| ffmpeg::AudioTrackEdit { index, volume: 1.0, mute: false })
            .collect();
        assert!(validate(&j).is_ok());
        assert!(validate_audio_tracks(&j, 6).is_ok());

        j.audio_tracks.push(ffmpeg::AudioTrackEdit { index: 0, volume: 1.0, mute: false });
        assert!(validate(&j).unwrap_err().contains("at most 6"));
        j.audio_tracks.truncate(2);
        j.audio_tracks[1].index = 0;
        assert!(validate(&j).unwrap_err().contains("only be included once"));
        j.audio_tracks[1].index = 5;
        j.audio_tracks[1].volume = 10.1;
        assert!(validate(&j).unwrap_err().contains("track volume"));
        j.audio_tracks[1].volume = 1.0;
        assert!(validate_audio_tracks(&j, 2).unwrap_err().contains("not present"));
    }

    #[test]
    fn an_audio_export_rejects_six_muted_tracks() {
        let mut j = job();
        j.format = ExportFormat::Mp3;
        j.audio_tracks = (0..6)
            .map(|index| ffmpeg::AudioTrackEdit { index, volume: 1.0, mute: true })
            .collect();
        assert!(validate(&j).unwrap_err().contains("at least one unmuted"));
    }

    #[test]
    fn the_explicit_bitrate_is_bounded() {
        for kbps in [49, 0, -1, 200_001] {
            let mut j = job();
            j.video_kbps = Some(kbps);
            assert_eq!(
                validate(&j).unwrap_err(),
                "The video bitrate has to be between 50 and 200000 kbps."
            );
        }
        for kbps in [50, 8_000, 200_000] {
            let mut j = job();
            j.video_kbps = Some(kbps);
            assert_ne!(
                validate(&j).unwrap_err(),
                "The video bitrate has to be between 50 and 200000 kbps."
            );
        }
    }

    fn overlay(text: &str) -> crate::ffmpeg::TextOverlay {
        crate::ffmpeg::TextOverlay {
            text: text.to_string(),
            size: 0.07,
            color: "#ffffff".to_string(),
            opacity: 1.0,
            anchor_x: crate::ffmpeg::TextAnchorX::Center,
            anchor_y: crate::ffmpeg::TextAnchorY::Bottom,
            boxed: true,
        }
    }

    #[test]
    fn every_effect_dial_is_bounded_the_way_its_slider_is() {
        /// Set one dial, a value it should take, a value it should refuse, and its name.
        type Case<'a> = (&'a dyn Fn(&mut ExportJob, f64), f64, f64, &'a str);

        let cases: [Case; 8] = [
            (&|j, v| j.effects.brightness = Some(v), 1.2, 2.5, "Brightness"),
            (&|j, v| j.effects.contrast = Some(v), 1.2, 3.5, "Contrast"),
            (&|j, v| j.effects.saturation = Some(v), 0.0, -0.1, "Saturation"),
            (&|j, v| j.effects.hue = Some(v), -180.0, 181.0, "The hue shift"),
            (&|j, v| j.effects.blur = Some(v), 0.5, 0.4, "Blur"),
            (&|j, v| j.effects.vignette = Some(v), 1.0, 1.1, "The vignette"),
            (&|j, v| j.effects.fade_in = Some(v), 60.0, 60.1, "The fade in"),
            (&|j, v| j.effects.fade_out = Some(v), 0.0, f64::NAN, "The fade out"),
        ];

        for (set, allowed, refused, name) in cases {
            let mut good = job();
            set(&mut good, allowed);
            assert!(
                !validate(&good).unwrap_err().starts_with(name),
                "{name} refused {allowed}"
            );

            let mut bad = job();
            set(&mut bad, refused);
            assert!(
                validate(&bad).unwrap_err().starts_with(name),
                "{name} accepted {refused}"
            );
        }
    }

    #[test]
    fn a_filter_graph_past_the_windows_command_line_is_refused() {
        assert!(fits_command_line(&["-vf".to_string(), "x".repeat(31_000)]));
        assert!(!fits_command_line(&["-vf".to_string(), "x".repeat(33_000)]));
    }

    #[test]
    fn keyframes_outside_the_dial_range_or_off_the_timeline_are_refused() {
        use crate::ffmpeg::ValueKey;
        let check = |keys| {
            let mut fx = Effects::default();
            fx.keys.blur = keys;
            validate_effects(&fx)
        };
        assert!(check(vec![ValueKey { t: 1.0, v: 50.0, on: true }]).is_ok());
        assert!(check(vec![ValueKey { t: 1.0, v: 51.0, on: true }]).unwrap_err().starts_with("Blur"));
        assert!(check(vec![ValueKey { t: -1.0, v: 4.0, on: true }]).is_err());
        assert!(check(vec![ValueKey { t: f64::NAN, v: 4.0, on: true }]).is_err());
    }

    #[test]
    fn a_redact_region_outside_the_frame_or_too_weak_is_refused() {
        use crate::ffmpeg::{Redact, RedactKey, RedactMode};
        let k = RedactKey { t: 1.0, x: 0.5, y: 0.5, w: 0.5, h: 0.5, on: true };
        let good = Redact { mode: RedactMode::Pixelate, strength: 16.0, keys: vec![k] };
        let check = |list: Vec<Redact>| validate_effects(&Effects { redact: list, ..Effects::default() });
        assert!(check(vec![good.clone()]).is_ok());

        let mut off = good.clone();
        off.keys[0].x = 0.6;
        assert!(check(vec![off]).unwrap_err().contains("inside the frame"));

        let mut nan = good.clone();
        nan.keys[0].t = f64::NAN;
        assert!(check(vec![nan]).unwrap_err().contains("inside the frame"));

        let mut none = good.clone();
        none.keys.clear();
        assert!(check(vec![none]).unwrap_err().contains("keyframe"));

        let mut weak = good.clone();
        weak.strength = 1.0;
        assert!(check(vec![weak]).unwrap_err().contains("redact strength"));

        assert!(check(vec![good; REDACT_MAX_ITEMS + 1]).unwrap_err().contains("at most"));
    }

    #[test]
    fn a_text_overlay_with_nothing_in_it_is_refused_rather_than_drawn() {
        // drawtext with an empty file is a filter that costs a pass and draws nothing, and the
        // UI is meant to have caught this - so reaching here means the job was hand-built.
        let mut j = job();
        j.effects.text = Some(overlay("   \n  "));
        assert_eq!(
            validate(&j).unwrap_err(),
            "The text overlay has nothing to draw."
        );
    }

    #[test]
    fn the_overlay_text_has_a_ceiling() {
        let mut j = job();
        j.effects.text = Some(overlay(&"a".repeat(TEXT_MAX_CHARS + 1)));
        assert!(validate(&j).unwrap_err().starts_with("The overlay text is longer"));

        j.effects.text = Some(overlay(&"a".repeat(TEXT_MAX_CHARS)));
        assert!(!validate(&j).unwrap_err().starts_with("The overlay text is longer"));
    }

    fn curve(pairs: &[(f64, f64)]) -> Vec<crate::ramp::SpeedPoint> {
        pairs
            .iter()
            .map(|(t, speed)| crate::ramp::SpeedPoint { t: *t, speed: *speed })
            .collect()
    }

    #[test]
    fn an_ordinary_speed_curve_is_accepted() {
        let mut j = job();
        j.ramp = curve(&[(0.0, 1.0), (3.0, 1.0), (5.0, 4.0), (8.0, 4.0), (10.0, 1.0)]);
        let err = validate(&j).unwrap_err();
        assert!(!err.contains("speed curve"), "{err}");
        assert!(!err.contains("curve"), "{err}");
    }

    #[test]
    fn a_curve_point_outside_the_slider_range_is_refused() {
        let mut j = job();
        j.ramp = curve(&[(0.0, 1.0), (2.0, 25.0)]);
        assert!(validate(&j)
            .unwrap_err()
            .starts_with("Every speed curve point"));

        j.ramp = curve(&[(0.0, 1.0), (2.0, f64::NAN)]);
        assert!(validate(&j)
            .unwrap_err()
            .starts_with("Every speed curve point"));
    }

    #[test]
    fn two_points_at_one_instant_are_refused() {
        // Two speeds true at once, and a segment between them that integrates to nothing the
        // setpts expression can express.
        let mut j = job();
        j.ramp = curve(&[(2.0, 1.0), (2.0, 3.0)]);
        assert!(validate(&j).unwrap_err().starts_with("The speed curve points"));

        j.ramp = curve(&[(4.0, 1.0), (2.0, 3.0)]);
        assert!(validate(&j).unwrap_err().starts_with("The speed curve points"));
    }

    #[test]
    fn the_curve_has_a_ceiling_on_how_many_points_it_carries() {
        // Each point nests another if() into the setpts expression, and an expression ffmpeg
        // cannot parse fails the whole export rather than the one point that caused it.
        let mut j = job();
        let many: Vec<(f64, f64)> = (0..=crate::ramp::MAX_POINTS)
            .map(|i| (i as f64 * 0.5, 1.0 + i as f64 * 0.01))
            .collect();
        j.ramp = curve(&many);
        assert!(validate(&j).unwrap_err().starts_with("A speed curve can hold"));
    }

    #[test]
    fn the_slider_and_the_curve_together_stay_inside_the_range() {
        // Either alone is legal; multiplied they are not, and only the product is what the
        // clip actually runs at.
        let mut j = job();
        j.speed = 8.0;
        j.ramp = curve(&[(0.0, 1.0), (2.0, 6.0)]);
        assert!(validate(&j).unwrap_err().starts_with("The speed slider and the curve"));
    }

    /// The refusal belongs to atempo alone, so what this asserts depends on the ffmpeg the
    /// machine has. Both branches are checked rather than one skipped, because the wrong one
    /// firing is exactly the regression worth catching.
    #[test]
    fn a_curve_too_wide_for_atempo_is_refused_unless_rubberband_or_mute_settles_it() {
        let mut j = job();
        j.ramp = curve(&[(0.0, 0.05), (4.0, 20.0)]);
        let refused = validate(&j)
            .unwrap_err()
            .contains("cannot carry its audio");
        assert_eq!(
            refused,
            !crate::ffmpeg::surely_has_filter("rubberband"),
            "a build with rubberband has no span to refuse, and one without has to refuse this"
        );

        // Muted, there is no audio to fail to follow it either way.
        j.mute = true;
        assert!(!validate(&j).unwrap_err().contains("cannot carry its audio"));
    }

    #[test]
    fn a_stream_copy_cannot_retime_the_clip() {
        // A copy never reaches a filter, so a speed asked for beside it would be dropped from
        // a file the user believes carries it - the same trap as an effect.
        let mut j = job();
        j.lossless = true;
        assert!(!validate(&j).unwrap_err().contains("change the speed"));

        j.ramp = curve(&[(0.0, 1.0), (2.0, 2.0)]);
        assert!(validate(&j).unwrap_err().contains("change the speed"));

        j.ramp = Vec::new();
        j.speed = 2.0;
        assert!(validate(&j).unwrap_err().contains("change the speed"));
    }

    #[test]
    fn a_stream_copy_cannot_carry_an_effect() {
        // The lossless path never reaches a filter, so an effect asked for beside it would be
        // silently dropped from a file the user believes carries it.
        let mut j = job();
        j.lossless = true;
        assert!(!validate(&j).unwrap_err().contains("apply an effect"));

        j.effects.blur = Some(4.0);
        assert!(validate(&j).unwrap_err().contains("apply an effect"));
    }

    #[test]
    fn a_size_target_and_an_explicit_bitrate_cannot_both_be_asked_for() {
        let mut j = job();
        j.quality = QualityPreset::Fit;
        j.target_mb = Some(10.0);
        j.video_kbps = Some(4000);
        assert_eq!(
            validate(&j).unwrap_err(),
            "A size target works out its own bitrate, so it cannot be given one as well."
        );

        j.video_kbps = None;
        assert_ne!(
            validate(&j).unwrap_err(),
            "A size target works out its own bitrate, so it cannot be given one as well."
        );
    }
}
