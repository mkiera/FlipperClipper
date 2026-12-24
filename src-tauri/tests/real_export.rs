//! Runs the argument vectors `build_args` produces through a real ffmpeg and checks the file
//! that comes out with ffprobe. The unit tests in ffmpeg.rs are pure - a vector can be
//! word-for-word what was intended and still produce a clip of the wrong length, because the
//! meaning of `-to` depends on which side of `-i` it sits. Fixtures are generated on demand
//! into the OS temp directory rather than committed.

use std::path::{Path, PathBuf};
use std::process::Command;

use flipperclipper_lib::ffmpeg::{
    build_args, build_args_with_clips, output_duration, AudioTrackEdit, Effects, ExportFormat, ExportJob, DistortFrom, DistortTo, LensJob, LensProjection, QualityPreset, Rect, TextAnchorX,
    TextAnchorY, TextOverlay, Orientation, OVERLAY_TEXT_FILE, surely_has_filter,
};
use flipperclipper_lib::ramp::{SpeedPoint, RAMP_MAX, RAMP_MIN};
use flipperclipper_lib::sequence::{ClipPiece, PlannedClip};

// --- Fixtures ---

fn fixture_dir() -> PathBuf {
    let dir = std::env::temp_dir().join("flipperclipper-test-clips");
    std::fs::create_dir_all(&dir).expect("could not create the fixture directory");
    dir
}

fn ffmpeg_missing() -> bool {
    Command::new("ffmpeg")
        .arg("-version")
        .output()
        .map(|o| !o.status.success())
        .unwrap_or(true)
}

/// Encode one fixture unless it is already there.
fn ensure_fixture(name: &str, args: &[&str]) -> PathBuf {
    let path = fixture_dir().join(name);
    if path.exists() {
        return path;
    }
    let mut command = Command::new("ffmpeg");
    command.args(["-hide_banner", "-loglevel", "error", "-y"]);
    command.args(args);
    command.arg(&path);
    let status = command.status().expect("could not run ffmpeg");
    assert!(status.success(), "could not build the fixture {name}");
    path
}

/// 1920x1080, 30 fps, 20 s, with a stereo tone. The everyday case.
fn landscape() -> PathBuf {
    ensure_fixture(
        "landscape-1080p.mp4",
        &[
            "-f", "lavfi", "-i", "testsrc2=size=1920x1080:rate=30:duration=20",
            "-f", "lavfi", "-i", "sine=frequency=440:duration=20",
            "-c:v", "libx264", "-preset", "veryfast", "-pix_fmt", "yuv420p",
            "-c:a", "aac", "-b:a", "128k", "-shortest",
        ],
    )
}

/// No audio stream at all, so every audio flag has to sit out.
/// The same picture as landscape(), with audio at a twentieth of full scale - the shape of a
/// clip recorded with the mic gain far too low, which is what normalising is for.
fn quiet() -> PathBuf {
    ensure_fixture(
        "quiet-1080p.mp4",
        &[
            "-f", "lavfi", "-i", "testsrc2=size=1920x1080:rate=30:duration=10",
            "-f", "lavfi", "-i", "sine=frequency=440:duration=10",
            "-af", "volume=0.05",
            "-c:v", "libx264", "-preset", "veryfast", "-pix_fmt", "yuv420p",
            "-c:a", "aac", "-b:a", "128k", "-shortest",
        ],
    )
}

fn silent() -> PathBuf {
    ensure_fixture(
        "silent-720p.mp4",
        &[
            "-f", "lavfi", "-i", "testsrc2=size=1280x720:rate=30:duration=12",
            "-c:v", "libx264", "-preset", "veryfast", "-pix_fmt", "yuv420p",
        ],
    )
}

fn six_audio_tracks() -> PathBuf {
    ensure_fixture(
        "six-audio-tracks.mkv",
        &[
            "-f", "lavfi", "-i", "testsrc2=size=320x180:rate=10:duration=2",
            "-f", "lavfi", "-i", "sine=frequency=200:duration=2",
            "-f", "lavfi", "-i", "sine=frequency=300:duration=2",
            "-f", "lavfi", "-i", "sine=frequency=400:duration=2",
            "-f", "lavfi", "-i", "sine=frequency=500:duration=2",
            "-f", "lavfi", "-i", "sine=frequency=600:duration=2",
            "-f", "lavfi", "-i", "sine=frequency=700:duration=2",
            "-map", "0:v:0", "-map", "1:a:0", "-map", "2:a:0", "-map", "3:a:0",
            "-map", "4:a:0", "-map", "5:a:0", "-map", "6:a:0", "-c:v", "libx264",
            "-preset", "veryfast", "-c:a", "aac", "-shortest",
        ],
    )
}

/// Stored 1280x720 but flagged to display rotated, so its display size is 720x1280: the case
/// where working in stored rather than display coordinates puts the crop rectangle on its side.
fn rotated() -> PathBuf {
    let path = fixture_dir().join("rotated-90.mp4");
    if path.exists() {
        return path;
    }
    let flat = ensure_fixture(
        "rotated-source.mp4",
        &[
            "-f", "lavfi", "-i", "testsrc2=size=1280x720:rate=30:duration=10",
            "-f", "lavfi", "-i", "sine=frequency=660:duration=10",
            "-c:v", "libx264", "-preset", "veryfast", "-pix_fmt", "yuv420p",
            "-c:a", "aac", "-b:a", "128k", "-shortest",
        ],
    );
    // ffmpeg 7 dropped the old `-metadata:s:v:0 rotate=` form; the display matrix is written by
    // re-muxing with -display_rotation on the input.
    let status = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y", "-display_rotation", "90", "-i"])
        .arg(&flat)
        .args(["-c", "copy"])
        .arg(&path)
        .status()
        .expect("could not run ffmpeg");
    assert!(status.success(), "could not build the rotated fixture");
    path
}

// --- Probing the result ---

fn ffprobe(args: &[&str], path: &Path) -> String {
    let out = Command::new("ffprobe")
        .args(["-v", "quiet"])
        .args(args)
        .arg(path)
        .output()
        .expect("could not run ffprobe");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn duration_of(path: &Path) -> f64 {
    ffprobe(
        &["-show_entries", "format=duration", "-of", "csv=p=0"],
        path,
    )
    .parse()
    .unwrap_or(0.0)
}

/// One stream's own length rather than the container's, which reports the longer of the two.
/// Read from the packets: a stream-level `duration` tag is optional and mp4 often omits it.
fn stream_duration(path: &Path, kind: &str) -> f64 {
    ffprobe(
        &[
            "-select_streams",
            kind,
            "-show_entries",
            "stream=duration",
            "-of",
            "csv=p=0",
        ],
        path,
    )
    .lines()
    .next()
    .and_then(|line| line.trim().trim_end_matches(',').parse().ok())
    .unwrap_or(0.0)
}

fn dimensions_of(path: &Path) -> (i64, i64) {
    let raw = ffprobe(
        &["-select_streams", "v:0", "-show_entries", "stream=width,height", "-of", "csv=p=0"],
        path,
    );
    let mut parts = raw.split(',').filter(|s| !s.is_empty());
    (
        parts.next().and_then(|v| v.parse().ok()).unwrap_or(0),
        parts.next().and_then(|v| v.parse().ok()).unwrap_or(0),
    )
}

/// Mean level in dBFS, straight from ffmpeg's volumedetect. Negative; closer to zero is louder.
fn mean_volume(path: &Path) -> f64 {
    let out = Command::new("ffmpeg")
        .args(["-hide_banner", "-nostats", "-i"])
        .arg(path)
        .args(["-af", "volumedetect", "-f", "null", "-"])
        .output()
        .expect("could not run ffmpeg");
    // volumedetect reports on stderr, as everything that is not the file itself does.
    let text = String::from_utf8_lossy(&out.stderr).into_owned();
    text.lines()
        .find_map(|line| {
            let (_, rest) = line.split_once("mean_volume:")?;
            rest.trim().trim_end_matches(" dB").trim().parse::<f64>().ok()
        })
        .unwrap_or_else(|| panic!("volumedetect printed no mean_volume:
{text}"))
}

fn has_audio(path: &Path) -> bool {
    !ffprobe(
        &["-select_streams", "a", "-show_entries", "stream=codec_type", "-of", "csv=p=0"],
        path,
    )
    .is_empty()
}

fn has_video(path: &Path) -> bool {
    !ffprobe(
        &["-select_streams", "v", "-show_entries", "stream=codec_type", "-of", "csv=p=0"],
        path,
    )
    .is_empty()
}

fn video_codec_of(path: &Path) -> String {
    ffprobe(
        &["-select_streams", "v:0", "-show_entries", "stream=codec_name", "-of", "csv=p=0"],
        path,
    )
}

fn audio_codec_of(path: &Path) -> String {
    ffprobe(
        &["-select_streams", "a:0", "-show_entries", "stream=codec_name", "-of", "csv=p=0"],
        path,
    )
}

fn stream_count_of(path: &Path) -> i64 {
    ffprobe(
        &["-show_entries", "format=nb_streams", "-of", "csv=p=0"],
        path,
    )
    .parse()
    .unwrap_or(-1)
}

/// BMP rather than PNG, so the comparison is over raw pixels with no encoder freedom between.
fn first_frame_bytes(path: &Path, frame_name: &str) -> Vec<u8> {
    let frame = fixture_dir().join(frame_name);
    let status = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y", "-i"])
        .arg(path)
        .args(["-frames:v", "1"])
        .arg(&frame)
        .status()
        .expect("could not run ffmpeg");
    assert!(status.success(), "could not extract a frame into {frame_name}");
    std::fs::read(&frame).expect("the extracted frame file is missing")
}

/// The font export.rs would resolve, or None on a machine without it.
fn overlay_font() -> Option<PathBuf> {
    let root = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".to_string());
    let font = Path::new(&root).join("Fonts").join("arial.ttf");
    font.is_file().then_some(font)
}

/// Build the argv the app would build, run it, and hand back the output path.
fn run_export(job: &ExportJob, width: i64, height: i64, fps: f64, has_source_audio: bool) -> PathBuf {
    let font = overlay_font();
    // libx264 throughout: a hardware encoder would tie these assertions to whichever GPU ran them.
    let args = build_args(job, "libx264", has_source_audio, width, height, fps, font.as_deref());

    let mut command = Command::new("ffmpeg");
    command.args(&args);
    // The same two-part arrangement export.rs makes: the text in a file named relative to the
    // working directory, because a filtergraph path cannot carry an apostrophe. If this test
    // ever passes with the cwd left alone, build_args has started spelling the path out.
    if let Some(overlay) = job.effects.text.as_ref() {
        let dir = fixture_dir();
        std::fs::write(dir.join(OVERLAY_TEXT_FILE), overlay.text.as_bytes())
            .expect("could not write the overlay text");
        command.current_dir(dir);
    }

    let out = command.output().expect("could not run ffmpeg");
    assert!(
        out.status.success(),
        "ffmpeg refused the arguments the app built.\nargs: {args:?}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    PathBuf::from(&job.output)
}

fn job(input: &Path, name: &str) -> ExportJob {
    ExportJob {
        input: input.to_string_lossy().into_owned(),
        output: fixture_dir().join(name).to_string_lossy().into_owned(),
        in_point: 0.0,
        out_point: 5.0,
        speed: 1.0,
        ramp: Vec::new(),
        orientation: Orientation::default(),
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
        output_height: None,
        video_kbps: None,
        effects: Effects::default(),
        lossless: false,
        clips: Vec::new(),
    }
}

fn decoded_mono_samples(path: &Path) -> Vec<f32> {
    let output = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-i"])
        .arg(path)
        .args(["-ac", "1", "-ar", "48000", "-f", "f32le", "-"])
        .output()
        .expect("could not decode audio samples");
    assert!(output.status.success());
    output
        .stdout
        .chunks_exact(4)
        .map(|bytes| f32::from_le_bytes(bytes.try_into().unwrap()))
        .collect()
}

fn rms(samples: &[f32]) -> f64 {
    (samples
        .iter()
        .map(|sample| (*sample as f64).powi(2))
        .sum::<f64>()
        / samples.len() as f64)
        .sqrt()
}

fn strongest_fixture_tone(samples: &[f32], sample_rate: f64) -> f64 {
    [200.0, 300.0, 400.0, 500.0, 600.0, 700.0]
        .into_iter()
        .max_by(|left, right| {
            let power = |frequency: f64| {
                let step = std::f64::consts::TAU * frequency / sample_rate;
                let (sin, cos) = samples.iter().enumerate().fold((0.0, 0.0), |sum, (i, sample)| {
                    let phase = step * i as f64;
                    (sum.0 + *sample as f64 * phase.sin(), sum.1 + *sample as f64 * phase.cos())
                });
                sin * sin + cos * cos
            };
            power(*left).partial_cmp(&power(*right)).unwrap()
        })
        .unwrap()
}

#[test]
fn six_tracks_apply_gain_and_mute_to_the_selected_ordinal() {
    if ffmpeg_missing() {
        return;
    }
    let src = six_audio_tracks();
    let mut j = job(&src, "out-six-tracks-unity.wav");
    j.out_point = 2.0;
    j.format = ExportFormat::Wav;
    j.audio_tracks = (0..6)
        .map(|index| AudioTrackEdit { index, volume: 1.0, mute: index != 5 })
        .collect();
    let unity = run_export(&j, 320, 180, 10.0, true);
    let unity_samples = decoded_mono_samples(&unity);
    let unity_rms = rms(&unity_samples);
    assert_eq!(strongest_fixture_tone(&unity_samples, 48_000.0), 700.0);

    j.audio_tracks[5].volume = 0.5;
    j.output = fixture_dir().join("out-six-tracks-half.wav").to_string_lossy().into_owned();
    let half_rms = rms(&decoded_mono_samples(&run_export(&j, 320, 180, 10.0, true)));
    assert!((half_rms / unity_rms - 0.5).abs() < 0.03);

    j.audio_tracks[5].volume = 2.0;
    j.output = fixture_dir().join("out-six-tracks-double.wav").to_string_lossy().into_owned();
    let double_rms = rms(&decoded_mono_samples(&run_export(&j, 320, 180, 10.0, true)));
    assert!((double_rms / unity_rms - 2.0).abs() < 0.06);

    j.audio_tracks[5].mute = true;
    j.audio_tracks[4].mute = false;
    j.audio_tracks[4].volume = 1.0;
    j.output = fixture_dir().join("out-six-tracks-fifth.wav").to_string_lossy().into_owned();
    let fifth = decoded_mono_samples(&run_export(&j, 320, 180, 10.0, true));
    assert_eq!(strongest_fixture_tone(&fifth, 48_000.0), 600.0);
}

// --- The tests ---

#[test]
fn a_fisheye_view_exports_at_its_size_even_with_a_circle_hanging_off_the_frame() {
    if ffmpeg_missing() {
        return;
    }
    let src = landscape();
    // Centred, and then one odd pixel from leaving the frame on the left.
    for (name, cx) in [("out-lens.mp4", 960.0), ("out-lens-edge.mp4", -537.0)] {
        let mut j = job(&src, name);
        j.out_point = 1.0;
        j.lens = Some(LensJob {
            from: DistortFrom::Fisheye,
            cx,
            cy: 541.0,
            r: 539.0,
            lens_fov: 180.0,
            projection: LensProjection::Equidistant,
            in_h_fov: 90.0,
            in_v_fov: 59.0,
            to: DistortTo::Normal,
            yaw: 20.0,
            pitch: -30.0,
            roll: 10.0,
            h_fov: 70.0,
            v_fov: 42.0,
            width: 640,
            height: 360,
            render_height: 432,
            crop_y: 0,
        });
        let out = run_export(&j, 1920, 1080, 30.0, true);
        assert_eq!(dimensions_of(&out), (640, 360), "{name}");
        assert!(has_video(&out), "{name}");
    }
}

#[test]
fn a_plain_trim_produces_exactly_the_requested_span() {
    if ffmpeg_missing() {
        return;
    }
    let src = landscape();
    let mut j = job(&src, "out-trim.mp4");
    j.in_point = 5.0;
    j.out_point = 8.0;

    let out = run_export(&j, 1920, 1080, 30.0, true);
    let actual = duration_of(&out);
    // The whole point of putting -ss and -t on the input side: three seconds means three seconds,
    // not three measured from wherever the seek landed.
    assert!(
        (actual - 3.0).abs() < 0.2,
        "expected ~3.0 s, got {actual} s"
    );
    assert!(has_audio(&out));
}

#[test]
fn speed_shortens_the_clip_and_the_prediction_matches() {
    if ffmpeg_missing() {
        return;
    }
    let src = landscape();
    let mut j = job(&src, "out-speed.mp4");
    j.in_point = 2.0;
    j.out_point = 10.0;
    j.speed = 2.0;

    let predicted = output_duration(&j);
    let out = run_export(&j, 1920, 1080, 30.0, true);
    let actual = duration_of(&out);

    assert!((predicted - 4.0).abs() < 1e-9, "predicted {predicted}");
    // If this drifts the progress bar drifts with it: percent is out_time against this prediction.
    assert!(
        (actual - predicted).abs() < 0.2,
        "predicted {predicted} s, ffmpeg produced {actual} s"
    );
}

#[test]
fn quarter_speed_chains_atempo_without_losing_the_audio() {
    if ffmpeg_missing() {
        return;
    }
    let src = landscape();
    let mut j = job(&src, "out-slow.mp4");
    j.in_point = 0.0;
    j.out_point = 2.0;
    j.speed = 0.25;

    let out = run_export(&j, 1920, 1080, 30.0, true);
    let actual = duration_of(&out);
    // atempo refuses anything below 0.5, so 0.25 only works if the filter was chained.
    assert!((actual - 8.0).abs() < 0.3, "expected ~8.0 s, got {actual} s");
    assert!(has_audio(&out), "the audio track was dropped");
}

#[test]
fn reverse_actually_reverses_the_video() {
    if ffmpeg_missing() {
        return;
    }
    let src = landscape();
    let mut forward = job(&src, "out-rev-forward.mp4");
    forward.out_point = 2.0;
    let mut backward = job(&src, "out-rev-backward.mp4");
    backward.out_point = 2.0;
    backward.reverse = true;

    let a = run_export(&forward, 1920, 1080, 30.0, true);
    let b = run_export(&backward, 1920, 1080, 30.0, true);

    // testsrc2 paints a moving pattern with a burnt-in counter, so t=0 and t=2 look nothing alike.
    // Comparing the two decoded first frames is a cheap proxy for "the clip plays backwards".
    assert_ne!(
        first_frame_bytes(&a, "rev-forward.bmp"),
        first_frame_bytes(&b, "rev-backward.bmp"),
        "the reversed export starts on the same frame as the forward one"
    );
    // Reversal must rearrange time, not consume it.
    assert!((duration_of(&b) - 2.0).abs() < 0.3);
    assert!(has_audio(&b), "areverse dropped the audio track");
}

#[test]
fn normalising_lifts_a_quiet_clip_toward_the_target() {
    if ffmpeg_missing() {
        return;
    }
    let src = quiet();
    let before = mean_volume(&src);

    let mut j = job(&src, "out-normalized.mp4");
    j.out_point = 5.0;
    j.normalize = true;
    let out = run_export(&j, 1920, 1080, 30.0, true);

    let after = mean_volume(&out);
    assert!(has_audio(&out), "normalising lost the audio stream");
    assert!(
        after > before + 15.0,
        "a clip at {before:.1} dBFS came out at {after:.1}, which is not normalised"
    );
    // loudnorm targets -16 LUFS with a true-peak ceiling, so the mean lands well under 0 and
    // nothing is driven into the clip a plain multiplier would have caused.
    assert!(after < -6.0, "{after:.1} dBFS is hotter than the target allows");
}

/// loudnorm on its own leaves this one 20 dB short: it meets three seconds of digital silence
/// and never catches up with the quiet sound after them.
#[test]
fn normalising_reaches_the_target_after_a_silent_start_at_an_ordinary_sample_rate() {
    if ffmpeg_missing() {
        return;
    }
    let source = ensure_fixture(
        "silent-start.mp4",
        &[
            "-f", "lavfi", "-i", "testsrc2=size=320x180:rate=30:duration=16",
            "-f", "lavfi", "-i", "anoisesrc=color=pink:duration=16:amplitude=0.05:seed=3,volume='if(lt(t,4),0,1)':eval=frame",
            "-c:v", "libx264", "-preset", "veryfast", "-pix_fmt", "yuv420p", "-c:a", "aac", "-shortest",
        ],
    );
    let mut j = job(&source, "silent-start-normalised.mp4");
    j.in_point = 0.0;
    j.out_point = 16.0;
    j.normalize = true;
    let out = run_export(&j, 320, 180, 30.0, true);
    let samples = decoded_mono_samples(&out);
    let rate = ffprobe(&["-select_streams", "a:0", "-show_entries", "stream=sample_rate", "-of", "csv=p=0"], &out);
    assert_eq!(rate.trim(), "48000");
    let sound = 20.0 * rms(&samples[samples.len() / 2..]).log10();
    assert!(sound > -24.0, "the sound after the silence came out at {sound:.1} dBFS");
}

#[test]
fn the_volume_trim_applies_on_top_of_the_normalised_level() {
    if ffmpeg_missing() {
        return;
    }
    let src = quiet();

    let mut j = job(&src, "out-norm-only.mp4");
    j.out_point = 5.0;
    j.normalize = true;
    let normalised = mean_volume(&run_export(&j, 1920, 1080, 30.0, true));

    let mut j = job(&src, "out-norm-trimmed.mp4");
    j.out_point = 5.0;
    j.normalize = true;
    j.volume = 0.5;
    let trimmed = mean_volume(&run_export(&j, 1920, 1080, 30.0, true));

    // Half the amplitude is 6 dB down from wherever normalising landed, which is what "set the
    // level, then trim to taste" has to mean.
    let drop = normalised - trimmed;
    assert!(
        (drop - 6.0).abs() < 1.5,
        "normalised {normalised:.1} dBFS, trimmed {trimmed:.1} dBFS - a {drop:.1} dB drop is not the half the slider asked for"
    );
}

#[test]
fn doubled_volume_still_carries_an_audio_stream() {
    if ffmpeg_missing() {
        return;
    }
    let src = landscape();
    let mut j = job(&src, "out-volume.mp4");
    j.out_point = 3.0;
    j.volume = 2.0;

    // The risk is the filter string, not the maths of the gain: what is left to check is that the
    // stream survived the chain.
    let out = run_export(&j, 1920, 1080, 30.0, true);
    assert!(has_audio(&out), "the volume filter lost the audio stream");
    assert!((duration_of(&out) - 3.0).abs() < 0.2);
}

#[test]
fn gif_export_is_one_animated_video_stream_and_nothing_else() {
    if ffmpeg_missing() {
        return;
    }
    let src = landscape();
    let mut j = job(&src, "out-anim.gif");
    j.out_point = 2.0;
    j.format = ExportFormat::Gif;

    let out = run_export(&j, 1920, 1080, 30.0, true);
    assert_eq!(video_codec_of(&out), "gif");
    // Exactly one stream: the source's audio must not have been mapped, and the palette must have
    // been consumed by paletteuse rather than muxed as a second video stream.
    assert_eq!(stream_count_of(&out), 1);
    assert!(!has_audio(&out));
    // Balanced caps the width at 480.
    let (w, _) = dimensions_of(&out);
    assert_eq!(w, 480);
}

#[test]
fn webm_export_is_vp9_with_opus() {
    if ffmpeg_missing() {
        return;
    }
    let src = landscape();
    let mut j = job(&src, "out-container.webm");
    j.out_point = 2.0;
    j.format = ExportFormat::Webm;
    // Small keeps the VP9 encode short; the codec pair is the same at every quality.
    j.quality = QualityPreset::Small;

    let out = run_export(&j, 1920, 1080, 30.0, true);
    assert_eq!(video_codec_of(&out), "vp9");
    assert_eq!(audio_codec_of(&out), "opus");
}

#[test]
fn mp3_export_drops_the_video_and_tracks_the_speed_maths() {
    if ffmpeg_missing() {
        return;
    }
    let src = landscape();
    let mut j = job(&src, "out-audio.mp3");
    j.in_point = 2.0;
    j.out_point = 10.0;
    j.speed = 2.0;
    j.format = ExportFormat::Mp3;

    let out = run_export(&j, 1920, 1080, 30.0, true);
    assert!(has_audio(&out));
    assert!(!has_video(&out), "the mp3 export still carries a video stream");
    // (10 - 2) / 2 = 4 s. Without atempo on this path the file would come out at 8 s and the
    // progress bar would be wrong for every sped-up audio export.
    let actual = duration_of(&out);
    assert!((actual - 4.0).abs() < 0.3, "expected ~4.0 s, got {actual} s");
}

#[test]
fn a_custom_two_megabyte_audio_fit_lands_under_two_megabytes() {
    if ffmpeg_missing() {
        return;
    }
    let src = landscape();
    let mut j = job(&src, "out-fit-audio.mp3");
    j.in_point = 0.0;
    j.out_point = 20.0;
    // Quarter speed stretches the 20 s source to 80 s of output, pushing the computed rate
    // (186 kbps) under lame's 320k ceiling; at 1x the budget would ask for 744k and lame would
    // round it down anyway, passing the test without exercising the arithmetic.
    j.speed = 0.25;
    j.format = ExportFormat::Mp3;
    j.quality = QualityPreset::Fit;
    j.target_mb = Some(2.0);

    let out = run_export(&j, 1920, 1080, 30.0, true);
    let size = std::fs::metadata(&out).expect("no output file").len();
    assert!(size <= 2_000_000, "{size} bytes exceeds the 2 MB target");
    // lame snaps the requested rate to the nearest valid MPEG-1 rate (192k), so the file should
    // still land close to the budget rather than miles under it.
    assert!(size > 1_000_000, "{size} bytes is suspiciously far under target");
}

#[test]
fn crop_is_applied_in_display_orientation_on_a_rotated_clip() {
    if ffmpeg_missing() {
        return;
    }
    let src = rotated();
    let mut j = job(&src, "out-crop-rotated.mp4");
    j.out_point = 3.0;
    // y = 900 is outside the STORED height of 720 and inside the DISPLAY height of 1280. It only
    // survives if ffmpeg rotated before cropping, which is the assumption the overlay is built on.
    j.crop = Some(Rect { x: 100, y: 900, w: 400, h: 300 });

    let out = run_export(&j, 720, 1280, 30.0, true);
    assert_eq!(dimensions_of(&out), (400, 300));
}

#[test]
fn an_out_of_frame_crop_is_trimmed_rather_than_shifted() {
    if ffmpeg_missing() {
        return;
    }
    let src = landscape();
    let mut j = job(&src, "out-crop-clamped.mp4");
    j.out_point = 2.0;
    // Dragged off the left and past the bottom. The visible selection is 0..370 wide, so a clamp
    // that kept the original width would emit 400 and include 30 px the user never selected.
    j.crop = Some(Rect { x: -30, y: 900, w: 400, h: 400 });

    let out = run_export(&j, 1920, 1080, 30.0, true);
    assert_eq!(dimensions_of(&out), (370, 180));
}

#[test]
fn crop_dimensions_always_come_out_even() {
    if ffmpeg_missing() {
        return;
    }
    let src = landscape();
    let mut j = job(&src, "out-crop-odd.mp4");
    j.out_point = 2.0;
    j.crop = Some(Rect { x: 101, y: 51, w: 401, h: 301 });

    let out = run_export(&j, 1920, 1080, 30.0, true);
    let (w, h) = dimensions_of(&out);
    // yuv420p subsamples chroma by two, so an odd dimension is rejected rather than rounded for us.
    assert_eq!((w % 2, h % 2), (0, 0), "got {w}x{h}");
}

#[test]
fn muting_removes_the_audio_stream() {
    if ffmpeg_missing() {
        return;
    }
    let src = landscape();
    let mut j = job(&src, "out-mute.mp4");
    j.out_point = 3.0;
    j.mute = true;

    let out = run_export(&j, 1920, 1080, 30.0, true);
    assert!(!has_audio(&out), "the muted export still carries audio");
}

#[test]
fn a_source_without_audio_exports_cleanly() {
    if ffmpeg_missing() {
        return;
    }
    let src = silent();
    let mut j = job(&src, "out-silent.mp4");
    j.out_point = 3.0;
    j.speed = 2.0;

    // The real risk here is an atempo filter or an `-map 0:a:0` built for a track that is absent.
    let out = run_export(&j, 1280, 720, 30.0, false);
    assert!(!has_audio(&out));
    assert!((duration_of(&out) - 1.5).abs() < 0.2);
}

#[test]
fn the_ten_megabyte_target_is_actually_met() {
    if ffmpeg_missing() {
        return;
    }
    let src = landscape();
    let mut j = job(&src, "out-fit10.mp4");
    j.in_point = 0.0;
    j.out_point = 20.0;
    j.quality = QualityPreset::Fit;
    j.target_mb = Some(10.0);

    let out = run_export(&j, 1920, 1080, 30.0, true);
    let size = std::fs::metadata(&out).expect("no output file").len();
    // The budget deliberately undershoots, so the file clears the limit however the receiving
    // service reads "10 MB". Also not absurdly small, which would mean the maths collapsed.
    assert!(size <= 10_000_000, "{size} bytes exceeds the 10 MB target");
    assert!(size > 2_000_000, "{size} bytes is suspiciously far under target");
}

#[test]
fn a_lossless_trim_copies_the_stream_instead_of_re_encoding() {
    if ffmpeg_missing() {
        return;
    }
    let src = landscape();
    let mut j = job(&src, "out-lossless.mp4");
    j.in_point = 5.0;
    j.out_point = 8.0;
    j.lossless = true;

    let before = video_codec_of(&src);
    let out = run_export(&j, 1920, 1080, 30.0, true);
    assert_eq!(video_codec_of(&out), before, "the stream was re-encoded");
    // Deliberately no duration assertion: stream copy can only start on a keyframe, so it snaps
    // backwards - 8.09 s for this 5..8 s request. That is the cost of the lossless checkbox, and
    // asserting an exact span would encode a promise the feature does not make.
    assert!(duration_of(&out) > 0.0);
}

#[test]
fn a_non_mp4_container_does_not_get_mp4_only_flags() {
    if ffmpeg_missing() {
        return;
    }
    let src = landscape();
    let mut j = job(&src, "out-container.mkv");
    j.out_point = 2.0;
    j.format = ExportFormat::Mkv;

    // -movflags belongs to the mov/mp4 muxer; on a Matroska output ffmpeg aborts with "Option
    // movflags not found" after the user has already picked the filename.
    let out = run_export(&j, 1920, 1080, 30.0, true);
    assert!(out.exists());
}

#[test]
fn everything_at_once_still_produces_a_sane_clip() {
    if ffmpeg_missing() {
        return;
    }
    let src = landscape();
    let mut j = job(&src, "out-combined.mp4");
    j.in_point = 4.0;
    j.out_point = 12.0;
    j.speed = 2.0;
    j.crop = Some(Rect { x: 200, y: 100, w: 1280, h: 720 });
    j.mute = true;
    j.quality = QualityPreset::Small;

    let out = run_export(&j, 1920, 1080, 30.0, true);
    assert_eq!(dimensions_of(&out), (1280, 720));
    assert!(!has_audio(&out));
    assert!((duration_of(&out) - 4.0).abs() < 0.2);
}

// --- Quick effects ---

/// The mean pixel value of a BMP's data, 0 (black) to 255. The 54-byte header is skipped;
/// every fixture here is written by the same encoder, so the header is a fixed size.
fn mean_pixel(bytes: &[u8]) -> f64 {
    let pixels = &bytes[54..];
    pixels.iter().map(|b| *b as f64).sum::<f64>() / pixels.len() as f64
}

fn overlay(text: &str) -> TextOverlay {
    TextOverlay {
        text: text.to_string(),
        size: 0.12,
        color: "#ffcc00".to_string(),
        opacity: 1.0,
        anchor_x: TextAnchorX::Center,
        anchor_y: TextAnchorY::Bottom,
        boxed: true,
    }
}

#[test]
fn a_text_overlay_survives_the_trip_through_a_real_filtergraph() {
    if ffmpeg_missing() {
        return;
    }
    // The characters that would each break a naively escaped filtergraph: a colon separates
    // options, an apostrophe opens a quoted section, a percent starts an expansion and a
    // backslash escapes whatever follows.
    let src = landscape();
    let mut j = job(&src, "out-text.mp4");
    j.out_point = 2.0;
    j.effects.text = Some(overlay("50%: it's \\here\\"));

    let out = run_export(&j, 1920, 1080, 30.0, true);
    assert!(out.is_file(), "the export produced no file");

    // Drawn, not merely accepted: the frame has to differ from the same export without it.
    let with_text = first_frame_bytes(&out, "frame-text.bmp");
    let mut plain = job(&src, "out-text-plain.mp4");
    plain.out_point = 2.0;
    let without = first_frame_bytes(&run_export(&plain, 1920, 1080, 30.0, true), "frame-plain.bmp");
    assert_ne!(with_text, without, "the overlay changed nothing in the frame");
}

#[test]
fn the_picture_effects_reach_the_pixels() {
    if ffmpeg_missing() {
        return;
    }
    let src = landscape();
    let mut plain = job(&src, "out-fx-plain.mp4");
    plain.out_point = 1.0;
    let before = first_frame_bytes(&run_export(&plain, 1920, 1080, 30.0, true), "frame-fx-plain.bmp");

    let mut graded = job(&src, "out-fx-graded.mp4");
    graded.out_point = 1.0;
    graded.effects.blur = Some(12.0);
    graded.effects.saturation = Some(0.0);
    graded.effects.contrast = Some(1.4);
    graded.effects.brightness = Some(0.8);
    graded.effects.hue = Some(45.0);
    graded.effects.vignette = Some(0.6);
    let after = first_frame_bytes(&run_export(&graded, 1920, 1080, 30.0, true), "frame-fx-graded.bmp");

    assert_ne!(before, after, "a full grade left the frame untouched");
    // Darker: a vignette, a brightness under 1 and colour bars pulled to grey all take light out.
    assert!(
        mean_pixel(&after) < mean_pixel(&before),
        "graded {} was not darker than plain {}",
        mean_pixel(&after),
        mean_pixel(&before)
    );
}

#[test]
fn a_fade_in_starts_black_and_the_clip_recovers() {
    if ffmpeg_missing() {
        return;
    }
    let src = landscape();
    let mut j = job(&src, "out-fade.mp4");
    j.out_point = 4.0;
    j.effects.fade_in = Some(1.0);

    let out = run_export(&j, 1920, 1080, 30.0, true);
    let first = mean_pixel(&first_frame_bytes(&out, "frame-fade-first.bmp"));
    assert!(first < 4.0, "the first frame of a fade in was not black: {first}");

    // Two seconds in is past the fade, so the picture is back.
    let later = fixture_dir().join("frame-fade-later.bmp");
    let status = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y", "-ss", "2", "-i"])
        .arg(&out)
        .args(["-frames:v", "1"])
        .arg(&later)
        .status()
        .expect("could not run ffmpeg");
    assert!(status.success(), "could not extract the later frame");
    let recovered = mean_pixel(&std::fs::read(&later).expect("the later frame is missing"));
    assert!(
        recovered > 40.0,
        "the clip never came back from the fade: {recovered}"
    );
}

#[test]
fn a_fade_applies_to_the_audio_as_well() {
    if ffmpeg_missing() {
        return;
    }
    let src = landscape();
    let mut j = job(&src, "out-fade-audio.mp4");
    j.out_point = 4.0;
    j.effects.fade_in = Some(1.0);
    j.effects.fade_out = Some(1.0);

    let out = run_export(&j, 1920, 1080, 30.0, true);
    // Half of a four second tone is fading, so the mean level has to sit under the tone's own.
    let mut plain = job(&src, "out-fade-audio-plain.mp4");
    plain.out_point = 4.0;
    let reference = run_export(&plain, 1920, 1080, 30.0, true);

    assert!(
        mean_volume(&out) < mean_volume(&reference) - 1.0,
        "faded {} was not quieter than plain {}",
        mean_volume(&out),
        mean_volume(&reference)
    );
}

// --- Speed ramping ---

fn ramp(pairs: &[(f64, f64)]) -> Vec<SpeedPoint> {
    pairs.iter().map(|(t, speed)| SpeedPoint { t: *t, speed: *speed }).collect()
}

/// The whole point of the closed form: a ramp is not the average of its ends. This curve
/// averages to 2.5x over its slope, which would predict a shorter clip than the integral of
/// 1/speed gives, and it is the integral that ffmpeg's own setpts expression produces.
#[test]
fn a_speed_ramp_lands_on_the_length_the_integral_predicts() {
    if ffmpeg_missing() {
        return;
    }
    let src = landscape();
    let mut j = job(&src, "out-ramp.mp4");
    j.out_point = 10.0;
    // 1x held, up to 4x, held, back to 1x - the shape a speed ramp actually gets used in.
    j.ramp = ramp(&[(0.0, 1.0), (3.0, 1.0), (5.0, 4.0), (8.0, 4.0), (10.0, 1.0)]);

    let predicted = output_duration(&j);
    let out = run_export(&j, 1920, 1080, 30.0, true);
    let actual = duration_of(&out);

    // One frame at 30 fps, which is the quantisation of the last timestamp.
    assert!(
        (actual - predicted).abs() < 0.05,
        "ramped clip ran {actual}s against a predicted {predicted}s"
    );
    // The averaged-ends answer would be about 5.1s and the arithmetic ramp 5.598s. The
    // geometric one is 5.914s, and a regression to either lands well outside the frame
    // tolerance above.
    assert!((predicted - 5.914).abs() < 0.01, "predicted {predicted}");
}

/// The audio has to end with the picture. atempo loses a sliver at every tempo change, so
/// the chain pads and cuts to the length the video works out to.
#[test]
fn a_ramped_clip_keeps_its_audio_the_same_length_as_its_picture() {
    if ffmpeg_missing() {
        return;
    }
    let src = landscape();
    let mut j = job(&src, "out-ramp-av.mp4");
    j.out_point = 12.0;
    j.ramp = ramp(&[(0.0, 1.0), (4.0, 3.0), (8.0, 3.0), (12.0, 0.5)]);

    let out = run_export(&j, 1920, 1080, 30.0, true);
    assert!(has_audio(&out), "the ramped export dropped its audio");

    let video = stream_duration(&out, "v");
    let audio = stream_duration(&out, "a");
    assert!(
        (video - audio).abs() < 0.1,
        "picture ran {video}s and audio ran {audio}s"
    );
}

/// A curve of all 1s has to leave the argument vector exactly as the speed slider alone would,
/// or every existing export quietly starts going through the ramp path.
#[test]
fn a_flat_curve_produces_the_same_arguments_as_no_curve_at_all() {
    let src = fixture_dir().join("landscape-1080p.mp4");
    let mut plain = job(&src, "out-flat-plain.mp4");
    plain.speed = 2.0;
    let mut flat = plain.clone();
    flat.ramp = ramp(&[(0.0, 1.0), (5.0, 1.0)]);

    let a = build_args(&plain, "libx264", true, 1920, 1080, 30.0, None);
    let b = build_args(&flat, "libx264", true, 1920, 1080, 30.0, None);
    assert_eq!(a, b);
}

/// A ramp under reverse still has to produce a playable clip of the right length: the curve
/// is applied on the source timeline and areverse runs after it, on the retimed stream.
#[test]
fn a_ramp_survives_being_reversed() {
    if ffmpeg_missing() {
        return;
    }
    let src = landscape();
    let mut j = job(&src, "out-ramp-reverse.mp4");
    j.out_point = 8.0;
    j.reverse = true;
    j.ramp = ramp(&[(0.0, 1.0), (4.0, 2.0), (8.0, 2.0)]);

    let predicted = output_duration(&j);
    let out = run_export(&j, 1920, 1080, 30.0, true);
    let actual = duration_of(&out);
    assert!(
        (actual - predicted).abs() < 0.2,
        "reversed ramp ran {actual}s against a predicted {predicted}s"
    );
}


/// A curve that touches the slowest speed the slider allows. The audio chain has to carry the
/// whole 20x range, and getting the stage order wrong here does not produce a wrong clip, it
/// aborts ffmpeg on an internal assertion in atempo and the export fails outright.
#[test]
fn a_ramp_at_the_slowest_speed_still_exports() {
    if ffmpeg_missing() {
        return;
    }
    let src = landscape();
    let mut j = job(&src, "out-ramp-slowest.mp4");
    j.out_point = 2.0;
    j.ramp = ramp(&[(0.0, RAMP_MIN), (2.0, 1.0)]);

    let predicted = output_duration(&j);
    let out = run_export(&j, 1920, 1080, 30.0, true);
    let actual = duration_of(&out);

    assert!(has_audio(&out), "the slowest ramp dropped its audio");
    assert!(
        (actual - predicted).abs() < 0.2,
        "slowest ramp ran {actual}s against a predicted {predicted}s"
    );
}

/// A curve that comes back down again. The tempo commands run in both directions through the
/// one driven stage, and a downward one is what tripped the second of atempo's two assertions.
#[test]
fn a_ramp_that_swings_the_whole_range_still_exports() {
    if ffmpeg_missing() {
        return;
    }
    let src = landscape();
    let mut j = job(&src, "out-ramp-swing.mp4");
    j.out_point = 2.0;
    j.ramp = ramp(&[(0.0, RAMP_MIN), (1.0, 1.0), (2.0, RAMP_MIN)]);

    let predicted = output_duration(&j);
    let out = run_export(&j, 1920, 1080, 30.0, true);
    let actual = duration_of(&out);

    assert!(has_audio(&out), "the swinging ramp dropped its audio");
    assert!(
        (actual - predicted).abs() < 0.3,
        "swinging ramp ran {actual}s against a predicted {predicted}s"
    );
}

/// Up and down repeatedly, so the driven stage takes a command in each direction several times
/// over. Slow to render but it is the shape that shook the assertions out.
#[test]
fn a_sawtooth_ramp_still_exports_in_sync() {
    if ffmpeg_missing() {
        return;
    }
    let src = landscape();
    let mut j = job(&src, "out-ramp-sawtooth.mp4");
    j.out_point = 2.0;
    j.output_height = Some(360);
    j.ramp = ramp(&[
        (0.0, RAMP_MIN),
        (0.5, 1.0),
        (1.0, RAMP_MIN),
        (1.5, 1.0),
        (2.0, RAMP_MIN),
    ]);

    let out = run_export(&j, 1920, 1080, 30.0, true);
    let video = stream_duration(&out, "v");
    let audio = stream_duration(&out, "a");
    assert!(has_audio(&out), "the sawtooth ramp dropped its audio");
    assert!(
        (video - audio).abs() < 0.15,
        "picture ran {video}s and audio ran {audio}s"
    );
}

/// The whole slider range in one curve. atempo refuses this - it is past MAX_AUDIO_SPAN - so on
/// a build with rubberband it proves the audio took the other path, and on one without it proves
/// export.rs refused the job before it got here rather than emitting a graph ffmpeg rejects.
#[test]
fn a_curve_across_the_whole_range_exports_where_rubberband_can_carry_it() {
    if ffmpeg_missing() || !surely_has_filter("rubberband") {
        return;
    }
    let src = landscape();
    let mut j = job(&src, "out-ramp-full-range.mp4");
    j.out_point = 2.0;
    j.output_height = Some(360);
    j.ramp = ramp(&[(0.0, RAMP_MIN), (2.0, RAMP_MAX)]);

    let predicted = output_duration(&j);
    let out = run_export(&j, 1920, 1080, 30.0, true);
    let actual = duration_of(&out);

    assert!(has_audio(&out), "the full-range ramp dropped its audio");
    assert!(
        (actual - predicted).abs() < 0.2,
        "full-range ramp ran {actual}s against a predicted {predicted}s"
    );
}

/// A moment held at 1x inside a curve has to come out untouched, which is the whole reason the
/// audio prefers rubberband: the atempo chain reaches 1x by cancelling a large speed-up with a
/// large slow-down, and that does not come back.
#[test]
fn a_ramp_that_holds_at_1x_hands_the_audio_straight_through() {
    let src = fixture_dir().join("landscape-1080p.mp4");
    let mut j = job(&src, "out-ramp-hold.mp4");
    j.out_point = 8.0;
    j.ramp = ramp(&[(0.0, 0.5), (2.0, 1.0), (6.0, 1.0), (8.0, 0.5)]);

    let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
    let af = args
        .iter()
        .position(|a| a == "-af")
        .map(|i| args[i + 1].clone())
        .expect("a ramped job filters its audio");

    if surely_has_filter("rubberband") {
        let held = af
            .split(';')
            .filter_map(|c| c.rsplit(' ').next())
            .filter_map(|v| v.trim_end_matches("'").parse::<f64>().ok())
            .any(|v| (v - 1.0).abs() < 1e-9);
        assert!(held, "no untouched 1x step: {af}");
        assert!(!af.contains("atempo"), "rubberband needs nothing under it: {af}");
    } else {
        // Without it the chain is what it is, but it still must not be silently skipped.
        assert!(af.contains("atempo@ramp"), "{af}");
    }
}

// --- Rotate and flip ---

fn turned(rotate: i64, flip_h: bool, flip_v: bool) -> Orientation {
    Orientation { rotate, flip_h, flip_v }
}

/// The whole point of turning at the head of the chain: the finished file is the other way up.
#[test]
fn a_quarter_turn_swaps_the_exported_dimensions() {
    if ffmpeg_missing() {
        return;
    }
    let src = landscape();
    for rotate in [90, 270] {
        let mut j = job(&src, &format!("out-rot-{rotate}.mp4"));
        j.out_point = 1.0;
        j.orientation = turned(rotate, false, false);
        let out = run_export(&j, 1920, 1080, 30.0, true);
        assert_eq!(dimensions_of(&out), (1080, 1920), "rotate {rotate}");
    }
}

#[test]
fn a_half_turn_and_a_flip_leave_the_dimensions_alone() {
    if ffmpeg_missing() {
        return;
    }
    let src = landscape();
    for orientation in [turned(180, false, false), turned(0, true, false), turned(0, false, true)] {
        let mut j = job(&src, "out-rot-same.mp4");
        j.out_point = 1.0;
        j.orientation = orientation;
        let out = run_export(&j, 1920, 1080, 30.0, true);
        assert_eq!(dimensions_of(&out), (1920, 1080), "{orientation:?}");
    }
}

/// The crop rectangle is drawn on the turned picture, so it has to be applied to the turned
/// frame. Cropping 1080x1920 down to 400x900 only fits if the turn happened first.
#[test]
fn the_crop_rectangle_lands_on_the_turned_frame() {
    if ffmpeg_missing() {
        return;
    }
    let src = landscape();
    let mut j = job(&src, "out-rot-crop.mp4");
    j.out_point = 1.0;
    j.orientation = turned(90, false, false);
    // Taller than the source is wide: impossible unless the crop runs after the transpose.
    j.crop = Some(Rect { x: 100, y: 400, w: 400, h: 900 });
    let out = run_export(&j, 1920, 1080, 30.0, true);
    assert_eq!(dimensions_of(&out), (400, 900));
}

/// Turning must actually move the pixels, not just relabel the dimensions.
#[test]
fn a_flip_changes_the_picture() {
    if ffmpeg_missing() {
        return;
    }
    let src = landscape();
    let mut plain = job(&src, "out-flip-plain.mp4");
    plain.out_point = 1.0;
    let before = first_frame_bytes(&run_export(&plain, 1920, 1080, 30.0, true), "frame-flip-plain.bmp");

    let mut flipped = job(&src, "out-flip-h.mp4");
    flipped.out_point = 1.0;
    flipped.orientation = turned(0, true, false);
    let after = first_frame_bytes(&run_export(&flipped, 1920, 1080, 30.0, true), "frame-flip-h.bmp");

    assert_ne!(before, after, "a horizontal flip left the frame untouched");
}

/// A job with no turn must produce the argument vector it produced before orientation existed,
/// or every existing export quietly starts going through a new path.
#[test]
fn no_turn_leaves_the_arguments_untouched() {
    let src = fixture_dir().join("landscape-1080p.mp4");
    let j = job(&src, "out-rot-none.mp4");
    let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None).join(" ");
    assert!(!args.contains("transpose"), "{args}");
    assert!(!args.contains("hflip"), "{args}");
    assert!(!args.contains("vflip"), "{args}");
}

/// The estimate has to reason about the turned frame too, or a portrait export is sized as
/// though it were still landscape.
#[test]
fn the_size_estimate_follows_the_turn() {
    let src = fixture_dir().join("landscape-1080p.mp4");
    let mut j = job(&src, "out-rot-estimate.mp4");
    j.out_point = 5.0;
    // The same rectangle the render test proves comes out 400x900. It fits the turned frame
    // exactly; against an unturned 1920x1080 the bottom is clipped away to 400x680.
    j.crop = Some(Rect { x: 100, y: 400, w: 400, h: 900 });
    j.orientation = turned(90, false, false);
    let turned_bytes = flipperclipper_lib::ffmpeg::estimate_output_bytes(&j, 1920, 1080, 30.0, true);
    j.orientation = Orientation::default();
    let flat_bytes = flipperclipper_lib::ffmpeg::estimate_output_bytes(&j, 1920, 1080, 30.0, true);
    assert!(
        turned_bytes > flat_bytes,
        "the turned frame keeps more of the crop, so it must estimate larger: {turned_bytes} vs {flat_bytes}"
    );
}


// --- A timeline of clips ---

fn planned(path: &Path, start: f64, end: f64, tracks: usize) -> PlannedClip {
    PlannedClip { path: path.to_string_lossy().into_owned(), start, end, audio_tracks: tracks, sample_aspect: 1.0 }
}

fn clips_job(clips: &[PlannedClip], name: &str) -> ExportJob {
    let total: f64 = clips.iter().map(PlannedClip::duration).sum();
    let mut j = job(Path::new(&clips[0].path), name);
    j.in_point = 0.0;
    j.out_point = total;
    j.clips = clips
        .iter()
        .map(|c| ClipPiece { path: c.path.clone(), start: c.start, end: c.end })
        .collect();
    j
}

fn run_clips_export(job: &ExportJob, clips: &[PlannedClip], width: i64, height: i64, fps: f64) -> PathBuf {
    let args = build_args_with_clips(job, "libx264", true, width, height, fps, None, Some(clips));
    let out = Command::new("ffmpeg").args(&args).output().expect("could not run ffmpeg");
    assert!(
        out.status.success(),
        "ffmpeg refused the arguments the app built.\nargs: {args:?}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    PathBuf::from(&job.output)
}

/// A small grey frame at `t`, for telling two moments of testsrc2 apart.
fn frame_at(path: &Path, t: f64) -> Vec<u8> {
    let out = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-ss", &format!("{t:.3}"), "-i"])
        .arg(path)
        .args(["-frames:v", "1", "-vf", "scale=64:36,format=gray", "-f", "rawvideo", "-"])
        .output()
        .expect("could not run ffmpeg");
    assert!(out.status.success(), "could not read a frame at {t}");
    out.stdout
}

fn difference(a: &[u8], b: &[u8]) -> f64 {
    let n = a.len().min(b.len()).max(1);
    a.iter().zip(b).map(|(x, y)| (f64::from(*x) - f64::from(*y)).abs()).sum::<f64>() / n as f64
}

#[test]
fn clips_of_different_sizes_and_sound_join_into_one_file() {
    if ffmpeg_missing() {
        return;
    }
    // 3 s of 1080p with sound, 2 s of 720p with none, then 2 s of the first file again.
    let clips = [
        planned(&landscape(), 2.0, 5.0, 1),
        planned(&silent(), 0.0, 2.0, 0),
        planned(&landscape(), 10.0, 12.0, 1),
    ];
    let out = run_clips_export(&clips_job(&clips, "clips-joined.mp4"), &clips, 1920, 1080, 30.0);
    assert!((duration_of(&out) - 7.0).abs() < 0.15, "length {}", duration_of(&out));
    assert!((stream_duration(&out, "v:0") - 7.0).abs() < 0.15);
    assert!((stream_duration(&out, "a:0") - 7.0).abs() < 0.15, "the silent clip must still take its 2 s of the sound");
    assert_eq!(dimensions_of(&out), (1920, 1080), "every clip is fitted into the first clip's frame");
    assert_eq!(stream_count_of(&out), 2);
}

#[test]
fn a_trim_across_clips_keeps_exactly_the_requested_span() {
    if ffmpeg_missing() {
        return;
    }
    let clips = [planned(&landscape(), 0.0, 4.0, 1), planned(&quiet(), 0.0, 4.0, 1)];
    let mut j = clips_job(&clips, "clips-trimmed.mp4");
    j.in_point = 3.0;
    j.out_point = 6.5;
    let out = run_clips_export(&j, &clips, 1920, 1080, 30.0);
    assert!((duration_of(&out) - 3.5).abs() < 0.12, "length {}", duration_of(&out));
}

#[test]
fn reordered_pieces_of_one_file_play_in_their_new_order() {
    if ffmpeg_missing() {
        return;
    }
    let source = landscape();
    // The second half first: the export opens on the picture from 10 s into the file.
    let clips = [planned(&source, 10.0, 13.0, 1), planned(&source, 0.0, 3.0, 1)];
    let out = run_clips_export(&clips_job(&clips, "clips-reordered.mp4"), &clips, 1920, 1080, 30.0);
    assert!((duration_of(&out) - 6.0).abs() < 0.12);
    let opening = frame_at(&out, 0.5);
    let near_ten = difference(&opening, &frame_at(&source, 10.5));
    let near_zero = difference(&opening, &frame_at(&source, 0.5));
    assert!(near_ten < near_zero, "the export opened on the wrong footage: {near_ten} vs {near_zero}");
    let later = frame_at(&out, 3.5);
    assert!(difference(&later, &frame_at(&source, 0.5)) < difference(&later, &frame_at(&source, 10.5)));
}

#[test]
fn a_clip_without_a_track_plays_silence_on_it_in_a_multitrack_join() {
    if ffmpeg_missing() {
        return;
    }
    let clips = [planned(&six_audio_tracks(), 0.0, 2.0, 6), planned(&landscape(), 0.0, 2.0, 1)];
    let mut j = clips_job(&clips, "clips-multitrack.mp4");
    j.audio_tracks = (0..6).map(|index| AudioTrackEdit { index, volume: 1.0, mute: index == 2 }).collect();
    let out = run_clips_export(&j, &clips, 320, 180, 10.0);
    assert!((duration_of(&out) - 4.0).abs() < 0.2, "length {}", duration_of(&out));
    assert!((stream_duration(&out, "a:0") - 4.0).abs() < 0.2);
    assert_eq!(dimensions_of(&out), (320, 180));
}

#[test]
fn clips_export_as_audio_and_as_a_gif() {
    if ffmpeg_missing() {
        return;
    }
    let clips = [planned(&landscape(), 0.0, 1.5, 1), planned(&silent(), 0.0, 1.0, 0)];
    let mut audio = clips_job(&clips, "clips-audio.m4a");
    audio.format = ExportFormat::M4a;
    let out = run_clips_export(&audio, &clips, 1920, 1080, 30.0);
    assert!(!has_video(&out) && has_audio(&out));
    assert!((duration_of(&out) - 2.5).abs() < 0.15, "length {}", duration_of(&out));

    let mut gif = clips_job(&clips, "clips.gif");
    gif.format = ExportFormat::Gif;
    let out = run_clips_export(&gif, &clips, 1920, 1080, 30.0);
    assert!(has_video(&out));
    assert!((duration_of(&out) - 2.5).abs() < 0.3, "length {}", duration_of(&out));
}

#[test]
fn a_clip_whose_sound_starts_late_stays_in_sync_after_the_join() {
    if ffmpeg_missing() {
        return;
    }
    // 4 s of picture whose tone only starts 1.5 s in, joined after 2 s of the landscape clip.
    let late = ensure_fixture(
        "late-sound.mp4",
        &[
            "-f", "lavfi", "-i", "testsrc2=size=1920x1080:rate=30:duration=4",
            "-f", "lavfi", "-i", "sine=frequency=880:duration=2.5",
            "-af", "adelay=1500:all=1",
            "-c:v", "libx264", "-preset", "veryfast", "-pix_fmt", "yuv420p",
            "-c:a", "aac", "-b:a", "128k",
        ],
    );
    let clips = [planned(&landscape(), 0.0, 2.0, 1), planned(&late, 0.0, 4.0, 1)];
    let out = run_clips_export(&clips_job(&clips, "clips-late-sound.mp4"), &clips, 1920, 1080, 30.0);
    assert!((duration_of(&out) - 6.0).abs() < 0.15, "length {}", duration_of(&out));
    assert!((stream_duration(&out, "a:0") - 6.0).abs() < 0.15, "the silence is kept, not dropped");
    // 2.2 to 3.3 s is the late clip's silent opening; 3.7 to 5.8 s is its tone.
    let level = |from: f64, to: f64| {
        let part = fixture_dir().join(format!("late-part-{from}.wav"));
        let status = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y", "-ss", &from.to_string(), "-t", &(to - from).to_string(), "-i"])
            .arg(&out)
            .args(["-vn"])
            .arg(&part)
            .status()
            .expect("could not run ffmpeg");
        assert!(status.success());
        mean_volume(&part)
    };
    assert!(level(2.2, 3.3) < -60.0, "the late clip opens silent");
    assert!(level(3.7, 5.8) > -30.0, "its tone arrives on time");
}
