//! Pure command-building and probe-parsing, so the whole export matrix is unit-testable
//! without ffmpeg installed. A wrong argument here produces a silently truncated or
//! unwatchable export rather than an error, which is what the tests below are for.
//!
//! Validation lives in export.rs: build_args builds exactly what the job says, including
//! combinations export.rs would refuse, so the tests can reach it with edge-case inputs.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Mutex, OnceLock};

use serde::{Deserialize, Serialize};

use crate::ramp::{self, SpeedPoint};
use crate::sequence::{self, Canvas, ClipPiece, PlannedClip};
use serde_json::Value;

/// A rectangle in *source* pixels, in display orientation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    pub x: i64,
    pub y: i64,
    pub w: i64,
    pub h: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaInfo {
    pub path: String,
    pub duration: f64,
    pub width: i64,
    pub height: i64,
    pub fps: f64,
    pub rotation: i64,
    /// Width over height of one stored pixel, as shown after the rotation. 1 for square pixels.
    pub sample_aspect: f64,
    pub has_audio: bool,
    pub video_codec: String,
    pub audio_codec: Option<String>,
    pub audio_tracks: Vec<AudioTrackInfo>,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AudioTrackInfo {
    pub index: usize,
    pub title: Option<String>,
    pub codec: String,
    pub channels: i64,
}

/// The lowercase serde names are the exact strings the frontend's ExportFormat union uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExportFormat {
    Mp4,
    Mkv,
    Mov,
    Webm,
    Gif,
    Mp3,
    M4a,
    Wav,
    Flac,
    Ogg,
    Opus,
}

impl ExportFormat {
    /// The whole audio-only branch keys off this, so a format missed here would go down the
    /// video path and hand libx264 an .mp3 output.
    pub fn is_audio(self) -> bool {
        matches!(
            self,
            ExportFormat::Mp3
                | ExportFormat::M4a
                | ExportFormat::Wav
                | ExportFormat::Flac
                | ExportFormat::Ogg
                | ExportFormat::Opus
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QualityPreset {
    High,
    Balanced,
    Small,
    /// Size-targeted: the byte budget comes from ExportJob::target_mb rather
    /// than from the preset, which is why this variant carries no number.
    Fit,
}

/// The nine places a text overlay can sit. A grid rather than free coordinates: it is one
/// click, and it stays where it was put whatever the frame's shape turns out to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TextAnchorX {
    Left,
    Center,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TextAnchorY {
    Top,
    Middle,
    Bottom,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TextOverlay {
    /// Taken exactly as typed. It never enters the filtergraph - see drawtext_filter.
    pub text: String,
    /// Fraction of the frame height, so one setting reads the same at 1080p and 480p.
    pub size: f64,
    /// '#rrggbb'.
    pub color: String,
    /// 0 - 1.
    pub opacity: f64,
    pub anchor_x: TextAnchorX,
    pub anchor_y: TextAnchorY,
    pub boxed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RedactMode {
    Blur,
    Pixelate,
    Box,
}

/// One keyframe of a redaction: a rectangle in fractions of the exported frame (the crop when
/// there is one), at a moment on the source timeline.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct RedactKey {
    pub t: f64,
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    /// Shown from this keyframe until the next.
    pub on: bool,
}

/// One region of the frame hidden by a blur, a pixelation or a solid box. The rectangle moves
/// in a straight line between keyframes and visibility switches at each one; before the first
/// and after the last, the nearest keyframe holds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Redact {
    pub mode: RedactMode,
    /// Blur sigma or pixel block size, in source pixels. Unused by Box.
    pub strength: f64,
    pub keys: Vec<RedactKey>,
}

/// One keyframe of an effect dial, at a moment on the source timeline.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ValueKey {
    pub t: f64,
    /// The dial's value, in the same units as the effect's own field. For text, the opacity.
    pub v: f64,
    /// On from this keyframe until the next.
    pub on: bool,
}

/// Each dial's keyframes. Empty is the dial alone for the whole clip. The value moves in a
/// straight line between keyframes and on/off switches at each one.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EffectKeys {
    pub brightness: Vec<ValueKey>,
    pub contrast: Vec<ValueKey>,
    pub saturation: Vec<ValueKey>,
    pub hue: Vec<ValueKey>,
    pub blur: Vec<ValueKey>,
    pub vignette: Vec<ValueKey>,
    pub text: Vec<ValueKey>,
}

/// The quick-effects tab, resolved: None is off. Container-level `default` so a job built
/// before this existed - or by anything that leaves the block out - deserialises to no effects
/// rather than failing.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Effects {
    /// Gaussian sigma, in source pixels.
    pub blur: Option<f64>,
    /// Linear multipliers; 1 is unchanged.
    pub brightness: Option<f64>,
    pub contrast: Option<f64>,
    pub saturation: Option<f64>,
    /// Degrees.
    pub hue: Option<f64>,
    /// 0 - 1, scaled onto the lens angle vignette actually takes.
    pub vignette: Option<f64>,
    /// Seconds, on the exported timeline - after the trim and the speed change.
    pub fade_in: Option<f64>,
    pub fade_out: Option<f64>,
    pub text: Option<TextOverlay>,
    pub redact: Vec<Redact>,
    pub keys: EffectKeys,
}

impl Effects {
    /// Whether anything at all is switched on. A stream copy cannot apply any of it.
    pub fn any(&self) -> bool {
        self.blur.is_some()
            || self.brightness.is_some()
            || self.contrast.is_some()
            || self.saturation.is_some()
            || self.hue.is_some()
            || self.vignette.is_some()
            || self.fade_in.is_some()
            || self.fade_out.is_some()
            || self.text.is_some()
            || !self.redact.is_empty()
    }
}

/// How the frame is turned before anything else happens to it.
///
/// At the HEAD of the chain, ahead of crop, so every coordinate downstream - the crop
/// rectangle, the text anchors, the vignette - is in the frame as the user sees it. The
/// alternative, turning last, would mean the crop rectangle arriving in one orientation and
/// being applied in another.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct Orientation {
    /// Quarter turns clockwise: 0, 90, 180 or 270. Anything else is treated as 0.
    pub rotate: i64,
    /// Mirrored left to right, applied after the turn.
    pub flip_h: bool,
    pub flip_v: bool,
}

impl Orientation {
    pub fn any(&self) -> bool {
        self.turns() != 0 || self.flip_h || self.flip_v
    }

    /// Quarter turns, normalised to 0..3. A negative or out-of-range value from a hand-built
    /// job becomes 0 rather than an invalid filter.
    fn turns(&self) -> i64 {
        match self.rotate {
            90 => 1,
            180 => 2,
            270 => 3,
            _ => 0,
        }
    }

    /// Whether width and height swap. Every size calculation downstream keys on this.
    pub fn swaps_axes(&self) -> bool {
        self.turns() % 2 == 1
    }

    /// transpose=1 is 90 clockwise and transpose=2 is 90 anticlockwise. 180 is two of the
    /// same, which is cheaper than the hflip,vflip pair and keeps one filter's rounding.
    fn filters(&self) -> Vec<String> {
        let mut parts: Vec<String> = Vec::new();
        match self.turns() {
            1 => parts.push("transpose=1".to_string()),
            2 => {
                parts.push("transpose=1".to_string());
                parts.push("transpose=1".to_string());
            }
            3 => parts.push("transpose=2".to_string()),
            _ => {}
        }
        // After the turn, so they mirror what the user is looking at rather than the source.
        if self.flip_h {
            parts.push("hflip".to_string());
        }
        if self.flip_v {
            parts.push("vflip".to_string());
        }
        parts
    }
}

/// How a fisheye lens maps the angle off its axis onto the picture: v360's input names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LensProjection {
    Equidistant,
    Equisolid,
    Stereographic,
    Orthographic,
}

impl LensProjection {
    fn v360(self) -> &'static str {
        match self {
            LensProjection::Equidistant => "fisheye",
            LensProjection::Equisolid => "equisolid",
            LensProjection::Stereographic => "sg",
            LensProjection::Orthographic => "og",
        }
    }
}

/// What the source picture is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DistortFrom {
    Fisheye,
    Normal,
    Equirect,
}

/// What the Distortion effect draws, as v360's output names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DistortTo {
    Normal,
    Panorama,
    Equirect,
    Fisheye,
    Planet,
}

impl DistortTo {
    fn v360(self) -> &'static str {
        match self {
            DistortTo::Normal => "flat",
            DistortTo::Panorama => "cylindrical",
            DistortTo::Equirect => "e",
            DistortTo::Fisheye => "fisheye",
            DistortTo::Planet => "sg",
        }
    }
}

/// The Distortion effect. The circle is in turned frame pixels; the angles are v360's yaw,
/// pitch and roll in its default order, worked out by lens.ts.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LensJob {
    pub from: DistortFrom,
    pub cx: f64,
    pub cy: f64,
    pub r: f64,
    pub lens_fov: f64,
    pub projection: LensProjection,
    pub in_h_fov: f64,
    pub in_v_fov: f64,
    pub to: DistortTo,
    pub yaw: f64,
    pub pitch: f64,
    pub roll: f64,
    pub h_fov: f64,
    pub v_fov: f64,
    pub width: i64,
    pub height: i64,
    /// Rows v360 renders before the output's own are cut from them at crop_y: a normal view's
    /// rise. v360's v_offset stops at one tangent unit, which a wide view passes early.
    #[serde(default)]
    pub render_height: i64,
    #[serde(default)]
    pub crop_y: i64,
}

/// The output size of the Distortion effect: even, as the encoders need.
fn lens_size(lens: &LensJob) -> (i64, i64) {
    let even = |n: i64| (n.clamp(16, 8192) / 2) * 2;
    (even(lens.width), even(lens.height))
}

/// A number for a filter argument: three decimals at most, no trailing zeros, never "-0".
fn short_number(v: f64) -> String {
    let s = format!("{:.3}", v);
    let s = s.trim_end_matches('0').trim_end_matches('.').to_string();
    if s == "-0" {
        "0".to_string()
    } else {
        s
    }
}

/// The fisheye's circle cut out as a square and centred, black where it runs off the frame
/// and outside the circle. v360 maps its fisheye input's full width and height to the lens
/// field, so the square has to be exactly the circle's diameter, and it reads past the field
/// as if the picture went on, so everything outside the circle is masked to black. The mask
/// is drawn once and held for every frame: drawing it per frame took six times as long.
fn fisheye_square(lens: &LensJob, width: i64, height: i64) -> Vec<String> {
    let side = ((lens.r * 2.0).round() as i64).max(2);
    let side = side + side % 2;
    // Every edge on an even pixel: 4:2:0 chroma cannot be cut or padded at an odd one.
    let even = |v: i64| v - v.rem_euclid(2);
    let left = even((lens.cx - side as f64 / 2.0).round() as i64);
    let top = even((lens.cy - side as f64 / 2.0).round() as i64);
    let x0 = left.clamp(0, even(width));
    let y0 = top.clamp(0, even(height));
    let x1 = (left + side).clamp(0, even(width));
    let y1 = (top + side).clamp(0, even(height));
    let mut parts = Vec::new();
    if x1 - x0 >= 2 && y1 - y0 >= 2 {
        if x0 != 0 || y0 != 0 || x1 != width || y1 != height {
            parts.push(format!("crop={}:{}:{}:{}", x1 - x0, y1 - y0, x0, y0));
        }
        if x1 - x0 != side || y1 - y0 != side {
            parts.push(format!("pad={side}:{side}:{}:{}:black", x0 - left, y0 - top));
        }
    } else {
        // The circle lies wholly off the frame: what it sees is black.
        parts.push(format!("crop=2:2:0:0,scale={side}:{side},drawbox=c=black:t=fill"));
    }
    let c = short_number(side as f64 / 2.0 - 0.5);
    let rr = (side / 2) * (side / 2);
    parts.push(format!(
        "format=yuva420p[lenssq];color=c=white:s={side}x{side}:r=1:d=1,format=gray,geq=lum='if(lte((X-{c})*(X-{c})+(Y-{c})*(Y-{c}),{rr}),255,0)'[lensmask];[lenssq][lensmask]alphamerge"
    ));
    parts.push("premultiply=inplace=1".to_string());
    parts.push("format=yuv420p".to_string());
    parts
}

/// The Distortion effect: the source prepared for v360, then reprojected.
fn lens_filters(lens: &LensJob, width: i64, height: i64) -> Vec<String> {
    let (out_w, out_h) = lens_size(lens);
    let f = short_number;
    let mut parts = Vec::new();
    let input = match lens.from {
        DistortFrom::Fisheye => {
            parts.extend(fisheye_square(lens, width, height));
            format!(
                "input={}:ih_fov={}:iv_fov={}",
                lens.projection.v360(),
                f(lens.lens_fov),
                f(lens.lens_fov)
            )
        }
        DistortFrom::Normal => {
            // v360 fills what a normal camera never saw with its top-left pixel. Two black pixels
            // round the edge make that black, and the field grows to cover them.
            parts.push("pad=iw+4:ih+4:2:2:black".to_string());
            let widen = |fov: f64, size: i64| {
                let t = (fov.to_radians() / 2.0).tan() * (size + 4) as f64 / size.max(1) as f64;
                2.0 * t.atan().to_degrees()
            };
            format!(
                "input=flat:ih_fov={}:iv_fov={}",
                f(widen(lens.in_h_fov, width)),
                f(widen(lens.in_v_fov, height))
            )
        }
        DistortFrom::Equirect => "input=e".to_string(),
    };
    let render_h = if lens.render_height > out_h { (lens.render_height.min(16384) / 2) * 2 } else { out_h };
    parts.push(format!(
        "v360={}:output={}:h_fov={}:v_fov={}:yaw={}:pitch={}:roll={}:w={}:h={}:interp=cubic",
        input,
        lens.to.v360(),
        f(lens.h_fov),
        f(lens.v_fov),
        f(lens.yaw),
        f(lens.pitch),
        f(lens.roll),
        out_w,
        render_h
    ));
    if render_h > out_h {
        let y = lens.crop_y.clamp(0, render_h - out_h);
        parts.push(format!("crop={}:{}:0:{}", out_w, out_h, y));
    }
    // v360 hands back the input's sample aspect; the new frame has square pixels.
    parts.push("setsar=1".to_string());
    parts
}

/// The crop, or the lens view that takes its place, after the turn.
fn framing_filters(job: &ExportJob, width: i64, height: i64) -> Vec<String> {
    if let Some(lens) = job.lens.as_ref() {
        return lens_filters(lens, width, height);
    }
    job.crop
        .as_ref()
        .and_then(|r| normalize_crop(r, width, height))
        .map(|r| vec![format!("crop={}:{}:{}:{}", r.w, r.h, r.x, r.y)])
        .unwrap_or_default()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportJob {
    pub input: String,
    pub output: String,
    pub in_point: f64,
    pub out_point: f64,
    pub speed: f64,
    /// The speed curve on top of `speed`, on the source timeline. Empty is a flat 1.
    #[serde(default)]
    pub ramp: Vec<SpeedPoint>,
    /// Applied at the head of the chain, so `crop` is in the turned frame.
    #[serde(default)]
    pub orientation: Orientation,
    pub crop: Option<Rect>,
    /// A fisheye view in place of the crop. When set, `crop` is ignored.
    #[serde(default)]
    pub lens: Option<LensJob>,
    pub mute: bool,
    pub reverse: bool,
    /// EBU R128 loudness normalisation. Emitted before `volume`, which trims from there.
    pub normalize: bool,
    /// Linear gain, 1.0 = unchanged. export.rs bounds it to [0.0, 10.0].
    pub volume: f64,
    #[serde(default)]
    pub audio_tracks: Vec<AudioTrackEdit>,
    pub format: ExportFormat,
    pub quality: QualityPreset,
    /// Only read when quality is Fit. Decimal megabytes, not MiB - see
    /// target_bytes_for.
    pub target_mb: Option<f64>,
    pub lossless: bool,
    /// None follows the source. Otherwise the finished clip's *smaller*
    /// dimension, the way "1080p" names it whichever way up the frame is.
    pub output_height: Option<i64>,
    /// None lets the quality preset's CRF/CQ decide the rate.
    pub video_kbps: Option<i64>,
    #[serde(default)]
    pub effects: Effects,
    /// Empty for one file. Otherwise the clips in order, `input` is the first clip's file, and
    /// the trim, the speed curve and every keyframe are times on the timeline they make.
    #[serde(default)]
    pub clips: Vec<ClipPiece>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AudioTrackEdit {
    pub index: usize,
    pub volume: f64,
    pub mute: bool,
}

/// Below this, H.264 stops holding detail and a fit-under-10-MB export turns into mush.
/// The low end of the usual 0.04-0.10 range for veryfast.
const BPP_FLOOR: f64 = 0.04;

/// The standard 16:9 widths, all even, so `-2` on the other axis yields an even height.
const SCALE_LADDER: [i64; 3] = [1280, 854, 640];

// --- Small formatting helpers ---

/// One digit is always kept after the point: `atempo=2` and `atempo=2.0` are the same to
/// ffmpeg, but only one of them looks like a rate.
fn fmt_num(v: f64) -> String {
    let mut s = format!("{:.6}", v);
    while s.ends_with('0') && !s.ends_with(".0") {
        s.pop();
    }
    s
}

/// Millisecond precision. A full `{}` of an f64 can print `1.7999999999999998`.
fn fmt_time(v: f64) -> String {
    format!("{:.3}", v.max(0.0))
}

// --- Pure math ---

/// The progress reader divides ffmpeg's `out_time` by this, so a zero would produce NaN.
pub fn output_duration(job: &ExportJob) -> f64 {
    if job.speed <= 0.0 {
        return 0.0;
    }
    if !ramp::has_ramp(&job.ramp) {
        return ((job.out_point - job.in_point) / job.speed).max(0.0);
    }
    ramp::ramped_duration(&job.ramp, job.speed, job.in_point, job.out_point)
}

/// The curve cut into pieces across this job's trim. Every ramp-aware caller starts here.
fn ramp_segments(job: &ExportJob) -> Vec<ramp::Segment> {
    ramp::segments(&job.ramp, job.speed, job.in_point, job.out_point)
}

/// Above this a reported rate is a container timebase, not a frame rate.
const MAX_FPS: f64 = 240.0;

/// The retiming filters: one division at a single speed, a nested expression under a curve,
/// and nothing at all when neither changes the timing.
///
/// A curve also needs its frame rate settling. A single speed leaves a clip that is evenly
/// spaced, just at a different rate, and the muxer writes that as it stands. A curve leaves
/// frames bunched where it ran fast and spread where it ran slow, and ffmpeg's own conversion
/// to a constant rate overshoots: measured on a five-part ramp, 5.967s of picture against a
/// predicted 5.914s. The audio is padded to the prediction, so that gap is the two of them
/// coming apart. An explicit fps brings it inside half a frame.
fn retime_filters(job: &ExportJob, fps: f64) -> Vec<String> {
    if ramp::has_ramp(&job.ramp) {
        if let Some(expr) = ramp::setpts_expression(&ramp_segments(job)) {
            // Quoted inside the graph: the expression is full of commas, which separate
            // filters, and ffmpeg reads everything after the first one as the next filter.
            let mut parts = vec![format!("setpts='({})/TB'", expr)];
            if fps > 0.0 {
                parts.push(format!("fps={}", fmt_num(fps.min(MAX_FPS))));
            }
            return parts;
        }
    }
    if (job.speed - 1.0).abs() > 1e-9 {
        return vec![format!("setpts=PTS/{}", fmt_num(job.speed))];
    }
    Vec::new()
}

/// The source window, which the speed change does not alter. Keeping it separate from
/// output_duration is the whole reason the trim survives a speed change.
fn source_duration(job: &ExportJob) -> f64 {
    (job.out_point - job.in_point).max(0.0)
}

/// atempo refuses factors below 0.5 and errors rather than clamping, so the slow end is a
/// chain of 0.5 stages. The fast end chains 2.0 stages too, though ffmpeg 7 accepts up to 100
/// in one: a big stage widens the WSOLA window in proportion and smears transients. Empty at
/// 1x, because `atempo=1.0` would force a needless resample.
pub fn atempo_chain(speed: f64) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    if !speed.is_finite() || speed <= 0.0 {
        return parts;
    }
    let mut remaining = speed;
    while remaining > 2.0 + 1e-9 {
        parts.push("atempo=2.0".to_string());
        remaining /= 2.0;
    }
    while remaining < 0.5 - 1e-9 {
        parts.push("atempo=0.5".to_string());
        remaining *= 2.0;
    }
    if (remaining - 1.0).abs() > 1e-9 {
        parts.push(format!("atempo={}", fmt_num(remaining)));
    }
    parts
}

/// One pass of EBU R128, at the target streaming services and chat clients settle around.
/// TP=-1.5 is a true-peak ceiling, so the gain it works out cannot clip however quiet the
/// source was. That holds only as far as the filter: `volume` rides after it, and 1.5 dB of
/// headroom is spent at a trim of about 119%.
pub(crate) const LOUDNORM: &str = "loudnorm=I=-16:TP=-1.5:LRA=11";

/// The level LOUDNORM aims at, in LUFS. The preview turns the gap between this and a file's
/// measured loudness into one fixed gain.
pub(crate) const LOUDNORM_TARGET_LUFS: f64 = -16.0;

/// The normalising chain. loudnorm fed three seconds of digital silence waits for sound at no
/// gain and then climbs by half a decibel a second, which left a quiet clip 20 dB under the
/// target. Noise near -100 dBFS under those seconds, with a threshold below it, starts it
/// properly. It hands on 192 kHz whatever it was given: left alone that makes a WAV four times
/// the size, and an AAC at 96 kHz that spends its bitrate on what nobody hears.
fn normalize_filters() -> [String; 3] {
    [
        "aeval='val(ch)+0.00004*(random(ch)-0.5)':c=same:enable='lt(t,3.2)'".to_string(),
        format!("{LOUDNORM}:measured_thresh=-99"),
        "aresample=48000".to_string(),
    ]
}

/// The filters that carry a speed curve through the audio.
///
/// rubberband takes the whole of the app's speed range in one stage, so the curve drives it
/// directly and a moment at 1x passes through at tempo 1. atempo cannot: it needs fixed stages
/// underneath the driven one, and those fight it - measured on pink noise, a 2x speed-up
/// cancelled by a 0.5x slow-down already drops waveform correlation with the source to 0.23,
/// and the chain a slow curve needs took a run of transients down to one detectable in twelve.
/// So rubberband is used wherever the build has it, and atempo is what is left when it does not.
fn ramp_audio(job: &ExportJob) -> Option<Vec<String>> {
    let segments = ramp_segments(job);
    if surely_has_filter("rubberband") {
        return ramp::rubberband_stages(&segments, ramp::AUDIO_STEP_SECONDS);
    }
    ramp::audio_stages(&segments, ramp::AUDIO_STEP_SECONDS)
}

/// areverse has to buffer the entire stream before it can emit a sample, so it sits last,
/// where a sped-up export hands it the shortened stream. volume is omitted at 1.0 for the
/// same reason atempo is: a no-op filter still costs a resample pass.
fn audio_filters(job: &ExportJob) -> Vec<String> {
    let ramped = ramp::has_ramp(&job.ramp);
    // A curve too wide for atempo to follow falls back to the single speed. export.rs refuses
    // that job before it gets here, so this only decides what a hand-built one does: run the
    // audio at the base speed rather than emit a graph ffmpeg would reject.
    let mut parts = if ramped {
        ramp_audio(job).unwrap_or_else(|| atempo_chain(job.speed))
    } else {
        atempo_chain(job.speed)
    };
    if job.normalize {
        parts.extend(normalize_filters());
    }
    if (job.volume - 1.0).abs() > 1e-9 {
        parts.push(format!("volume={}", fmt_num(job.volume)));
    }
    if job.reverse {
        parts.push("areverse".to_string());
    }
    // After areverse, where "the start" finally means the start of what will be heard.
    parts.extend(fade_filters(&job.effects, output_duration(job), false));
    if ramped {
        // atempo loses a fraction of a millisecond at every tempo change, so the audio comes
        // out a little short of the length the video's own expression works out to. Padded and
        // cut to that length, the two end together; asetpts then rebuilds the timestamps from
        // the sample count, which atrim on its own would leave with a hole where it cut.
        let duration = output_duration(job);
        if duration > 0.0 {
            parts.push("apad".to_string());
            parts.push(format!("atrim=end={}", fmt_time(duration)));
            parts.push("asetpts=N/SR/TB".to_string());
        }
    }
    parts
}

fn active_audio_tracks(job: &ExportJob) -> Vec<&AudioTrackEdit> {
    job.audio_tracks.iter().filter(|track| !track.mute).collect()
}

pub fn audio_mix_filter(tracks: &[AudioTrackEdit]) -> Option<(String, String)> {
    audio_mix_filter_from(tracks, |index| format!("[0:a:{}]", index))
}

/// The mix, reading each track from the pad `input` names: a file's stream, or a joined
/// timeline's `[sa<N>]`.
pub fn audio_mix_filter_from(
    tracks: &[AudioTrackEdit],
    input: impl Fn(usize) -> String,
) -> Option<(String, String)> {
    let active: Vec<&AudioTrackEdit> = tracks.iter().filter(|track| !track.mute).collect();
    if active.is_empty() {
        return None;
    }

    let mut stages = Vec::new();
    let mut labels = Vec::new();
    for (position, track) in active.iter().enumerate() {
        let label = format!("track{}", position);
        stages.push(format!(
            "{}aresample=async=1:first_pts=0,aformat=channel_layouts=stereo,volume={}[{}]",
            input(track.index),
            fmt_num(track.volume),
            label
        ));
        labels.push(format!("[{}]", label));
    }

    if labels.len() == 1 {
        stages.push(format!("{}anull[mixed]", labels[0]));
    } else {
        stages.push(format!(
            "{}amix=inputs={}:normalize=0[mixed]",
            labels.join(""),
            labels.len()
        ));
    }
    Some((stages.join(";"), "[mixed]".to_string()))
}

fn custom_audio_graph(job: &ExportJob) -> Option<(String, String)> {
    custom_audio_graph_from(job, |index| format!("[0:a:{}]", index))
}

fn custom_audio_graph_from(job: &ExportJob, source: impl Fn(usize) -> String) -> Option<(String, String)> {
    if job.audio_tracks.is_empty() || job.mute {
        return None;
    }
    let (mut graph, input) = audio_mix_filter_from(&job.audio_tracks, source)?;
    let filters = audio_filters(job);
    if !filters.is_empty() {
        graph.push(';');
        graph.push_str(&format!("{}{}[aout]", input, filters.join(",")));
        return Some((graph, "[aout]".to_string()));
    }
    Some((graph, input))
}

// --- Quick effects ---

/// The strongest vignette the slider can ask for. `vignette` clips its angle at PI/2, which is
/// a black frame with a bright dot in it; PI/2.5 is heavy but still a picture.
const VIGNETTE_MAX_ANGLE: f64 = std::f64::consts::PI / 2.5;
const _: () = assert!(VIGNETTE_MAX_ANGLE < std::f64::consts::FRAC_PI_2);

/// The gap drawtext leaves at an edge, as a fraction of frame height - height on both axes, so
/// the margin looks square rather than stretching with a wide frame. overlay.ts places the
/// preview with the same fraction.
const TEXT_MARGIN: &str = "h*0.04";

/// The plate's border around the text, same units.
const TEXT_PLATE_BORDER: &str = "h*0.012";

const TEXT_PLATE_COLOR: &str = "black@0.45";

/// The file drawtext reads the overlay text from, named relative to ffmpeg's working
/// directory. **export.rs writes this file and sets the child's cwd to the folder holding it,
/// and the two have to stay in step**: a path in a filtergraph has to be quoted, and a quoted
/// path cannot express an apostrophe - which a Windows user name is allowed to contain. A bare
/// filename resolved from the cwd sidesteps the escaping rules entirely.
pub const OVERLAY_TEXT_FILE: &str = "flipperclipper-overlay.txt";

/// A keyframed dial: the filter instance it lives in and the options a command sets.
struct KeyedDial<'a> {
    keys: &'a [ValueKey],
    target: &'static str,
    options: &'static [&'static str],
}

/// The dials that move by command, each switched on and keyframed. The vignette is not here:
/// its filter takes no commands, so it gets an expression instead.
fn keyed_dials(fx: &Effects) -> Vec<KeyedDial<'_>> {
    let mut dials = Vec::new();
    for (value, keys, target, options) in [
        (fx.brightness, &fx.keys.brightness, "colorchannelmixer@fcxb", &["rr", "gg", "bb"][..]),
        (fx.contrast, &fx.keys.contrast, "eq@fcxc", &["contrast"][..]),
        (fx.saturation, &fx.keys.saturation, "eq@fcxs", &["saturation"][..]),
        (fx.hue, &fx.keys.hue, "hue@fcxh", &["h"][..]),
        // gblur copies sigma into sigmaV once, at startup, so a command has to set both.
        (fx.blur, &fx.keys.blur, "gblur@fcxg", &["sigma", "sigmaV"][..]),
    ] {
        if value.is_some() && !keys.is_empty() {
            dials.push(KeyedDial { keys, target, options });
        }
    }
    dials
}

/// Whether any picture dial is keyframed. Then the effects run on the source clock, ahead of
/// the speed change, like the redactions: their keyframes are on the source timeline.
fn effects_keyed(fx: &Effects) -> bool {
    !keyed_dials(fx).is_empty() || (fx.vignette.is_some() && !fx.keys.vignette.is_empty())
}

/// The value and on/off at source time `t`. Before the first keyframe and after the last, the
/// nearest one holds.
fn value_at(keys: &[ValueKey], t: f64) -> (f64, bool) {
    let (Some(first), Some(last)) = (keys.first(), keys.last()) else {
        return (0.0, false);
    };
    if t <= first.t {
        return (first.v, first.on);
    }
    if t >= last.t {
        return (last.v, last.on);
    }
    let i = keys.windows(2).position(|w| w[1].t > t).unwrap_or(0);
    let (a, b) = (keys[i], keys[i + 1]);
    let f = if b.t > a.t { (t - a.t) / (b.t - a.t) } else { 0.0 };
    (a.v + (b.v - a.v) * f, a.on)
}

fn sorted_values(keys: &[ValueKey]) -> Vec<ValueKey> {
    let mut keys = keys.to_vec();
    keys.sort_by(|a, b| a.t.total_cmp(&b.t));
    keys
}

/// The stretches of a `duration`-long stream where keyframes at these (time, on) pairs have
/// the effect on. Times are on the stream's clock already; on/off is a step at each one.
fn on_spans(keys: &[(f64, bool)], duration: f64) -> Vec<(f64, f64)> {
    let mut spans: Vec<(f64, f64)> = Vec::new();
    if keys.is_empty() {
        return spans;
    }
    let mut edges: Vec<f64> = vec![0.0];
    edges.extend(keys.iter().map(|k| k.0.clamp(0.0, duration)));
    edges.push(duration);
    for i in 0..edges.len() - 1 {
        let on = keys[i.saturating_sub(1)].1;
        let (from, to) = (edges[i], edges[i + 1]);
        if on && to > from {
            match spans.last_mut() {
                Some(last) if (last.1 - from).abs() < 1e-9 => last.1 = to,
                _ => spans.push((from, to)),
            }
        }
    }
    spans
}

/// The `enable` expression for those stretches, or None when they cover the whole stream.
fn enable_expr(spans: &[(f64, f64)], duration: f64) -> Option<String> {
    let always = spans.len() == 1 && spans[0].0 <= 0.0 && spans[0].1 >= duration;
    (!always).then(|| {
        spans
            .iter()
            .map(|&(from, to)| match (from <= 0.0, to >= duration) {
                (true, _) => format!("lt(t,{})", fmt_num(to)),
                (_, true) => format!("gte(t,{})", fmt_num(from)),
                _ => format!("gte(t,{})*lt(t,{})", fmt_num(from), fmt_num(to)),
            })
            .collect::<Vec<_>>()
            .join("+")
    })
}

fn enable_option(enable: &Option<String>) -> String {
    enable.as_ref().map(|e| format!(":enable='{e}'")).unwrap_or_default()
}

/// The source frames of the trim: they sit on the k/fps grid from the file's start, and a trim
/// can begin between two of them.
fn source_frames(job: &ExportJob, fps: f64) -> (f64, i64, i64) {
    let fps = if fps.is_finite() && fps > 0.0 { fps } else { 30.0 };
    let first = (job.in_point * fps - 1e-6).ceil() as i64;
    let last = (job.out_point * fps).ceil() as i64;
    (fps, first, last)
}

/// When a command for source frame `k` goes out, on the stream's clock: half a frame early,
/// so it never lands just after the frame it belongs to.
fn command_time(job: &ExportJob, k: i64, fps: f64) -> f64 {
    ((k as f64 - 0.5) / fps - job.in_point).max(0.0)
}

/// A keyframed dial resolved against the trim.
struct DialPlan {
    /// The value at the first exported frame.
    start: f64,
    /// When it acts, on the stream's clock. None is always.
    enable: Option<String>,
    /// (stream time, value) whenever the value changes after the first frame.
    changes: Vec<(f64, String)>,
}

/// None when the keyframes never switch the effect on inside the trim.
fn dial_plan(job: &ExportJob, keys: &[ValueKey], fps: f64) -> Option<DialPlan> {
    let keys = sorted_values(keys);
    let duration = source_duration(job);
    let pairs: Vec<(f64, bool)> = keys.iter().map(|k| (k.t - job.in_point, k.on)).collect();
    let spans = on_spans(&pairs, duration);
    if spans.is_empty() {
        return None;
    }
    let (fps, first, last) = source_frames(job, fps);
    let start = value_at(&keys, first as f64 / fps).0;
    let mut changes = Vec::new();
    if keys.windows(2).any(|w| w[0].v != w[1].v) {
        let mut previous = fmt_num(start);
        for k in first + 1..last {
            let value = fmt_num(value_at(&keys, k as f64 / fps).0);
            if value != previous {
                changes.push((command_time(job, k, fps), value.clone()));
                previous = value;
            }
        }
    }
    Some(DialPlan { start, enable: enable_expr(&spans, duration), changes })
}

/// A value that moves in straight lines through (time, value) points and holds past both ends,
/// as an ffmpeg expression in `t`. A flat sum with one gated term per piece: ffmpeg refuses
/// expressions nested about 100 deep, which a chain of if() would reach.
fn lerp_expr(points: &[(f64, f64)]) -> String {
    let (Some(&(first_t, first_v)), Some(&(last_t, last_v))) = (points.first(), points.last()) else {
        return "0".to_string();
    };
    let mut terms = vec![format!("lt(t,{})*({})", fmt_num(first_t), fmt_num(first_v))];
    for w in points.windows(2) {
        let ((t0, v0), (t1, v1)) = (w[0], w[1]);
        if t1 <= t0 {
            continue;
        }
        let piece = if v1 != v0 {
            format!("{}+({})*(t-({}))/{}", fmt_num(v0), fmt_num(v1 - v0), fmt_num(t0), fmt_num(t1 - t0))
        } else {
            fmt_num(v0)
        };
        terms.push(format!("gte(t,{})*lt(t,{})*({piece})", fmt_num(t0), fmt_num(t1)));
    }
    terms.push(format!("gte(t,{})*({})", fmt_num(last_t), fmt_num(last_v)));
    terms.join("+")
}

/// The keyframes as (stream time, value) points across the trim: the value at each edge, and
/// every keyframe between. `clock` maps a source time inside the trim onto the stream.
fn trim_points(job: &ExportJob, keys: &[ValueKey], clock: impl Fn(f64) -> f64) -> Vec<(f64, f64)> {
    let keys = sorted_values(keys);
    let mut points = vec![(clock(job.in_point), value_at(&keys, job.in_point).0)];
    for k in keys.iter().filter(|k| k.t > job.in_point && k.t < job.out_point) {
        points.push((clock(k.t), k.v));
    }
    points.push((clock(job.out_point), value_at(&keys, job.out_point).0));
    points
}

/// Everything that repaints the pixels, in the order the preview's CSS filter applies the same
/// list. drawtext is not here: it goes in after the scale, so the text is rasterised at the
/// size it will be read at instead of being downsampled with the frame.
///
/// A keyframed dial gets a named instance that the sendcmd script moves, and an `enable` for
/// its off stretches. These run on the source clock, so build_args puts them ahead of the
/// speed change when any dial is keyframed.
fn effect_filters(job: &ExportJob, fps: f64) -> Vec<String> {
    let fx = &job.effects;
    let mut parts: Vec<String> = Vec::new();
    let keyed = |value: Option<f64>, keys: &[ValueKey]| value.is_some() && !keys.is_empty();

    // A multiply across RGB, which is what CSS brightness() does, so the preview and the file
    // agree. `eq`'s own brightness is an addition and would not. The cost is that ffmpeg
    // inserts a conversion either side of it - paid only when the dial is switched on.
    if let Some(k) = fx.brightness {
        if !keyed(fx.brightness, &fx.keys.brightness) {
            parts.push(format!("colorchannelmixer=rr={0}:gg={0}:bb={0}", fmt_num(k)));
        } else if let Some(plan) = dial_plan(job, &fx.keys.brightness, fps) {
            parts.push(format!(
                "colorchannelmixer@fcxb=rr={0}:gg={0}:bb={0}{1}",
                fmt_num(plan.start),
                enable_option(&plan.enable)
            ));
        }
    }

    // Two dials, one filter, one pass - unless either is keyframed, when each needs its own
    // on/off.
    if !keyed(fx.contrast, &fx.keys.contrast) && !keyed(fx.saturation, &fx.keys.saturation) {
        let mut eq: Vec<String> = Vec::new();
        if let Some(c) = fx.contrast {
            eq.push(format!("contrast={}", fmt_num(c)));
        }
        if let Some(sat) = fx.saturation {
            eq.push(format!("saturation={}", fmt_num(sat)));
        }
        if !eq.is_empty() {
            parts.push(format!("eq={}", eq.join(":")));
        }
    } else {
        for (value, keys, name, option) in [
            (fx.contrast, &fx.keys.contrast, "eq@fcxc", "contrast"),
            (fx.saturation, &fx.keys.saturation, "eq@fcxs", "saturation"),
        ] {
            let Some(v) = value else { continue };
            if keys.is_empty() {
                parts.push(format!("eq={option}={}", fmt_num(v)));
            } else if let Some(plan) = dial_plan(job, keys, fps) {
                parts.push(format!(
                    "{name}={option}={}{}",
                    fmt_num(plan.start),
                    enable_option(&plan.enable)
                ));
            }
        }
    }

    if let Some(degrees) = fx.hue {
        if !keyed(fx.hue, &fx.keys.hue) {
            parts.push(format!("hue=h={}", fmt_num(degrees)));
        } else if let Some(plan) = dial_plan(job, &fx.keys.hue, fps) {
            parts.push(format!("hue@fcxh=h={}{}", fmt_num(plan.start), enable_option(&plan.enable)));
        }
    }
    if let Some(sigma) = fx.blur {
        if !keyed(fx.blur, &fx.keys.blur) {
            parts.push(format!("gblur=sigma={}", fmt_num(sigma)));
        } else if let Some(plan) = dial_plan(job, &fx.keys.blur, fps) {
            parts.push(format!(
                "gblur@fcxg=sigma={}{}",
                fmt_num(plan.start),
                enable_option(&plan.enable)
            ));
        }
    }
    if let Some(strength) = fx.vignette {
        if !keyed(fx.vignette, &fx.keys.vignette) {
            parts.push(format!(
                "vignette=angle={}",
                fmt_num(strength * VIGNETTE_MAX_ANGLE)
            ));
        } else if let Some(plan) = dial_plan(job, &fx.keys.vignette, fps) {
            // vignette takes no commands, so its angle is an expression it works out per frame.
            let points: Vec<(f64, f64)> =
                trim_points(job, &fx.keys.vignette, |t| t - job.in_point)
                    .into_iter()
                    .map(|(t, v)| (t, v * VIGNETTE_MAX_ANGLE))
                    .collect();
            let angle = if plan.changes.is_empty() {
                fmt_num(plan.start * VIGNETTE_MAX_ANGLE)
            } else {
                format!("'{}':eval=frame", lerp_expr(&points))
            };
            parts.push(format!("vignette=angle={angle}{}", enable_option(&plan.enable)));
        }
    }
    parts
}

/// The sendcmd lines for the keyframed dials, on the stream's clock.
fn dial_commands(job: &ExportJob, fps: f64) -> Vec<(f64, String)> {
    let mut lines = Vec::new();
    for dial in keyed_dials(&job.effects) {
        let Some(plan) = dial_plan(job, dial.keys, fps) else { continue };
        for (at, value) in plan.changes {
            let command = dial
                .options
                .iter()
                .map(|option| format!("{} {option} {value}", dial.target))
                .collect::<Vec<_>>()
                .join(", ");
            lines.push((at, command));
        }
    }
    lines
}

/// The file sendcmd reads the keyframes' per-frame changes from (a moving redaction's box, a
/// keyframed dial's value), relative to ffmpeg's working directory - the same arrangement, and
/// the same folder, as OVERLAY_TEXT_FILE. drawbox's own x/y/w/h expressions are evaluated
/// once, not per frame, in the FFmpeg 6 builds still in use, so they are sent as commands.
pub const COMMANDS_FILE: &str = "flipperclipper-commands.cmd";

/// A rectangle in fractions to whole pixels of a `width` x `height` frame, rounded outward so
/// no selected pixel is left showing.
fn redact_rect(x: f64, y: f64, w: f64, h: f64, width: i64, height: i64) -> Rect {
    let span = |start: f64, len: f64, size: i64| -> (i64, i64) {
        let first = (start.clamp(0.0, 1.0) * size as f64).floor() as i64;
        let first = first.clamp(0, (size - 2).max(0));
        // The slack keeps 0.1 + 0.2 from reading as a hair past 0.3 and taking a column more.
        let end = ((start + len).clamp(0.0, 1.0) * size as f64 - 1e-6).ceil() as i64;
        (first, end.clamp(first + 2, size.max(first + 2)))
    };
    let (left, right) = span(x, w, width);
    let (top, bottom) = span(y, h, height);
    Rect { x: left, y: top, w: right - left, h: bottom - top }
}

/// The keyframes in time order, which is what every lookup below assumes.
fn sorted_keys(redact: &Redact) -> Vec<RedactKey> {
    let mut keys = redact.keys.clone();
    keys.sort_by(|a, b| a.t.total_cmp(&b.t));
    keys
}

/// The rectangle and visibility at source time `t`.
fn redact_state(keys: &[RedactKey], t: f64) -> (f64, f64, f64, f64, bool) {
    let pick = |k: &RedactKey| (k.x, k.y, k.w, k.h, k.on);
    let (Some(first), Some(last)) = (keys.first(), keys.last()) else {
        return (0.0, 0.0, 0.0, 0.0, false);
    };
    if t <= first.t {
        return pick(first);
    }
    if t >= last.t {
        return pick(last);
    }
    let i = keys.windows(2).position(|w| w[1].t > t).unwrap_or(0);
    let (a, b) = (keys[i], keys[i + 1]);
    let f = if b.t > a.t { (t - a.t) / (b.t - a.t) } else { 0.0 };
    let lerp = |p: f64, q: f64| p + (q - p) * f;
    (lerp(a.x, b.x), lerp(a.y, b.y), lerp(a.w, b.w), lerp(a.h, b.h), a.on)
}

/// One redaction, resolved against the frame and the trim.
struct RedactPlan {
    mode: RedactMode,
    strength: f64,
    /// Where the box starts, at the first exported frame.
    start: Rect,
    /// When it shows, on the stream's clock (0 at the in point). None is always.
    enable: Option<String>,
    /// (stream time, rectangle) whenever the rectangle changes after the first frame.
    moves: Vec<(f64, Rect)>,
}

/// Every redaction that shows at some point in the trim. `width` x `height` is the frame after
/// the crop; the stream's clock starts at the in point because the input is seeked with -ss.
fn redact_plans(job: &ExportJob, width: i64, height: i64, fps: f64) -> Vec<RedactPlan> {
    let duration = source_duration(job);
    let fps = if fps.is_finite() && fps > 0.0 { fps } else { 30.0 };
    // Positions are worked out on the source clock rather than from the in point, four times
    // per frame: a variable frame rate clip's frames fall between the average grid, and a box
    // then trails its target by at most an eighth of a frame's motion. On a constant rate
    // every frame still lands exactly on a sample.
    let (rate, first_sample, last_sample) = source_frames(job, fps * 4.0);
    let mut plans = Vec::new();

    for redact in &job.effects.redact {
        let keys = sorted_keys(redact);
        if keys.is_empty() {
            continue;
        }

        // Visibility is a step at each keyframe: the stretches where it is on, in stream time.
        let pairs: Vec<(f64, bool)> = keys.iter().map(|k| (k.t - job.in_point, k.on)).collect();
        let spans = on_spans(&pairs, duration);
        if spans.is_empty() {
            continue;
        }
        let enable = enable_expr(&spans, duration);

        let rect_at = |k: i64| {
            let (x, y, w, h, _) = redact_state(&keys, k as f64 / rate);
            redact_rect(x, y, w, h, width, height)
        };
        let start = rect_at(first_sample);
        let mut moves = Vec::new();
        let moving = keys.windows(2).any(|w| {
            (w[0].x, w[0].y, w[0].w, w[0].h) != (w[1].x, w[1].y, w[1].w, w[1].h)
        });
        if moving {
            let mut previous = start;
            for k in first_sample + 1..last_sample {
                let rect = rect_at(k);
                if rect != previous {
                    moves.push((command_time(job, k, rate), rect));
                    previous = rect;
                }
            }
        }
        plans.push(RedactPlan { mode: redact.mode, strength: redact.strength, start, enable, moves });
    }
    plans
}

/// Every per-frame change on the source clock: the moving redactions' boxes and the keyframed
/// dials' values. `width` x `height` is the frame after the crop.
fn command_lines(job: &ExportJob, width: i64, height: i64, fps: f64) -> Vec<(f64, String)> {
    let mut lines: Vec<(f64, String)> = Vec::new();
    for (i, plan) in redact_plans(job, width, height, fps).iter().enumerate() {
        for (at, r) in &plan.moves {
            lines.push((
                *at,
                format!(
                    "drawbox@fcr{i} x {}, drawbox@fcr{i} y {}, drawbox@fcr{i} w {}, drawbox@fcr{i} h {}",
                    r.x, r.y, r.w, r.h
                ),
            ));
        }
    }
    if effects_keyed(&job.effects) {
        lines.extend(dial_commands(job, fps));
    }
    lines
}

/// The sendcmd script, or None when nothing changes per frame. export.rs writes it to
/// COMMANDS_FILE, and build_args emits the sendcmd that reads it from the same plans. Commands
/// due at the same moment share one line.
pub fn filter_commands(job: &ExportJob, width: i64, height: i64, fps: f64) -> Option<String> {
    if job.lossless || job.format.is_audio() {
        return None;
    }
    let (width, height) = turned_size(job, width, height);
    let (width, height) = cropped_size(job, width, height);
    let mut lines = command_lines(job, width, height, fps);
    if lines.is_empty() {
        return None;
    }
    lines.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut merged: Vec<(String, String)> = Vec::new();
    for (at, command) in lines {
        let at = format!("{:.4}", at.max(0.0));
        match merged.last_mut() {
            Some(last) if last.0 == at => {
                last.1.push_str(", ");
                last.1.push_str(&command);
            }
            _ => merged.push((at, command)),
        }
    }
    Some(merged.into_iter().map(|(at, command)| format!("{at} {command};\n")).collect())
}

/// The filters that run on the source clock, after the crop and before anything retimes the
/// stream: the sendcmd that drives the keyframes, the redactions, and the effects when a dial
/// is keyframed. `width` x `height` is the frame after the crop.
fn source_clock_filters(job: &ExportJob, width: i64, height: i64, fps: f64) -> Vec<String> {
    let mut parts = Vec::new();
    if !command_lines(job, width, height, fps).is_empty() {
        parts.push(format!("sendcmd=f={COMMANDS_FILE}"));
    }
    parts.extend(redact_filters(job, width, height, fps));
    if effects_keyed(&job.effects) {
        parts.extend(effect_filters(job, fps));
    }
    parts
}

/// The effects when no dial is keyframed: after the speed change, so a sped-up clip grades
/// only the frames it keeps.
fn retimed_effect_filters(job: &ExportJob, fps: f64) -> Vec<String> {
    if effects_keyed(&job.effects) {
        return Vec::new();
    }
    effect_filters(job, fps)
}

/// The mask is cut with extractplanes rather than format=gray: split hands every branch the
/// same format, and FFmpeg 7.1 settled a gray branch by turning the whole picture gray.
///
/// The redaction filters for a frame of `width` x `height`, after the crop and before
/// anything retimes it. A black box is a drawbox. Blur and pixelate change a copy of the whole
/// frame and lay it back through a mask that is white only inside the box, so the box can move
/// and resize while the filter graph stays fixed.
fn redact_filters(job: &ExportJob, width: i64, height: i64, fps: f64) -> Option<String> {
    let plans = redact_plans(job, width, height, fps);
    if plans.is_empty() {
        return None;
    }
    let mut parts: Vec<String> = Vec::new();
    for (i, plan) in plans.iter().enumerate() {
        let r = plan.start;
        let enable = enable_option(&plan.enable);
        let place = format!("drawbox@fcr{i}=x={}:y={}:w={}:h={}", r.x, r.y, r.w, r.h);
        let changed = match plan.mode {
            RedactMode::Box => {
                parts.push(format!("{place}:color=black:t=fill{enable}"));
                continue;
            }
            RedactMode::Blur => format!("gblur=sigma={}", fmt_num(plan.strength)),
            RedactMode::Pixelate => {
                let block = (plan.strength.round() as i64).max(1);
                format!(
                    "scale={}:{}:flags=area,scale={width}:{height}:flags=neighbor",
                    (width / block).max(1),
                    (height / block).max(1)
                )
            }
        };
        parts.push(format!(
            "split=3[fcm{i}][fcp{i}][fck{i}];[fcp{i}]{changed}[fcq{i}];\
             [fck{i}]extractplanes=y,drawbox=x=0:y=0:w=iw:h=ih:color=black:t=fill,\
             {place}:color=white:t=fill{enable}[fcn{i}];\
             [fcq{i}][fcn{i}]alphamerge[fca{i}];[fcm{i}][fca{i}]overlay"
        ));
    }
    Some(parts.join(","))
}

/// Fades are timed on the finished clip, so they are emitted after reverse - the last filter
/// that changes what "the start" means. Empty on a clip with no duration to fade across.
fn fade_filters(fx: &Effects, total: f64, video: bool) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    if !total.is_finite() || total <= 0.0 {
        return parts;
    }
    let name = if video { "fade" } else { "afade" };

    if let Some(seconds) = fx.fade_in.filter(|s| *s > 0.0) {
        parts.push(format!(
            "{}=t=in:st=0:d={}",
            name,
            fmt_time(seconds.min(total))
        ));
    }
    if let Some(seconds) = fx.fade_out.filter(|s| *s > 0.0) {
        let duration = seconds.min(total);
        parts.push(format!(
            "{}=t=out:st={}:d={}",
            name,
            fmt_time((total - duration).max(0.0)),
            fmt_time(duration)
        ));
    }
    parts
}

/// The text overlay. `font` is an absolute path and does go into the graph, quoted with its
/// drive colon escaped - the Windows font directory is a system path, so it carries none of
/// the characters that form cannot express. The text itself never appears here at all: it is
/// read from OVERLAY_TEXT_FILE, and `expansion=none` stops ffmpeg reading `%{...}` or
/// backslashes inside it, so a colon, a quote or a percent sign in the user's words is drawn
/// rather than parsed.
fn drawtext_filter(overlay: &TextOverlay, font: &Path) -> String {
    let x = match overlay.anchor_x {
        TextAnchorX::Left => format!("x={}", TEXT_MARGIN),
        TextAnchorX::Center => "x=(w-text_w)/2".to_string(),
        TextAnchorX::Right => format!("x=w-text_w-{}", TEXT_MARGIN),
    };
    let y = match overlay.anchor_y {
        TextAnchorY::Top => format!("y={}", TEXT_MARGIN),
        TextAnchorY::Middle => "y=(h-text_h)/2".to_string(),
        TextAnchorY::Bottom => format!("y=h-text_h-{}", TEXT_MARGIN),
    };

    let mut parts = vec![
        format!("fontfile={}", graph_path(font)),
        format!("textfile={}", OVERLAY_TEXT_FILE),
        "expansion=none".to_string(),
        // Both are expressions against the frame, so neither needs the output size worked out.
        format!("fontsize=h*{}", fmt_num(overlay.size)),
        format!(
            "fontcolor={}@{}",
            ffmpeg_color(&overlay.color),
            fmt_num(overlay.opacity)
        ),
        x,
        y,
    ];
    if overlay.boxed {
        parts.push("box=1".to_string());
        parts.push(format!("boxcolor={}", TEXT_PLATE_COLOR));
        parts.push(format!("boxborderw={}", TEXT_PLATE_BORDER));
    }
    format!("drawtext={}", parts.join(":"))
}

/// How many extra points a text fade under a speed curve may add, across all its fades. Each is
/// about 90 characters of filter graph, and Windows refuses a command line past 32,767.
const TEXT_SAMPLE_BUDGET: f64 = 120.0;

/// The opacity as (finished clip time, value) points. The opacity moves in a straight line on
/// the source clock, and a speed curve bends that line on the finished clip, so under a curve
/// the fades between keyframes are sampled, at most once per source frame. TEXT_SAMPLE_BUDGET
/// is shared by each fade's length on the finished clip, where slow motion stretches it, and
/// every fade gets at least 8 points, so a short one keeps its shape.
fn text_points(job: &ExportJob, keys: &[ValueKey], fps: f64) -> Vec<(f64, f64)> {
    let source = trim_points(job, keys, |t| t);
    if !ramp::has_ramp(&job.ramp) {
        return source.into_iter().map(|(t, v)| (output_time(job, t), v)).collect();
    }
    let fps = if fps.is_finite() && fps > 0.0 { fps } else { 30.0 };
    let span = |s0: f64, s1: f64| (output_time(job, s1) - output_time(job, s0)).max(0.0);
    let fading: f64 = source
        .windows(2)
        .filter(|w| w[0].1 != w[1].1)
        .map(|w| span(w[0].0, w[1].0))
        .sum();
    let mut points = Vec::new();
    for w in source.windows(2) {
        let ((s0, v0), (s1, v1)) = (w[0], w[1]);
        points.push((output_time(job, s0), v0));
        if v0 != v1 && s1 > s0 {
            let share = (TEXT_SAMPLE_BUDGET * span(s0, s1) / fading).floor().max(8.0) as usize;
            let steps = (((s1 - s0) * fps).ceil() as usize).clamp(1, share);
            for i in 1..steps {
                let f = i as f64 / steps as f64;
                points.push((output_time(job, s0 + (s1 - s0) * f), v0 + (v1 - v0) * f));
            }
        }
    }
    if let Some(&(t, v)) = source.last() {
        points.push((output_time(job, t), v));
    }
    points
}

/// Where source time `t` lands on the finished clip, before any reverse. drawtext runs after
/// the speed change, so the text's keyframes are moved onto that clock.
fn output_time(job: &ExportJob, t: f64) -> f64 {
    let t = t.clamp(job.in_point, job.out_point);
    if ramp::has_ramp(&job.ramp) {
        return ramp::ramped_duration(&job.ramp, job.speed, job.in_point, t);
    }
    if job.speed > 0.0 {
        (t - job.in_point) / job.speed
    } else {
        t - job.in_point
    }
}

/// The text overlay, with its keyframes when it has any. On/off becomes an `enable`. A moving
/// opacity becomes drawtext's `alpha`, which would fade the plate as well, so the plate is
/// drawn by a pass of its own and keeps its fixed shade.
fn drawtext_filters(job: &ExportJob, overlay: &TextOverlay, font: &Path, fps: f64) -> Vec<String> {
    let keys = &job.effects.keys.text;
    if keys.is_empty() {
        return vec![drawtext_filter(overlay, font)];
    }
    let keys = sorted_values(keys);
    let total = output_duration(job);
    let pairs: Vec<(f64, bool)> = keys.iter().map(|k| (output_time(job, k.t), k.on)).collect();
    // A keyframe at or before the in point rules from the start, wherever it sits.
    let spans = on_spans(&pairs, total);
    if spans.is_empty() {
        return Vec::new();
    }
    let enable = enable_option(&enable_expr(&spans, total));
    let points = text_points(job, &keys, fps);
    if points.windows(2).all(|w| w[0].1 == w[1].1) {
        let steady = TextOverlay { opacity: points[0].1, ..overlay.clone() };
        return vec![format!("{}{enable}", drawtext_filter(&steady, font))];
    }
    let mut parts = Vec::new();
    if overlay.boxed {
        let plate = TextOverlay { opacity: 0.0, ..overlay.clone() };
        parts.push(format!("{}{enable}", drawtext_filter(&plate, font)));
    }
    let words = TextOverlay { opacity: 1.0, boxed: false, ..overlay.clone() };
    parts.push(format!(
        "{}:alpha='{}'{enable}",
        drawtext_filter(&words, font),
        lerp_expr(&points)
    ));
    parts
}

/// A path for a filtergraph: quoted, forward slashes, drive colon escaped. Measured against
/// ffmpeg 9 - unquoted, a backslash does not escape the colon and the parser reads everything
/// after the drive letter as the next option.
fn graph_path(path: &Path) -> String {
    format!(
        "'{}'",
        path.to_string_lossy().replace('\\', "/").replace(':', "\\:")
    )
}

/// ffmpeg wants 0xRRGGBB; the colour input hands over '#rrggbb'. Anything unreadable becomes
/// white, which is what the overlay would have defaulted to anyway.
fn ffmpeg_color(hex: &str) -> String {
    let body = hex.strip_prefix('#').unwrap_or(hex);
    if body.len() == 6 && body.chars().all(|c| c.is_ascii_hexdigit()) {
        format!("0x{}", body.to_ascii_lowercase())
    } else {
        "0xffffff".to_string()
    }
}

/// Chroma is subsampled 2x2, so an odd width, height or offset makes libx264 refuse the
/// filter or shift the colour planes half a pixel. The rectangle arrives from a mouse drag
/// and can land outside the frame, which ffmpeg treats as a hard error, so this clamp is the
/// whole definition of what an out-of-frame rectangle means. The extent comes from the
/// original *edges*: pulling the width across from the unclamped rect would turn x=-30 w=400
/// into a 400-wide crop of 0..400, 30px more than was dragged and every pixel shifted.
fn normalize_crop(rect: &Rect, width: i64, height: i64) -> Option<Rect> {
    if width < 2 || height < 2 {
        return None;
    }
    let left = rect.x.clamp(0, width);
    let top = rect.y.clamp(0, height);
    let right = (rect.x + rect.w.max(0)).clamp(0, width);
    let bottom = (rect.y + rect.h.max(0)).clamp(0, height);
    let mut w = (right - left).max(0);
    let mut h = (bottom - top).max(0);

    // Rounding the origin down only ever gives the rectangle more room, so it happens after the
    // extent is measured and cannot push the far edge back out of the frame.
    let x = left - left % 2;
    let y = top - top % 2;
    w -= w % 2;
    h -= h % 2;

    if w < 2 || h < 2 {
        return None;
    }
    Some(Rect { x, y, w, h })
}

/// See BPP_FLOOR: past a point, spending the budget on 1080p pixels means every one is wrong.
/// Steps down the ladder until the budget is comfortable or 640 is reached.
fn downscale_width(video_kbps: i64, width: i64, height: i64, fps: f64) -> Option<i64> {
    if width < 2 || height < 2 {
        return None;
    }
    let fps = if fps.is_finite() && fps > 0.0 {
        fps
    } else {
        30.0
    };
    let bpp = |w: i64, h: i64| -> f64 {
        let pixels_per_second = (w as f64) * (h as f64) * fps;
        if pixels_per_second <= 0.0 {
            return f64::INFINITY;
        }
        (video_kbps as f64 * 1000.0) / pixels_per_second
    };

    if bpp(width, height) >= BPP_FLOOR {
        return None;
    }

    let mut chosen = None;
    for candidate in SCALE_LADDER {
        if candidate >= width {
            continue;
        }
        // ffmpeg will compute the real height from `-2`; this is only the
        // estimate the bits-per-pixel test needs.
        let scaled_height = ((height as f64) * (candidate as f64) / (width as f64)).round() as i64;
        let scaled_height = (scaled_height.max(2) / 2) * 2;
        chosen = Some(candidate);
        if bpp(candidate, scaled_height) >= BPP_FLOOR {
            break;
        }
    }
    chosen
}

/// Rounds a computed dimension the way ffmpeg's `-2` does, so the estimator
/// measures the frame the encoder will actually be handed.
fn even_down(value: i64) -> i64 {
    (value.max(2) / 2) * 2
}

/// The requested number names the smaller dimension, so it lands on the height of a landscape
/// frame and the width of a portrait one; `-2` keeps the aspect and forces an even result.
/// None means no filter at all, which is both the never-upscale rule and the degenerate case.
fn explicit_scale(target: i64, width: i64, height: i64) -> Option<(String, i64, i64)> {
    if target < 2 || width < 2 || height < 2 {
        return None;
    }
    if width >= height {
        if target >= height {
            return None;
        }
        let scaled = even_down(((width as f64) * (target as f64) / (height as f64)).round() as i64);
        Some((format!("scale=-2:{}", target), scaled, target))
    } else {
        if target >= width {
            return None;
        }
        let scaled = even_down(((height as f64) * (target as f64) / (width as f64)).round() as i64);
        Some((format!("scale={}:-2", target), target, scaled))
    }
}

/// An explicit output height owns this step outright: the fit ladder does not add a second
/// scale on top of it, or override a request that was a no-op because it would have upscaled.
fn scale_step(
    job: &ExportJob,
    width: i64,
    height: i64,
    fps: f64,
    fit_kbps: Option<i64>,
) -> (Option<String>, i64, i64) {
    if let Some(target) = job.output_height {
        return match explicit_scale(target, width, height) {
            Some((filter, w, h)) => (Some(filter), w, h),
            None => (None, width, height),
        };
    }
    match fit_kbps.and_then(|kbps| downscale_width(kbps, width, height, fps)) {
        Some(scaled) => {
            let h = even_down(((height as f64) * (scaled as f64) / (width as f64)).round() as i64);
            (Some(format!("scale={}:-2", scaled)), scaled, h)
        }
        None => (None, width, height),
    }
}

/// The frame rate and width caps the gif chain applies per quality.
fn gif_caps(quality: QualityPreset) -> (i64, i64) {
    match quality {
        QualityPreset::High => (20, 640),
        QualityPreset::Small => (10, 360),
        // export.rs refuses a size target for gif before build_args runs; a total function here
        // beats a panic if that guard ever slips.
        _ => (15, 480),
    }
}

/// The frame after crop, which is what both the scale step and the estimator
/// measure against.
/// The source size as the frame is shown after the turn. The crop rectangle, the scale
/// ladder and the size estimate all work in this space, because the user drew the crop on a
/// turned picture and `transpose` runs before any of them.
pub fn turned_size(job: &ExportJob, width: i64, height: i64) -> (i64, i64) {
    if job.orientation.swaps_axes() {
        (height, width)
    } else {
        (width, height)
    }
}

fn cropped_size(job: &ExportJob, width: i64, height: i64) -> (i64, i64) {
    if let Some(lens) = job.lens.as_ref() {
        return lens_size(lens);
    }
    match job
        .crop
        .as_ref()
        .and_then(|r| normalize_crop(r, width, height))
    {
        Some(r) => (r.w, r.h),
        None => (width, height),
    }
}

// --- Encoder families ---

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EncoderFamily {
    X264,
    Nvenc,
    Qsv,
    Amf,
}

/// The frame sizes every hardware H.264 encoder takes. NVENC refuses a side over 4096, and one
/// under about 146 on an RTX 2080.
const HARDWARE_SIDES: std::ops::RangeInclusive<i64> = 160..=4096;

/// The encoder for this job: the one asked for, or software when the finished frame is a size
/// the hardware refuses, which would fail the export.
pub fn encoder_for<'a>(
    job: &ExportJob,
    encoder: &'a str,
    has_audio: bool,
    width: i64,
    height: i64,
    fps: f64,
) -> &'a str {
    let (width, height) = turned_size(job, width, height);
    let (width, height) = cropped_size(job, width, height);
    let fit_kbps = fit_video_kbps(job, has_audio && !job.mute);
    let (_, width, height) = scale_step(job, width, height, fps, fit_kbps);
    if HARDWARE_SIDES.contains(&width) && HARDWARE_SIDES.contains(&height) {
        encoder
    } else {
        "libx264"
    }
}

/// Appends a run of literal flags. Exists only so the assembly below reads as
/// the flag matrix it is instead of a wall of `.to_string()`.
fn push_all(args: &mut Vec<String>, items: &[&str]) {
    for item in items {
        args.push((*item).to_string());
    }
}

fn encoder_family(encoder: &str) -> EncoderFamily {
    if encoder.contains("nvenc") {
        EncoderFamily::Nvenc
    } else if encoder.contains("qsv") {
        EncoderFamily::Qsv
    } else if encoder.contains("amf") {
        EncoderFamily::Amf
    } else {
        EncoderFamily::X264
    }
}

/// 18 is visually transparent for most material, 23 is the encoder's default, 28 is where a
/// clip meant for a chat window stops being worth shrinking.
fn crf_for(quality: QualityPreset) -> i32 {
    match quality {
        QualityPreset::High => 18,
        QualityPreset::Small => 28,
        _ => 23,
    }
}

/// One step higher than the x264 numbers: the vendor quantiser scales are a different curve,
/// and matching CRF exactly produces larger files for no visible gain.
fn cq_for(quality: QualityPreset) -> i32 {
    match quality {
        QualityPreset::High => 19,
        QualityPreset::Small => 29,
        _ => 24,
    }
}

/// VP9's CRF scale runs 4-5 points looser than x264's for the same visual result.
fn vp9_crf_for(quality: QualityPreset) -> i32 {
    match quality {
        QualityPreset::High => 30,
        QualityPreset::Small => 38,
        _ => 34,
    }
}

fn audio_kbps_for(quality: QualityPreset) -> i32 {
    match quality {
        QualityPreset::High => 160,
        QualityPreset::Small => 96,
        // The size-target preset subtracts this audio allowance from the video budget.
        _ => 128,
    }
}

/// -movflags is private to that muxer, so ffmpeg aborts with "Option movflags not found" on a
/// .mkv or .webm - after the user has been through the save dialog. .m4a is in the family.
fn is_mp4_family(output: &str) -> bool {
    let lower = output.to_ascii_lowercase();
    lower.ends_with(".mp4")
        || lower.ends_with(".m4v")
        || lower.ends_with(".mov")
        || lower.ends_with(".m4a")
}

/// Discord's limit is 10 MiB, but plenty of places mean 10 x 10^6 by "10 MB". Targeting the
/// decimal value undershoots both readings.
fn target_bytes_for(job: &ExportJob) -> Option<u64> {
    if job.quality != QualityPreset::Fit {
        return None;
    }
    let mb = job.target_mb?;
    if !mb.is_finite() || mb <= 0.0 {
        return None;
    }
    Some((mb * 1_000_000.0).round() as u64)
}

/// Fit hands the entire budget to the audio - there is no video to share it with. The 32k
/// floor is libmp3lame's lowest MPEG-1 Layer III rate; it rejects anything under it.
fn fit_audio_kbps(job: &ExportJob) -> Option<i64> {
    let bytes = target_bytes_for(job)?;
    let duration = output_duration(job);
    if duration <= 0.0 {
        return None;
    }
    Some(((bytes as f64 * 8.0 * 0.93) / duration / 1000.0).max(32.0).round() as i64)
}

/// Stepped per codec rather than sharing one table: 96k opus is comparable to 128k mp3, so
/// shared numbers would make "small" mean different things. wav and flac are told nothing.
fn audio_only_kbps(job: &ExportJob) -> i64 {
    let fit = fit_audio_kbps(job);
    let by_quality = |high: i64, balanced: i64, small: i64| -> i64 {
        fit.unwrap_or(match job.quality {
            QualityPreset::High => high,
            QualityPreset::Small => small,
            _ => balanced,
        })
    };
    match job.format {
        ExportFormat::Mp3 => by_quality(256, 192, 128),
        ExportFormat::M4a => by_quality(256, 160, 96),
        ExportFormat::Opus => by_quality(192, 128, 96),
        ExportFormat::Ogg => by_quality(224, 160, 112),
        ExportFormat::Wav => 1536,
        ExportFormat::Flac => 900,
        _ => 0,
    }
}

/// webm carries opus at a flat 128k - transparent at any preset - while aac keeps its dial.
fn video_path_audio_kbps(job: &ExportJob) -> i64 {
    if job.format == ExportFormat::Webm {
        128
    } else {
        audio_kbps_for(job.quality) as i64
    }
}

/// The 0.93 is container-overhead headroom: MP4 boxes, packet headers and the encoder
/// overshooting its own target come out of the same budget, and 10.2 MB fails as hard as 20.
fn fit_video_kbps(job: &ExportJob, keep_audio: bool) -> Option<i64> {
    let target_bytes = target_bytes_for(job)?;
    let duration = output_duration(job);
    let audio_bits = if keep_audio {
        video_path_audio_kbps(job) as f64 * 1000.0 * duration
    } else {
        0.0
    };
    let kbps = if duration > 0.0 {
        (target_bytes as f64 * 8.0 * 0.93 - audio_bits) / duration / 1000.0
    } else {
        0.0
    };
    Some(kbps.max(100.0).round() as i64)
}

fn push_audio_codec(args: &mut Vec<String>, job: &ExportJob) {
    let kbps = audio_only_kbps(job);

    match job.format {
        ExportFormat::Mp3 => {
            push_all(args, &["-c:a", "libmp3lame"]);
            args.push("-b:a".to_string());
            args.push(format!("{}k", kbps));
        }
        ExportFormat::M4a => {
            push_all(args, &["-c:a", "aac"]);
            args.push("-b:a".to_string());
            args.push(format!("{}k", kbps));
        }
        ExportFormat::Opus => {
            push_all(args, &["-c:a", "libopus"]);
            args.push("-b:a".to_string());
            args.push(format!("{}k", kbps));
        }
        ExportFormat::Ogg => {
            push_all(args, &["-c:a", "libvorbis"]);
            match fit_audio_kbps(job) {
                // Vorbis is natively VBR, but a size target needs a rate the arithmetic can hold it to.
                Some(_) => {
                    args.push("-b:a".to_string());
                    args.push(format!("{}k", kbps));
                }
                None => {
                    args.push("-q:a".to_string());
                    args.push(
                        match job.quality {
                            QualityPreset::High => "7",
                            QualityPreset::Small => "3",
                            _ => "5",
                        }
                        .to_string(),
                    );
                }
            }
        }
        // No rate for these two: pcm_s16le's is a fixed function of the sample rate and flac is
        // lossless, so the quality dial is ignored rather than mapped onto inaudible levels.
        ExportFormat::Wav => push_all(args, &["-c:a", "pcm_s16le"]),
        ExportFormat::Flac => push_all(args, &["-c:a", "flac"]),
        // The caller branched on is_audio() before getting here.
        _ => unreachable!("push_audio_codec called with a video format"),
    }
}

// --- The command matrix ---

/// `width`, `height` and `fps` are the display-orientation source dimensions from `probe`.
/// The crop clamp and the auto-downscale both depend on them, and neither belongs in
/// ExportJob - they describe the file, not the edit. `font` is the same kind of fact: which
/// font file this machine has. Without one the text overlay is left out rather than guessed
/// at; export.rs refuses the job before it gets here.
pub fn build_args(
    job: &ExportJob,
    encoder: &str,
    has_audio: bool,
    width: i64,
    height: i64,
    fps: f64,
    font: Option<&Path>,
) -> Vec<String> {
    build_args_with_clips(job, encoder, has_audio, width, height, fps, font, None)
}

/// The audio tracks a joined timeline has to carry out of its graph: the unmuted ones the
/// mixer uses, or the first alone when there is no mix.
fn joined_tracks(job: &ExportJob) -> Vec<usize> {
    if job.audio_tracks.is_empty() {
        vec![0]
    } else {
        active_audio_tracks(job).iter().map(|track| track.index).collect()
    }
}

/// The audio end of a joined timeline's graph: mixed when there is a mix, then the same
/// filters a single file gets. Returns the label to map.
fn joined_audio_tail(job: &ExportJob, graph: &mut String) -> String {
    if let Some((mix, label)) = custom_audio_graph_from(job, |index| format!("[sa{}]", index)) {
        graph.push(';');
        graph.push_str(&mix);
        return label;
    }
    let filters = audio_filters(job);
    graph.push(';');
    if filters.is_empty() {
        graph.push_str("[sa0]anull[aout]");
    } else {
        graph.push_str(&format!("[sa0]{}[aout]", filters.join(",")));
    }
    "[aout]".to_string()
}

/// build_args for a timeline of several clips. `clips` is the whole timeline with each file's
/// track count; the job's trim picks the part of it that is exported. width, height and fps
/// are the canvas every clip is fitted into.
#[allow(clippy::too_many_arguments)]
pub fn build_args_with_clips(
    job: &ExportJob,
    encoder: &str,
    has_audio: bool,
    width: i64,
    height: i64,
    fps: f64,
    font: Option<&Path>,
    clips: Option<&[PlannedClip]>,
) -> Vec<String> {
    let joined: Option<Vec<PlannedClip>> =
        clips.map(|clips| sequence::window(clips, job.in_point, job.out_point));
    let canvas = Canvas::new(width, height, fps);
    let mut args: Vec<String> = Vec::new();
    let keep_audio = has_audio
        && !job.mute
        && (job.audio_tracks.is_empty() || !active_audio_tracks(job).is_empty());
    let custom_audio = custom_audio_graph(job);
    // Everything below reasons about the frame the user was looking at, which is the turned
    // one. transpose runs at the head of the chain, so crop and scale see these dimensions.
    let (width, height) = turned_size(job, width, height);

    push_all(&mut args, &["-y"]);
    // -nostats suppresses the carriage-return status line that would otherwise interleave with
    // real error text and make the failure message unreadable.
    push_all(&mut args, &["-progress", "pipe:1", "-nostats"]);

    // -ss in front of -i seeks to the nearest keyframe and decodes forward: quick on a long file
    // and still frame-accurate. Its companion is -t and deliberately not -to - an output-side -to
    // is measured on the setpts-scaled timeline, so a 2x export of [10s, 20s] with "-to 20" keeps
    // writing until it has produced 20 seconds. Getting this backwards still exits zero.
    if let Some(clips) = joined.as_ref() {
        args.extend(sequence::input_args(clips));
    } else {
        args.push("-ss".to_string());
        args.push(fmt_time(job.in_point));
        args.push("-t".to_string());
        args.push(fmt_time(source_duration(job)));
        args.push("-i".to_string());
        args.push(job.input.clone());
    }

    // A stream copy cannot cut mid-GOP or join different files, so a timeline never gets one.
    if job.lossless && joined.is_none() {
        // Only reachable when trim is the sole edit. mkv is the cross-container lossless target -
        // stream copy cannot change codecs, but Matroska holds anything. make_zero rebases the
        // timestamps after the keyframe seek, or the first packet carries a negative PTS.
        push_all(&mut args, &["-map", "0:v:0"]);
        if keep_audio {
            push_all(&mut args, &["-map", "0:a?"]);
        }
        push_all(
            &mut args,
            &["-c", "copy", "-avoid_negative_ts", "make_zero"],
        );
        if is_mp4_family(&job.output) {
            push_all(&mut args, &["-movflags", "+faststart"]);
        }
        args.push(job.output.clone());
        return args;
    }

    if job.format.is_audio() {
        // -vn beside an audio-only -map is what keeps an embedded cover art stream (an attached_pic
        // is a video stream) out of the container. job.mute is ignored here: -an beside -vn would ask
        // ffmpeg for a file with no streams at all.
        push_all(&mut args, &["-vn"]);
        if let Some(clips) = joined.as_ref() {
            let mut graph = sequence::graph(clips, None, &joined_tracks(job));
            let output = joined_audio_tail(job, &mut graph);
            push_all(&mut args, &["-filter_complex", &graph, "-map", &output]);
        } else if let Some((graph, output)) = custom_audio.as_ref() {
            push_all(&mut args, &["-filter_complex", graph, "-map", output]);
        } else {
            push_all(&mut args, &["-map", "0:a:0"]);
            let afilters = audio_filters(job);
            if !afilters.is_empty() {
                args.push("-af".to_string());
                args.push(afilters.join(","));
            }
        }

        push_audio_codec(&mut args, job);

        if is_mp4_family(&job.output) {
            push_all(&mut args, &["-movflags", "+faststart"]);
        }
        args.push(job.output.clone());
        return args;
    }

    if job.format == ExportFormat::Gif {
        // palettegen/paletteuse is a two-branch graph, which -vf cannot express, so the whole gif
        // pipeline lives in one -filter_complex with crop, setpts and reverse prepended into it.
        // stats_mode=diff weights the palette toward the pixels that change. 'min(iw,N)' caps the
        // width without upscaling; the fps cap matters more, since gif has no interframe compression.
        // No -map, -an or -pix_fmt: with a filter_complex the graph's output is the only mapped
        // stream, and paletteuse emits pal8 that forcing yuv420p would break.
        // The gif chain owns its own frame rate and width caps, so neither an
        // explicit output height nor an explicit bitrate applies here.
        let (fps_cap, width_cap) = gif_caps(job.quality);

        let mut chain: Vec<String> = Vec::new();
        chain.extend(job.orientation.filters());
        chain.extend(framing_filters(job, width, height));
        let (cut_width, cut_height) = cropped_size(job, width, height);
        chain.extend(source_clock_filters(job, cut_width, cut_height, fps));
        chain.extend(retime_filters(job, fps));
        // The gif branch owns its own scale, so the effects and the text both go in ahead of
        // it - the same relative order as the video branch, minus the split.
        chain.extend(retimed_effect_filters(job, fps));
        if let (Some(overlay), Some(font)) = (job.effects.text.as_ref(), font) {
            chain.extend(drawtext_filters(job, overlay, font, fps));
        }
        if job.reverse {
            chain.push("reverse".to_string());
        }
        chain.extend(fade_filters(&job.effects, output_duration(job), true));
        chain.push(format!(
            "fps={},scale='min(iw,{})':-2:flags=lanczos,split[a][b];[a]palettegen=stats_mode=diff[p];[b][p]paletteuse=dither=bayer:bayer_scale=5",
            fps_cap, width_cap
        ));

        args.push("-filter_complex".to_string());
        match joined.as_ref() {
            Some(clips) => args.push(format!(
                "{};[sv]{}",
                sequence::graph(clips, Some(canvas), &[]),
                chain.join(",")
            )),
            None => args.push(chain.join(",")),
        }
        // Loop forever. It is the muxer's default today, but a default is a muxer detail and "a gif
        // that plays once and freezes" takes a day to trace back to a dropped flag.
        push_all(&mut args, &["-loop", "0"]);
        args.push(job.output.clone());
        return args;
    }

    // ---- the video containers: mp4 / mov / mkv / webm ----------------------

    // Explicit maps rather than default stream selection: a phone or GoPro file often carries a
    // timecode or subtitle stream MP4 cannot hold, and the mux fails at the end of a finished
    // encode. The `?` makes the audio map optional, for a file that turns out to have none.
    if joined.is_none() {
        push_all(&mut args, &["-map", "0:v:0"]);
        if keep_audio {
            if let Some((graph, output)) = custom_audio.as_ref() {
                push_all(&mut args, &["-filter_complex", graph, "-map", output]);
            } else {
                push_all(&mut args, &["-map", "0:a:0?"]);
            }
        }
    }

    if job.mute {
        push_all(&mut args, &["-an"]);
    }

    let (effective_width, effective_height) = cropped_size(job, width, height);

    let is_webm = job.format == ExportFormat::Webm;
    let audio_kbps = video_path_audio_kbps(job);

    // Settled before the filter chain, because the auto-downscale decision is a function of it.
    let fit_kbps = fit_video_kbps(job, keep_audio);
    let video_kbps = fit_kbps.or_else(|| job.video_kbps.filter(|kbps| *kbps > 0));

    let (scale_filter, _, _) = scale_step(job, effective_width, effective_height, fps, fit_kbps);

    let mut vfilters: Vec<String> = Vec::new();
    // Ahead of the crop, so the rectangle the UI produced lands on the frame it was drawn on.
    vfilters.extend(job.orientation.filters());
    // Crop first, so setpts and scale only see the surviving pixels and the coordinates stay in
    // the source pixel space the overlay measured them in.
    vfilters.extend(framing_filters(job, width, height));
    // After the crop, so the boxes are measured in the frame the user drew them on, and before
    // anything retimes the stream, so their keyframes run on the source clock.
    vfilters.extend(source_clock_filters(job, effective_width, effective_height, fps));
    vfilters.extend(retime_filters(job, fps));
    // Ahead of the scale, so a sigma given in source pixels means the same thing whatever
    // size the clip is exported at - which is what the preview shows.
    vfilters.extend(retimed_effect_filters(job, fps));
    if let Some(filter) = scale_filter {
        vfilters.push(filter);
    }
    // After the scale, so the letters are rasterised at the size they will be read at rather
    // than drawn large and then thrown away.
    if let (Some(overlay), Some(font)) = (job.effects.text.as_ref(), font) {
        vfilters.extend(drawtext_filters(job, overlay, font, fps));
    }
    if job.reverse {
        // Last of the frame-shaping filters on purpose: reverse holds every frame it will emit
        // in memory before producing the first, so it should be handed cropped and downscaled
        // frames.
        vfilters.push("reverse".to_string());
    }
    // After reverse, because a fade in belongs at the start of what will be watched.
    vfilters.extend(fade_filters(&job.effects, output_duration(job), true));
    if let Some(clips) = joined.as_ref() {
        // One graph carries the join, the picture's filters and the sound's, since -vf and -af
        // only reach a stream that comes straight from an input.
        let tracks = if keep_audio { joined_tracks(job) } else { Vec::new() };
        let mut graph = sequence::graph(clips, Some(canvas), &tracks);
        let chain = if vfilters.is_empty() { "null".to_string() } else { vfilters.join(",") };
        graph.push_str(&format!(";[sv]{}[vout]", chain));
        let audio = keep_audio.then(|| joined_audio_tail(job, &mut graph));
        push_all(&mut args, &["-filter_complex", &graph, "-map", "[vout]"]);
        if let Some(label) = audio {
            push_all(&mut args, &["-map", &label]);
        }
    } else if !vfilters.is_empty() {
        args.push("-vf".to_string());
        args.push(vfilters.join(","));
    }

    if keep_audio && custom_audio.is_none() && joined.is_none() {
        let afilters = audio_filters(job);
        if !afilters.is_empty() {
            args.push("-af".to_string());
            args.push(afilters.join(","));
        }
    }

    if is_webm {
        // Always software VP9: none of the detected h264_* hardware encoders can produce it. Measured
        // ~19x slower than x264 veryfast; -row-mt 1 and -cpu-used 4 pull that back to usable for less
        // than one CRF step of quality.
        push_all(&mut args, &["-c:v", "libvpx-vp9"]);
        match video_kbps {
            Some(kbps) => {
                args.push("-b:v".to_string());
                args.push(format!("{}k", kbps));
                args.push("-maxrate".to_string());
                args.push(format!("{}k", kbps));
                args.push("-bufsize".to_string());
                args.push(format!("{}k", kbps * 2));
            }
            None => {
                // -b:v 0 is load-bearing: with a -crf alone libvpx runs constrained-quality and caps the
                // stream at its default bitrate, quietly ignoring the quality the user picked.
                push_all(&mut args, &["-b:v", "0"]);
                args.push("-crf".to_string());
                args.push(vp9_crf_for(job.quality).to_string());
            }
        }
        push_all(&mut args, &["-row-mt", "1", "-cpu-used", "4"]);
    } else {
        args.push("-c:v".to_string());
        args.push(encoder.to_string());

        let family = encoder_family(encoder);
        match video_kbps {
            Some(kbps) => {
                // One-pass constrained VBR: maxrate pins the peak so a busy scene cannot blow the budget,
                // and the usual 2x bufsize gives the rate controller a second of slack.
                args.push("-b:v".to_string());
                args.push(format!("{}k", kbps));
                args.push("-maxrate".to_string());
                args.push(format!("{}k", kbps));
                args.push("-bufsize".to_string());
                args.push(format!("{}k", kbps * 2));
                if family == EncoderFamily::X264 {
                    push_all(&mut args, &["-preset", "veryfast"]);
                }
            }
            None => {
                // Each hardware encoder wraps a different vendor SDK, so "constant quality" is spelled three
                // ways: NVENC's CQ level needs -b:v 0 beside it or its VBR controller caps the stream at the
                // 2 Mbit default; QSV routes through Intel's ICQ via global_quality; AMF has no constant
                // quality at all, only the per-frame-type quantisers of its CQP controller.
                match family {
                    EncoderFamily::X264 => {
                        push_all(&mut args, &["-preset", "veryfast"]);
                        args.push("-crf".to_string());
                        args.push(crf_for(job.quality).to_string());
                    }
                    EncoderFamily::Nvenc => {
                        push_all(&mut args, &["-rc", "vbr"]);
                        args.push("-cq".to_string());
                        args.push(cq_for(job.quality).to_string());
                        push_all(&mut args, &["-b:v", "0"]);
                    }
                    EncoderFamily::Qsv => {
                        args.push("-global_quality".to_string());
                        args.push(cq_for(job.quality).to_string());
                    }
                    EncoderFamily::Amf => {
                        push_all(&mut args, &["-rc", "cqp"]);
                        let qp = cq_for(job.quality).to_string();
                        args.push("-qp_i".to_string());
                        args.push(qp.clone());
                        args.push("-qp_p".to_string());
                        args.push(qp.clone());
                        args.push("-qp_b".to_string());
                        args.push(qp);
                    }
                }
            }
        }
    }

    if keep_audio {
        if is_webm {
            push_all(&mut args, &["-c:a", "libopus"]);
        } else {
            push_all(&mut args, &["-c:a", "aac"]);
        }
        args.push("-b:a".to_string());
        args.push(format!("{}k", audio_kbps));
    }

    // yuv420p because WebView2, Discord's inline player and every phone decoder reject 4:2:2 or
    // 10-bit H.264, which a screen recording or an HDR phone clip will hand us. +faststart moves
    // the moov atom to the front so an embed plays before the whole file has downloaded.
    push_all(&mut args, &["-pix_fmt", "yuv420p"]);
    if is_mp4_family(&job.output) {
        push_all(&mut args, &["-movflags", "+faststart"]);
    }

    args.push(job.output.clone());
    args
}

// --- Size estimation ---

/// The only term in the estimate that is a guess rather than arithmetic. Measured on the
/// integration suite's own 1080p30 fixture: x264 veryfast lands at 0.115 / 0.079 / 0.036 bpp
/// for crf 18 / 23 / 28, VP9 at 0.117 / 0.092 / 0.067 for crf 30 / 34 / 38. These sit a little
/// under the x264 measurements because testsrc2 carries more fine detail than real footage,
/// and VP9 gets its own row because it measured no cheaper at all.
fn bpp_for(format: ExportFormat, quality: QualityPreset) -> f64 {
    if format == ExportFormat::Webm {
        return match quality {
            QualityPreset::High => 0.100,
            QualityPreset::Small => 0.050,
            _ => 0.070,
        };
    }
    match quality {
        QualityPreset::High => 0.100,
        QualityPreset::Small => 0.035,
        _ => 0.065,
    }
}

/// Gif has no interframe compression worth the name, so its size is content-bound to a degree
/// no constant can follow: the same 480x270 chain measured 0.10 mostly-static and 1.01 when
/// every pixel changes every frame.
const GIF_BYTES_PER_PIXEL: f64 = 0.35;

fn bytes_from_kbps(kbps: i64, seconds: f64) -> f64 {
    kbps as f64 * 1000.0 * seconds / 8.0
}

/// Where the job names a rate - an explicit bitrate, or a size target - the answer is
/// arithmetic and close to exact. The constant-quality presets can only be estimated, so treat
/// the result as the order of magnitude it is.
pub fn estimate_output_bytes(
    job: &ExportJob,
    width: i64,
    height: i64,
    fps: f64,
    has_audio: bool,
) -> u64 {
    let duration = output_duration(job);
    let fps = if fps.is_finite() && fps > 0.0 {
        fps
    } else {
        30.0
    };
    let keep_audio = has_audio && !job.mute;
    if duration <= 0.0 || width < 2 || height < 2 {
        return 0;
    }

    if job.lossless {
        // A stream copy keeps the source's own rate, which is not one of the arguments here, so the
        // high-quality figure is the closest guess.
        let seconds = (job.out_point - job.in_point).max(0.0);
        let video = bpp_for(job.format, QualityPreset::High) * width as f64 * height as f64 * fps;
        let audio = if keep_audio { 128_000.0 } else { 0.0 };
        return (((video + audio) * seconds) / 8.0).round() as u64;
    }

    if job.format.is_audio() {
        if !has_audio {
            return 0;
        }
        return bytes_from_kbps(audio_only_kbps(job), duration).round() as u64;
    }

    let (width, height) = turned_size(job, width, height);
    let (cropped_width, cropped_height) = cropped_size(job, width, height);
    // setpts moves the timestamps and keeps every frame, so the rate is the frame count over
    // the finished length. Under a curve that is an average, which is all an estimate needs.
    let output_fps = if duration > 0.0 {
        fps * source_duration(job) / duration
    } else {
        0.0
    };

    if job.format == ExportFormat::Gif {
        let (fps_cap, width_cap) = gif_caps(job.quality);
        let w = cropped_width.min(width_cap);
        let h = even_down(
            ((cropped_height as f64) * (w as f64) / (cropped_width as f64)).round() as i64,
        );
        let frames = output_fps.min(fps_cap as f64) * duration;
        return (w as f64 * h as f64 * GIF_BYTES_PER_PIXEL * frames).round() as u64;
    }

    let fit_kbps = fit_video_kbps(job, keep_audio);
    let (_, frame_width, frame_height) =
        scale_step(job, cropped_width, cropped_height, fps, fit_kbps);

    let video_bits = match fit_kbps.or_else(|| job.video_kbps.filter(|kbps| *kbps > 0)) {
        Some(kbps) => kbps as f64 * 1000.0 * duration,
        None => {
            bpp_for(job.format, job.quality)
                * frame_width as f64
                * frame_height as f64
                * output_fps
                * duration
        }
    };
    let audio_bits = if keep_audio {
        video_path_audio_kbps(job) as f64 * 1000.0 * duration
    } else {
        0.0
    };

    ((video_bits + audio_bits) / 8.0).round() as u64
}

/// The estimator over IPC. The frame size and rate come from the MediaInfo the
/// frontend already holds, so a slider drag costs no probe.
#[tauri::command]
pub fn estimate_export_size(
    job: ExportJob,
    width: i64,
    height: i64,
    fps: f64,
    has_audio: bool,
) -> u64 {
    estimate_output_bytes(&job, width, height, fps, has_audio)
}

// --- ffprobe JSON ---

/// ffprobe writes most numbers as JSON strings but not all of them, and which
/// is which changes between fields and between builds.
fn as_f64(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn as_i64(value: Option<&Value>) -> Option<i64> {
    as_f64(value).map(|v| v.round() as i64)
}

/// None for "0/0", which a still image or a broken container reports. parse_probe then
/// defaults to 30, because the rate drives the ramp's fps filter and the fit downscale.
fn parse_rational(text: Option<&Value>) -> Option<f64> {
    let s = text?.as_str()?;
    let (num, den) = s.split_once('/')?;
    let num: f64 = num.trim().parse().ok()?;
    let den: f64 = den.trim().parse().ok()?;
    if den == 0.0 || num <= 0.0 {
        return None;
    }
    let fps = num / den;
    if fps.is_finite() && fps > 0.0 {
        Some(fps)
    } else {
        None
    }
}

/// ffprobe's "64:45". Within 2% of square counts as square: scaled exports carry ratios such as
/// 1280:1279, which nobody means as a stretch.
fn read_sample_aspect(stream: &Value, rotation: i64) -> f64 {
    let aspect = stream
        .get("sample_aspect_ratio")
        .and_then(|v| v.as_str())
        .and_then(|s| s.split_once(':'))
        .and_then(|(num, den)| Some((num.parse::<f64>().ok()?, den.parse::<f64>().ok()?)))
        .filter(|(num, den)| *num > 0.0 && *den > 0.0)
        .map_or(1.0, |(num, den)| num / den);
    if (aspect - 1.0).abs() < 0.02 {
        1.0
    } else if rotation == 90 || rotation == 270 {
        1.0 / aspect
    } else {
        aspect
    }
}

/// Modern files carry it in the video stream's Display Matrix side data, older MOV files only
/// in the `rotate` tag. The two use opposite signs for the same physical rotation, which does
/// not matter here: the only consumer is the 90/270 dimension swap.
fn read_rotation(stream: &Value) -> i64 {
    let raw = stream
        .get("side_data_list")
        .and_then(|v| v.as_array())
        .and_then(|list| list.iter().find_map(|entry| as_f64(entry.get("rotation"))))
        .or_else(|| as_f64(stream.get("tags").and_then(|t| t.get("rotate"))))
        .unwrap_or(0.0);

    let degrees = raw.round() as i64;
    let normalised = ((degrees % 360) + 360) % 360;
    // Some cameras write 89 or 271, and a swap decision has no third answer.
    match (normalised + 45) / 90 % 4 {
        1 => 90,
        2 => 180,
        3 => 270,
        _ => 0,
    }
}

pub fn parse_probe(json: &str, path: &str, size_bytes: u64) -> Result<MediaInfo, String> {
    let root: Value = serde_json::from_str(json)
        .map_err(|e| format!("ffprobe did not return readable JSON: {}", e))?;

    let streams = root
        .get("streams")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "ffprobe reported no streams for this file".to_string())?;

    // An MP3 with cover art has a video stream that is a single still JPEG, which would report a
    // 600x600 "video" and export one frame.
    let video = streams
        .iter()
        .find(|s| {
            s.get("codec_type").and_then(|v| v.as_str()) == Some("video")
                && s.get("disposition")
                    .and_then(|d| d.get("attached_pic"))
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0)
                    == 0
        })
        .ok_or_else(|| "this file has no video track".to_string())?;

    let audio_tracks: Vec<AudioTrackInfo> = streams
        .iter()
        .filter(|s| s.get("codec_type").and_then(|v| v.as_str()) == Some("audio"))
        .take(6)
        .enumerate()
        .map(|(index, stream)| AudioTrackInfo {
            index,
            title: stream
                .get("tags")
                .and_then(|tags| tags.get("title"))
                .and_then(|value| value.as_str())
                .map(str::to_string),
            codec: stream
                .get("codec_name")
                .and_then(|value| value.as_str())
                .unwrap_or("")
                .to_string(),
            channels: as_i64(stream.get("channels")).unwrap_or(0),
        })
        .collect();

    // The format-level duration is the one a player's seek bar uses; a stream-level one only
    // exists on some containers. Each candidate is checked for usability before the next is
    // consulted, because a remuxed MKV/TS or a screen recorder will advertise "0.000000" at the
    // format level while the video stream carries the real length.
    let usable = |d: f64| d.is_finite() && d > 0.0;
    let duration = as_f64(root.get("format").and_then(|f| f.get("duration")))
        .filter(|d| usable(*d))
        .or_else(|| as_f64(video.get("duration")).filter(|d| usable(*d)))
        .unwrap_or(0.0);

    // r_frame_rate falls back to the timebase on variable-rate files, e.g. "1000/1" on a WebM.
    let sane = |fps: &f64| *fps <= MAX_FPS;
    let fps = parse_rational(video.get("avg_frame_rate"))
        .filter(sane)
        .or_else(|| parse_rational(video.get("r_frame_rate")).filter(sane))
        .unwrap_or(30.0);

    let rotation = read_rotation(video);
    let stored_width = as_i64(video.get("width")).unwrap_or(0);
    let stored_height = as_i64(video.get("height")).unwrap_or(0);
    // Display dimensions, not stored ones: both WebView2 and ffmpeg apply the rotation on decode,
    // so the overlay and the crop filter agree. Stored size would put the rectangle on its side.
    let (width, height) = if rotation == 90 || rotation == 270 {
        (stored_height, stored_width)
    } else {
        (stored_width, stored_height)
    };

    Ok(MediaInfo {
        path: path.to_string(),
        duration,
        width,
        height,
        fps,
        rotation,
        sample_aspect: read_sample_aspect(video, rotation),
        has_audio: !audio_tracks.is_empty(),
        video_codec: video
            .get("codec_name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        audio_codec: audio_tracks.first().map(|track| track.codec.clone()),
        audio_tracks,
        size_bytes,
    })
}

// --- Process spawning ---

/// The app is a windows_subsystem="windows" binary, so any child console process allocates its
/// own window: without CREATE_NO_WINDOW a black box steals focus for every thumbnail and every
/// probe. "ffmpeg" and "ffprobe" are spawned from the absolute path `resolve_tool` found.
pub fn hidden_command(program: &str) -> std::process::Command {
    match program {
        "ffmpeg" | "ffprobe" => match resolve_tool(program) {
            Some(path) => hidden_command_at(path.as_os_str()),
            None => hidden_command_at(program.as_ref()),
        },
        _ => hidden_command_at(program.as_ref()),
    }
}

fn hidden_command_at(program: &std::ffi::OsStr) -> std::process::Command {
    #[allow(unused_mut)]
    let mut cmd = std::process::Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

// --- Tool resolution ---

/// The Path values these two scopes hold are the current, authoritative ones
/// even when the environment block this process inherited is stale.
const REGISTRY_PATH_SCOPES: [&str; 2] = ["User", "Machine"];

/// The identifier from tauri.conf.json, used only by the fallback in managed_dir.
const APP_IDENTIFIER: &str = "com.mkiera.flipperclipper";

static MANAGED_DIR: OnceLock<PathBuf> = OnceLock::new();

/// Set once from lib.rs's setup hook, before anything can resolve a tool.
pub fn set_managed_dir(dir: PathBuf) {
    let _ = MANAGED_DIR.set(dir);
}

/// Where the app keeps the copy of FFmpeg it downloaded itself, whether or not one is there yet.
/// The fallback is what Tauri's app_local_data_dir expands to, so a caller running before the
/// setup hook - and every test - agrees with it.
pub fn managed_dir() -> Option<PathBuf> {
    MANAGED_DIR.get().cloned().or_else(|| {
        std::env::var_os("LOCALAPPDATA")
            .map(|root| PathBuf::from(root).join(APP_IDENTIFIER).join("ffmpeg"))
    })
}

fn resolved_tools() -> &'static Mutex<HashMap<String, PathBuf>> {
    static CACHE: OnceLock<Mutex<HashMap<String, PathBuf>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Drops the memoised paths so the next `resolve_tool` searches again.
static FILTERS: OnceLock<HashSet<String>> = OnceLock::new();

/// Whether this build has a given filter. drawtext needs libfreetype, and a cut-down ffmpeg on
/// someone's PATH may not have been built with it - without this check the failure is an
/// "Unknown filter" line at the end of a job the user has already waited through.
///
/// An unreadable listing answers yes: a probe that failed is not evidence the filter is
/// missing, and ffmpeg's own error is a better report than a refusal built on a guess.
pub fn has_filter(name: &str) -> bool {
    let filters = filters();
    filters.is_empty() || filters.contains(name)
}

/// Whether the filter is definitely there. A probe that failed answers no, which is the right
/// way round only when there is a fallback: guessing wrong costs nothing but a slower filter,
/// where `has_filter`'s guess costs the export a job it could have run.
pub fn surely_has_filter(name: &str) -> bool {
    filters().contains(name)
}

fn filters() -> &'static HashSet<String> {
    FILTERS.get_or_init(|| {
        let Ok(output) = hidden_command("ffmpeg")
            .args(["-hide_banner", "-filters"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        else {
            return HashSet::new();
        };
        // " T. drawtext          V->V       Draw text on top of video frames..." - the flags
        // come first, so the name is the second field.
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| line.split_whitespace().nth(1).map(str::to_string))
            .collect()
    })
}

pub fn forget_resolved_tools() {
    if let Ok(mut cache) = resolved_tools().lock() {
        cache.clear();
    }
}

/// A launch from the installer and a launch from the shell do not see the same environment, so
/// the search runs the inherited PATH, then the registry's Path values, then the usual install
/// folders. Only a candidate that actually runs is accepted. Misses are not cached.
pub fn resolve_tool(name: &str) -> Option<PathBuf> {
    match cached_tool(name) {
        Some(hit) => Some(hit),
        None => search_for_tool(name).map(|(path, _)| path),
    }
}

/// `resolve_tool` plus the `-version` stdout its validation run already
/// captured. Only the path is memoised, so a cache hit still costs one run.
pub fn resolve_tool_with_version(name: &str) -> Option<(PathBuf, String)> {
    match cached_tool(name) {
        Some(hit) => run_version(&hit).map(|text| (hit, text)),
        None => search_for_tool(name),
    }
}

fn cached_tool(name: &str) -> Option<PathBuf> {
    resolved_tools().lock().ok()?.get(name).cloned()
}

fn search_for_tool(name: &str) -> Option<(PathBuf, String)> {
    let file_name = format!("{}{}", name, std::env::consts::EXE_SUFFIX);
    // Last resort: the bare name, so CreateProcess still gets to apply its own
    // search (the app's own folder, the system dirs) as it did before.
    let bare = std::iter::once(PathBuf::from(&file_name));
    let (path, version) = candidate_dirs()
        .map(move |dir| dir.join(&file_name))
        .filter(|candidate| candidate_exists(candidate))
        .chain(bare)
        .flat_map(|candidate| {
            let target = link_target(&candidate);
            std::iter::once(candidate).chain(target)
        })
        .find_map(|candidate| run_version(&candidate).map(|text| (candidate, text)))?;

    if let Ok(mut cache) = resolved_tools().lock() {
        cache.insert(name.to_string(), path.clone());
    }
    Some((path, version))
}

/// symlink_metadata rather than is_file: the winget shims are reparse points,
/// and following one can fail even though CreateProcess would launch it.
fn candidate_exists(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// The winget shims are symlinks, and a process the installer launched is refused permission
/// to traverse one - os error 448, "the path cannot be traversed because it contains an
/// untrusted mount point". read_link answers where a spawn could not go.
fn link_target(path: &Path) -> Option<PathBuf> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_symlink() {
        return None;
    }
    let target = std::fs::read_link(path).ok()?;
    let target = if target.is_absolute() {
        target
    } else {
        path.parent()?.join(target)
    };
    candidate_exists(&target).then_some(target)
}

/// The stdout of a `-version` that exited zero, or None - which is what keeps a
/// zero-byte WinGet alias from winning the search.
pub(crate) fn run_version(path: &Path) -> Option<String> {
    let output = hidden_command_at(path.as_os_str())
        .arg("-version")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Inherited PATH, then the registry, then the usual install folders - as a
/// lazy stream, so a hit in the first tier costs no PowerShell spawn at all.
fn candidate_dirs() -> impl Iterator<Item = PathBuf> {
    let inherited = std::env::var_os("PATH")
        .map(|path| split_path_list(&path.to_string_lossy()))
        .unwrap_or_default();

    let registry = REGISTRY_PATH_SCOPES.into_iter().flat_map(|scope| {
        registry_path_value(scope)
            .map(|value| {
                split_path_list(&expand_env_vars(&value, |name| std::env::var(name).ok()))
            })
            .unwrap_or_default()
    });

    // The app's own copy first: it is the one binary this app verified itself, it costs no
    // PowerShell spawn to find, and it is never a reparse point.
    dedupe_dirs(
        managed_dir()
            .into_iter()
            .chain(inherited)
            .chain(registry)
            .chain(std::iter::once_with(known_install_dirs).flatten()),
    )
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

/// Not reg.exe: it writes stdout in the console's OEM codepage, which turns any non-ASCII
/// directory into replacement characters.
fn registry_path_value(scope: &str) -> Option<String> {
    let script = format!(
        "[Console]::OutputEncoding=[Text.Encoding]::UTF8; \
         [Environment]::GetEnvironmentVariable('Path','{scope}')"
    );
    let output = hidden_command("powershell")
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

/// Expands %VAR% references. The registry holds the Path of HKCU\Environment as
/// REG_EXPAND_SZ, so it can contain them unexpanded.
fn expand_env_vars<F>(text: &str, lookup: F) -> String
where
    F: Fn(&str) -> Option<String>,
{
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        match after.find('%') {
            Some(end) => {
                let name = &after[..end];
                match lookup(name) {
                    Some(value) if !name.is_empty() => out.push_str(&value),
                    _ => {
                        out.push('%');
                        out.push_str(name);
                        out.push('%');
                    }
                }
                rest = &after[end + 1..];
            }
            None => {
                out.push('%');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Keeps the first spelling of each directory, so search priority survives.
/// Filters the stream rather than a finished list, so a later tier is still
/// only read if the search gets that far.
fn dedupe_dirs(dirs: impl Iterator<Item = PathBuf>) -> impl Iterator<Item = PathBuf> {
    let mut seen: HashSet<String> = HashSet::new();
    dirs.filter(move |dir| {
        let key = dir
            .to_string_lossy()
            .trim_end_matches(['\\', '/'])
            .to_lowercase();
        !key.is_empty() && seen.insert(key)
    })
}

// --- Tests ---

#[cfg(test)]
mod tests {
    use super::*;

    fn job(quality: QualityPreset) -> ExportJob {
        ExportJob {
            input: "C:\\clips\\my video.mp4".to_string(),
            output: "C:\\clips\\my video_clip.mp4".to_string(),
            in_point: 1.5,
            out_point: 11.5,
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
            quality,
            target_mb: None,
            lossless: false,
            output_height: None,
            video_kbps: None,
            effects: Effects::default(),
            clips: Vec::new(),
        }
    }

    /// A size-target job. The preset carries no number of its own any more, so
    /// the two always travel together.
    fn fit_job(target_mb: f64) -> ExportJob {
        let mut j = job(QualityPreset::Fit);
        j.target_mb = Some(target_mb);
        j
    }

    fn index_of(args: &[String], needle: &str) -> Option<usize> {
        args.iter().position(|a| a == needle)
    }

    fn value_after<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
        index_of(args, flag)
            .and_then(|i| args.get(i + 1))
            .map(|s| s.as_str())
    }

    fn has(args: &[String], flag: &str) -> bool {
        index_of(args, flag).is_some()
    }

    /// Asserts `pair` appears as two consecutive arguments.
    fn has_pair(args: &[String], flag: &str, value: &str) -> bool {
        args.windows(2).any(|w| w[0] == flag && w[1] == value)
    }

    /// The font is a fact about the machine, so the tests name one rather than looking for it.
    fn font() -> PathBuf {
        PathBuf::from("C:\\Windows\\Fonts\\arial.ttf")
    }

    fn overlay(text: &str) -> TextOverlay {
        TextOverlay {
            text: text.to_string(),
            size: 0.07,
            color: "#ffcc00".to_string(),
            opacity: 0.9,
            anchor_x: TextAnchorX::Center,
            anchor_y: TextAnchorY::Bottom,
            boxed: false,
        }
    }

    /// The -vf chain as one string, which is where every ordering assertion below looks.
    fn vf(args: &[String]) -> String {
        value_after(args, "-vf")
            .or_else(|| value_after(args, "-filter_complex"))
            .unwrap_or("")
            .to_string()
    }

    // -- quick effects -------------------------------------------------------

    #[test]
    fn no_effects_switched_on_emit_no_filters_at_all() {
        // The whole point of Option-per-dial: an untouched effects tab costs nothing.
        let args = build_args(&job(QualityPreset::Balanced), "libx264", true, 1920, 1080, 30.0, None);
        assert!(!has(&args, "-vf"), "{args:?}");
    }

    #[test]
    fn brightness_multiplies_rather_than_adding_so_the_preview_agrees() {
        // eq's own brightness is additive; CSS brightness() multiplies. The preview can only
        // do the second, so the export has to as well.
        let mut j = job(QualityPreset::Balanced);
        j.effects.brightness = Some(1.25);
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        assert_eq!(vf(&args), "colorchannelmixer=rr=1.25:gg=1.25:bb=1.25");
    }

    #[test]
    fn contrast_and_saturation_share_one_eq() {
        let mut j = job(QualityPreset::Balanced);
        j.effects.contrast = Some(1.3);
        j.effects.saturation = Some(0.7);
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        assert_eq!(vf(&args), "eq=contrast=1.3:saturation=0.7");
    }

    #[test]
    fn each_colour_dial_can_stand_alone_in_the_eq() {
        let mut j = job(QualityPreset::Balanced);
        j.effects.saturation = Some(0.0);
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        assert_eq!(vf(&args), "eq=saturation=0.0");
    }

    #[test]
    fn the_vignette_slider_maps_onto_the_lens_angle() {
        let mut j = job(QualityPreset::Balanced);
        j.effects.vignette = Some(1.0);
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        // Full strength stops short of PI/2, which vignette clips at and which is a black
        // frame with a dot in the middle rather than a picture.
        assert_eq!(vf(&args), format!("vignette=angle={}", fmt_num(VIGNETTE_MAX_ANGLE)));
    }

    fn key(t: f64, x: f64, y: f64, w: f64, h: f64, on: bool) -> RedactKey {
        RedactKey { t, x, y, w, h, on }
    }

    fn redact(mode: RedactMode, keys: Vec<RedactKey>) -> Redact {
        Redact { mode, strength: 16.0, keys }
    }

    fn still(mode: RedactMode, x: f64, y: f64, w: f64, h: f64) -> Redact {
        redact(mode, vec![key(0.0, x, y, w, h, true)])
    }

    #[test]
    fn a_still_black_box_is_one_drawbox_with_no_commands() {
        let mut j = job(QualityPreset::Balanced);
        j.effects.redact = vec![still(RedactMode::Box, 0.1, 0.1, 0.2, 0.2)];
        let chain = vf(&build_args(&j, "libx264", true, 1920, 1080, 30.0, None));
        assert_eq!(chain, "drawbox@fcr0=x=192:y=108:w=384:h=216:color=black:t=fill");
        assert_eq!(filter_commands(&j, 1920, 1080, 30.0), None);
    }

    #[test]
    fn pixelate_and_blur_lay_a_changed_copy_back_through_a_box_mask() {
        let mut j = job(QualityPreset::Balanced);
        j.effects.redact = vec![
            still(RedactMode::Pixelate, 0.25, 0.5, 0.25, 0.25),
            still(RedactMode::Blur, 0.0, 0.0, 0.5, 0.5),
        ];
        let chain = vf(&build_args(&j, "libx264", true, 1920, 1080, 30.0, None));
        assert!(chain.starts_with("split=3[fcm0][fcp0][fck0];[fcp0]scale=120:67:flags=area,scale=1920:1080:flags=neighbor[fcq0];"), "{chain}");
        assert!(chain.contains("[fck0]extractplanes=y,drawbox=x=0:y=0:w=iw:h=ih:color=black:t=fill,drawbox@fcr0=x=480:y=540:w=480:h=270:color=white:t=fill[fcn0]"), "{chain}");
        assert!(chain.contains("[fcq0][fcn0]alphamerge[fca0];[fcm0][fca0]overlay,split=3[fcm1]"), "{chain}");
        assert!(chain.contains("[fcp1]gblur=sigma=16.0[fcq1]"), "{chain}");
        assert!(chain.ends_with("[fcm1][fca1]overlay"), "{chain}");
    }

    #[test]
    fn a_redaction_selects_every_pixel_it_touches() {
        // 0.10 + 0.23 of 100 px ends inside column 32, so column 32 has to be covered.
        assert_eq!(redact_rect(0.10, 0.10, 0.23, 0.23, 100, 100), Rect { x: 10, y: 10, w: 23, h: 23 });
        let r = redact_rect(0.9, 0.95, 0.5, 0.5, 1001, 999);
        assert_eq!((r.x + r.w, r.y + r.h), (1001, 999), "{r:?}");
        assert_eq!(redact_rect(0.98, 0.98, 0.02, 0.02, 20, 20), Rect { x: 18, y: 18, w: 2, h: 2 });
    }

    #[test]
    fn the_region_is_measured_in_the_cropped_frame() {
        let mut j = job(QualityPreset::Balanced);
        j.crop = Some(Rect { x: 100, y: 100, w: 800, h: 400 });
        j.effects.redact = vec![still(RedactMode::Box, 0.5, 0.5, 0.5, 0.5)];
        let chain = vf(&build_args(&j, "libx264", true, 1920, 1080, 30.0, None));
        assert!(chain.contains("drawbox@fcr0=x=400:y=200:w=400:h=200"), "{chain}");
    }

    #[test]
    fn redact_runs_after_the_crop_and_before_the_retime_scale_and_text() {
        // Before setpts, so keyframes stay on the source clock whatever the speed.
        let mut j = job(QualityPreset::Balanced);
        j.speed = 2.0;
        j.crop = Some(Rect { x: 0, y: 0, w: 1280, h: 720 });
        j.effects.redact = vec![still(RedactMode::Pixelate, 0.4, 0.4, 0.2, 0.2)];
        j.effects.text = Some(overlay("hello"));
        j.output_height = Some(480);
        let chain = vf(&build_args(&j, "libx264", true, 1920, 1080, 30.0, Some(&font())));
        let crop = chain.find("crop=1280").expect("no crop");
        let redact = chain.find("split=3[fcm0]").expect("no redact");
        let setpts = chain.find("setpts").expect("no setpts");
        let text = chain.find("drawtext").expect("no text");
        assert!(crop < redact && redact < setpts && setpts < text, "{chain}");
    }

    #[test]
    fn visibility_keyframes_become_an_enable_window_on_the_stream_clock() {
        // Keyframes are on the source timeline; the stream starts at the in point (1.5 s).
        let mut j = job(QualityPreset::Balanced);
        j.effects.redact = vec![redact(
            RedactMode::Box,
            vec![
                key(2.0, 0.1, 0.1, 0.2, 0.2, true),
                key(4.5, 0.1, 0.1, 0.2, 0.2, false),
                key(6.0, 0.1, 0.1, 0.2, 0.2, true),
            ],
        )];
        let chain = vf(&build_args(&j, "libx264", true, 1920, 1080, 30.0, None));
        assert!(chain.ends_with(":enable='lt(t,3.0)+gte(t,4.5)'"), "{chain}");
    }

    #[test]
    fn a_redaction_hidden_for_the_whole_trim_is_left_out() {
        let mut j = job(QualityPreset::Balanced);
        j.effects.redact = vec![redact(
            RedactMode::Box,
            vec![key(0.0, 0.1, 0.1, 0.2, 0.2, true), key(1.0, 0.1, 0.1, 0.2, 0.2, false)],
        )];
        // The trim starts at 1.5 s, after it was switched off.
        assert!(!has(&build_args(&j, "libx264", true, 1920, 1080, 30.0, None), "-vf"));
    }

    #[test]
    fn a_moving_redaction_is_driven_frame_by_frame_from_the_command_file() {
        let mut j = job(QualityPreset::Balanced);
        j.in_point = 0.0;
        j.out_point = 1.0;
        j.effects.redact = vec![redact(
            RedactMode::Blur,
            vec![key(0.0, 0.0, 0.0, 0.1, 0.1, true), key(1.0, 0.5, 0.0, 0.1, 0.1, true)],
        )];
        let chain = vf(&build_args(&j, "libx264", true, 1000, 1000, 10.0, None));
        assert!(chain.starts_with(&format!("sendcmd=f={COMMANDS_FILE},split=3")), "{chain}");
        assert!(chain.contains("drawbox@fcr0=x=0:y=0:w=100:h=100:color=white"), "{chain}");

        let commands = filter_commands(&j, 1000, 1000, 10.0).expect("no commands");
        // Four samples a frame at 10 fps, each moving the box 12.5 px right, and every frame
        // carrying the box exactly where it is at that frame.
        assert_eq!(commands.lines().count(), 39, "{commands}");
        assert_eq!(
            commands.lines().nth(3).unwrap(),
            "0.0875 drawbox@fcr0 x 50, drawbox@fcr0 y 0, drawbox@fcr0 w 100, drawbox@fcr0 h 100;"
        );
        for k in 1..10 {
            assert_eq!(box_x_at(0, &commands, k as f64 / 10.0), 50 * k, "frame {k}");
        }
    }

    /// The box's x at stream time `at`: the starting x, then every command due by then.
    fn box_x_at(start: i64, commands: &str, at: f64) -> i64 {
        let mut x = start;
        for line in commands.lines() {
            let (time, rest) = line.split_once(' ').unwrap();
            if time.parse::<f64>().unwrap() > at {
                break;
            }
            let value = rest.split(", ").find_map(|c| c.strip_prefix("drawbox@fcr0 x "));
            if let Some(v) = value {
                x = v.parse().unwrap();
            }
        }
        x
    }

    #[test]
    fn a_trim_between_frames_moves_the_box_on_the_source_frames() {
        // At 10 fps with the in point at 0.02 s, the frames are source 0.1, 0.2, ... (stream
        // 0.08, 0.18, ...). Each must carry the position of that source frame, not of in point
        // + n/fps. The box runs 500 px a second.
        let mut j = job(QualityPreset::Balanced);
        j.in_point = 0.02;
        j.out_point = 1.0;
        j.effects.redact = vec![redact(
            RedactMode::Box,
            vec![key(0.0, 0.0, 0.0, 0.1, 0.1, true), key(1.0, 0.5, 0.0, 0.1, 0.1, true)],
        )];
        let chain = vf(&build_args(&j, "libx264", true, 1000, 1000, 10.0, None));
        let start: i64 = chain
            .split("drawbox@fcr0=x=")
            .nth(1)
            .and_then(|rest| rest.split(':').next())
            .and_then(|x| x.parse().ok())
            .expect("no box");
        let commands = filter_commands(&j, 1000, 1000, 10.0).expect("no commands");
        for k in 1..10 {
            let source = k as f64 / 10.0;
            assert_eq!(box_x_at(start, &commands, source - 0.02), 50 * k, "frame {k}\n{commands}");
        }
        // A variable frame rate frame between the average grid lands within a few pixels of
        // where the box is at that moment, not a whole frame behind.
        let x = box_x_at(start, &commands, 0.149 - 0.02);
        assert!((x - 74).abs() <= 7, "{x}");
    }

    fn vk(t: f64, v: f64, on: bool) -> ValueKey {
        ValueKey { t, v, on }
    }

    #[test]
    fn a_keyframed_dial_runs_on_the_source_clock_and_moves_by_command() {
        let mut j = job(QualityPreset::Balanced);
        j.in_point = 0.0;
        j.out_point = 1.0;
        j.speed = 2.0;
        j.effects.brightness = Some(1.0);
        j.effects.keys.brightness = vec![vk(0.0, 1.0, true), vk(1.0, 2.0, true)];
        j.effects.vignette = Some(0.5);
        let chain = vf(&build_args(&j, "libx264", true, 1000, 1000, 10.0, None));
        let mixer = chain.find("colorchannelmixer@fcxb=rr=1.0:gg=1.0:bb=1.0").expect("no keyed mixer");
        assert!(chain.starts_with(&format!("sendcmd=f={COMMANDS_FILE}")), "{chain}");
        // Ahead of the speed change, with the static vignette, so the keyframes are source time.
        assert!(mixer < chain.find("setpts").unwrap(), "{chain}");
        assert!(chain.find("vignette=angle").unwrap() < chain.find("setpts").unwrap(), "{chain}");
        let commands = filter_commands(&j, 1000, 1000, 10.0).expect("no commands");
        let first = commands.lines().next().unwrap();
        assert_eq!(
            first,
            "0.0500 colorchannelmixer@fcxb rr 1.1, colorchannelmixer@fcxb gg 1.1, colorchannelmixer@fcxb bb 1.1;"
        );
    }

    #[test]
    fn unkeyed_effects_stay_after_the_speed_change() {
        let mut j = job(QualityPreset::Balanced);
        j.speed = 2.0;
        j.effects.brightness = Some(1.2);
        let chain = vf(&build_args(&j, "libx264", true, 1920, 1080, 30.0, None));
        assert!(chain.find("setpts").unwrap() < chain.find("colorchannelmixer=rr=1.2").unwrap(), "{chain}");
        assert!(!chain.contains("sendcmd"), "{chain}");
    }

    #[test]
    fn a_dial_switched_off_by_a_keyframe_gets_an_enable_and_its_own_eq() {
        let mut j = job(QualityPreset::Balanced);
        j.in_point = 1.0;
        j.out_point = 5.0;
        j.effects.contrast = Some(1.5);
        j.effects.saturation = Some(0.5);
        j.effects.keys.contrast = vec![vk(2.0, 1.5, true), vk(4.0, 1.5, false)];
        let chain = vf(&build_args(&j, "libx264", true, 1920, 1080, 30.0, None));
        // On until source 4 s, which is stream 3 s. A flat dial sends no commands.
        assert!(chain.contains("eq@fcxc=contrast=1.5:enable='lt(t,3.0)'"), "{chain}");
        assert!(chain.contains("eq=saturation=0.5"), "{chain}");
        assert!(!chain.contains("sendcmd"), "{chain}");
        assert_eq!(filter_commands(&j, 1920, 1080, 30.0), None);
    }

    #[test]
    fn keyframes_that_never_turn_a_dial_on_inside_the_trim_drop_it() {
        let mut j = job(QualityPreset::Balanced);
        j.in_point = 0.0;
        j.out_point = 2.0;
        j.effects.blur = Some(4.0);
        j.effects.keys.blur = vec![vk(0.0, 4.0, false), vk(3.0, 4.0, true)];
        let chain = vf(&build_args(&j, "libx264", true, 1920, 1080, 30.0, None));
        assert!(!chain.contains("gblur"), "{chain}");
    }

    #[test]
    fn a_keyframed_vignette_is_an_expression_in_stream_time() {
        let mut j = job(QualityPreset::Balanced);
        j.in_point = 1.0;
        j.out_point = 3.0;
        j.effects.vignette = Some(0.0);
        j.effects.keys.vignette = vec![vk(1.0, 0.0, true), vk(3.0, 1.0, true)];
        let chain = vf(&build_args(&j, "libx264", true, 1920, 1080, 30.0, None));
        let max = fmt_num(VIGNETTE_MAX_ANGLE);
        let expected = format!(
            "vignette=angle='lt(t,0.0)*(0.0)+gte(t,0.0)*lt(t,2.0)*(0.0+({max})*(t-(0.0))/2.0)+gte(t,2.0)*({max})':eval=frame"
        );
        assert!(chain.contains(&expected), "{chain}");
    }

    #[test]
    fn commands_due_together_share_one_line() {
        let mut j = job(QualityPreset::Balanced);
        j.in_point = 0.0;
        j.out_point = 1.0;
        j.effects.hue = Some(0.0);
        j.effects.keys.hue = vec![vk(0.0, 0.0, true), vk(1.0, 100.0, true)];
        j.effects.blur = Some(1.0);
        j.effects.keys.blur = vec![vk(0.0, 1.0, true), vk(1.0, 11.0, true)];
        let commands = filter_commands(&j, 1000, 1000, 10.0).expect("no commands");
        assert_eq!(
            commands.lines().next().unwrap(),
            "0.0500 hue@fcxh h 10.0, gblur@fcxg sigma 2.0, gblur@fcxg sigmaV 2.0;"
        );
        assert_eq!(commands.lines().count(), 9);
    }

    #[test]
    fn text_keyframes_land_on_the_finished_clip_and_keep_the_plate_steady() {
        let mut j = job(QualityPreset::Balanced);
        j.in_point = 2.0;
        j.out_point = 6.0;
        j.speed = 2.0;
        let mut text = overlay("hi");
        text.boxed = true;
        j.effects.text = Some(text);
        // Off until source 4 s (finished clip 1 s), then fading in to full by source 6 s (2 s).
        j.effects.keys.text = vec![vk(2.0, 0.2, false), vk(4.0, 0.2, true), vk(6.0, 1.0, true)];
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, Some(&font()));
        let chain = vf(&args);
        let plate = chain.find("@0.0:x=(w-text_w)/2").expect("no plate pass");
        let words = chain.find("alpha='lt(t,0.0)*(0.2)+gte(t,0.0)*lt(t,1.0)*(0.2)+gte(t,1.0)*lt(t,2.0)*(0.2+(0.8)*(t-(1.0))/1.0)+gte(t,2.0)*(1.0)':enable='gte(t,1.0)'");
        let words = words.unwrap_or_else(|| panic!("{chain}"));
        assert!(plate < words, "{chain}");
        assert_eq!(chain.matches("box=1").count(), 1, "{chain}");
    }

    #[test]
    fn under_a_speed_curve_text_opacity_still_moves_evenly_on_the_source_clock() {
        let mut j = job(QualityPreset::Balanced);
        j.in_point = 0.0;
        j.out_point = 4.0;
        j.ramp = vec![SpeedPoint { t: 0.0, speed: 1.0 }, SpeedPoint { t: 4.0, speed: 16.0 }];
        let keys = vec![vk(0.0, 0.0, true), vk(4.0, 1.0, true)];
        let points = text_points(&j, &keys, 30.0);
        let at = output_time(&j, 2.0);
        let i = points.windows(2).position(|w| w[1].0 >= at).unwrap();
        let ((t0, v0), (t1, v1)) = (points[i], points[i + 1]);
        let v = v0 + (v1 - v0) * (at - t0) / (t1 - t0);
        // Halfway through the source is half opacity, wherever the curve puts it.
        assert!((v - 0.5).abs() < 0.01, "{v}");
    }

    /// Opacity on the finished clip at `at`, read off the points the way drawtext's alpha does.
    fn opacity_at(points: &[(f64, f64)], at: f64) -> f64 {
        let i = points.windows(2).position(|w| w[1].0 >= at).unwrap();
        let ((t0, v0), (t1, v1)) = (points[i], points[i + 1]);
        if t1 > t0 { v0 + (v1 - v0) * (at - t0) / (t1 - t0) } else { v1 }
    }

    #[test]
    fn a_short_fade_in_slow_motion_keeps_its_shape_beside_a_long_one() {
        let mut j = job(QualityPreset::Balanced);
        j.in_point = 0.0;
        j.out_point = 30.0;
        j.ramp = vec![SpeedPoint { t: 0.0, speed: 0.05 }, SpeedPoint { t: 0.2, speed: 1.6 }];
        let keys = vec![vk(0.0, 0.0, true), vk(0.2, 1.0, true), vk(30.0, 0.0, true)];
        let points = text_points(&j, &keys, 30.0);
        let v = opacity_at(&points, output_time(&j, 0.1));
        assert!((v - 0.5).abs() < 0.05, "{v}");
    }

    #[test]
    fn several_text_fades_under_a_speed_curve_stay_inside_a_windows_command_line() {
        let mut j = job(QualityPreset::Balanced);
        j.in_point = 0.0;
        j.out_point = 30.0;
        j.ramp = vec![SpeedPoint { t: 0.0, speed: 1.0 }, SpeedPoint { t: 30.0, speed: 16.0 }];
        j.effects.text = Some(overlay("hi"));
        j.effects.keys.text =
            vec![vk(0.0, 0.0, true), vk(10.0, 1.0, true), vk(20.0, 0.0, true), vk(30.0, 1.0, true)];
        assert!(text_points(&j, &j.effects.keys.text, 30.0).len() <= 125);
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, Some(&font()));
        let length: usize = args.iter().map(|a| a.len() + 3).sum();
        assert!(length < 20_000, "{length}");
    }

    #[test]
    fn text_keyframes_with_one_opacity_only_switch_it() {
        let mut j = job(QualityPreset::Balanced);
        j.in_point = 0.0;
        j.out_point = 4.0;
        j.effects.text = Some(overlay("hi"));
        j.effects.keys.text = vec![vk(1.0, 0.9, true), vk(3.0, 0.9, false)];
        let chain = vf(&build_args(&j, "libx264", true, 1920, 1080, 30.0, Some(&font())));
        assert_eq!(chain.matches("drawtext=").count(), 1, "{chain}");
        assert!(chain.contains("@0.9:x=(w-text_w)/2:y=h-text_h-h*0.04:enable='lt(t,3.0)'"), "{chain}");
        assert!(!chain.contains("alpha="), "{chain}");
    }

    #[test]
    fn a_resize_between_keyframes_is_interpolated() {
        let keys = vec![key(0.0, 0.0, 0.0, 0.2, 0.2, true), key(2.0, 0.2, 0.2, 0.4, 0.6, false)];
        let (x, y, w, h, on) = redact_state(&keys, 1.0);
        assert!((x - 0.1).abs() < 1e-9 && (y - 0.1).abs() < 1e-9, "{x} {y}");
        assert!((w - 0.3).abs() < 1e-9 && (h - 0.4).abs() < 1e-9, "{w} {h}");
        assert!(on, "visibility holds until the next keyframe");
        assert!(!redact_state(&keys, 5.0).4);
    }

    #[test]
    fn the_gif_chain_carries_the_redact_ahead_of_its_palette() {
        let mut j = job(QualityPreset::Balanced);
        j.format = ExportFormat::Gif;
        j.output = "C:\\clips\\out.gif".to_string();
        j.effects.redact = vec![still(RedactMode::Pixelate, 0.1, 0.1, 0.3, 0.3)];
        let chain = value_after(&build_args(&j, "libx264", true, 1920, 1080, 30.0, None), "-filter_complex")
            .unwrap()
            .to_string();
        let redact = chain.find("[fcm0][fca0]overlay").expect("no redact");
        assert!(redact < chain.find("palettegen").unwrap(), "{chain}");
    }

    #[test]
    fn an_audio_only_export_takes_no_redact() {
        let mut j = job(QualityPreset::Balanced);
        j.format = ExportFormat::Mp3;
        j.output = "C:\\clips\\out.mp3".to_string();
        j.effects.redact = vec![still(RedactMode::Blur, 0.1, 0.1, 0.3, 0.3)];
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        assert!(!args.iter().any(|a| a.contains("fcr0")), "{args:?}");
        assert_eq!(filter_commands(&j, 1920, 1080, 30.0), None);
    }

    #[test]
    fn export_job_reads_the_redact_list_the_frontend_sends() {
        let json = r#"[{"mode":"pixelate","strength":12,"keys":[{"t":0.5,"x":0.1,"y":0.2,"w":0.3,"h":0.4,"on":true}]}]"#;
        let r: Vec<Redact> = serde_json::from_str(json).unwrap();
        assert_eq!(
            r,
            vec![Redact { mode: RedactMode::Pixelate, strength: 12.0, keys: vec![key(0.5, 0.1, 0.2, 0.3, 0.4, true)] }]
        );
    }

    #[test]
    fn blur_goes_in_before_the_scale_and_text_after_it() {
        // A sigma is in source pixels. Blurring first keeps it proportional at any export
        // size; drawing the text last keeps the letters crisp at the size they end up.
        let mut j = job(QualityPreset::Balanced);
        j.effects.blur = Some(6.0);
        j.effects.text = Some(overlay("hello"));
        j.output_height = Some(720);
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, Some(&font()));
        let chain = vf(&args);

        let blur = chain.find("gblur").expect("no blur in the chain");
        let scale = chain.find("scale=").expect("no scale in the chain");
        let text = chain.find("drawtext").expect("no text in the chain");
        assert!(blur < scale && scale < text, "{chain}");
    }

    #[test]
    fn the_overlay_text_never_enters_the_filtergraph() {
        // A colon separates filter options, a quote opens a quoted section and a percent sign
        // starts an expansion. All three are ordinary things to type into a caption, so the
        // words travel in a file and expansion is switched off rather than escaped.
        let mut j = job(QualityPreset::Balanced);
        j.effects.text = Some(overlay("50%: it's \\fine\\"));
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, Some(&font()));
        let chain = vf(&args);

        assert!(!chain.contains("it's"), "{chain}");
        assert!(!chain.contains("50%"), "{chain}");
        assert!(chain.contains(&format!("textfile={OVERLAY_TEXT_FILE}")), "{chain}");
        assert!(chain.contains("expansion=none"), "{chain}");
    }

    #[test]
    fn the_text_file_is_named_relative_to_ffmpegs_working_directory() {
        // Not a style choice: a filtergraph path must be quoted, and a quoted one cannot carry
        // an apostrophe - which the temp path under a user called O'Brien would. export.rs
        // sets the child's cwd to match, and the two only work together.
        let mut j = job(QualityPreset::Balanced);
        j.effects.text = Some(overlay("hi"));
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, Some(&font()));
        let chain = vf(&args);
        assert!(chain.contains(&format!("textfile={OVERLAY_TEXT_FILE}:")), "{chain}");
        assert!(!chain.contains("textfile='"), "{chain}");
    }

    #[test]
    fn the_font_path_is_quoted_with_its_drive_colon_escaped() {
        let mut j = job(QualityPreset::Balanced);
        j.effects.text = Some(overlay("hi"));
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, Some(&font()));
        assert!(
            vf(&args).contains("fontfile='C\\:/Windows/Fonts/arial.ttf'"),
            "{}",
            vf(&args)
        );
    }

    #[test]
    fn the_colour_input_hex_becomes_an_ffmpeg_colour() {
        assert_eq!(ffmpeg_color("#FFcc00"), "0xffcc00");
        assert_eq!(ffmpeg_color("112233"), "0x112233");
        // Anything unreadable falls back rather than emitting a filter ffmpeg will reject.
        assert_eq!(ffmpeg_color("rebeccapurple"), "0xffffff");
        assert_eq!(ffmpeg_color("#12345"), "0xffffff");
    }

    #[test]
    fn every_text_anchor_maps_onto_a_pair_of_drawtext_expressions() {
        let cases = [
            (TextAnchorX::Left, TextAnchorY::Top, "x=h*0.04", "y=h*0.04"),
            (
                TextAnchorX::Center,
                TextAnchorY::Middle,
                "x=(w-text_w)/2",
                "y=(h-text_h)/2",
            ),
            (
                TextAnchorX::Right,
                TextAnchorY::Bottom,
                "x=w-text_w-h*0.04",
                "y=h-text_h-h*0.04",
            ),
        ];
        for (anchor_x, anchor_y, x, y) in cases {
            let mut j = job(QualityPreset::Balanced);
            let mut o = overlay("hi");
            o.anchor_x = anchor_x;
            o.anchor_y = anchor_y;
            j.effects.text = Some(o);
            let chain = vf(&build_args(&j, "libx264", true, 1920, 1080, 30.0, Some(&font())));
            assert!(chain.contains(&format!(":{x}:")), "{chain}");
            assert!(chain.contains(&format!(":{y}")), "{chain}");
        }
    }

    #[test]
    fn the_text_is_dropped_rather_than_half_emitted_when_no_font_was_found() {
        // build_args is handed None when the machine has no usable font. Emitting drawtext
        // without a fontfile would fail the whole export over one optional overlay.
        let mut j = job(QualityPreset::Balanced);
        j.effects.text = Some(overlay("hi"));
        j.effects.blur = Some(4.0);
        let chain = vf(&build_args(&j, "libx264", true, 1920, 1080, 30.0, None));
        assert!(!chain.contains("drawtext"), "{chain}");
        assert!(chain.contains("gblur"), "{chain}");
    }

    #[test]
    fn fades_are_measured_on_the_output_timeline_not_the_source_one() {
        // A 10 s trim at 2x is a 5 s clip, so a fade out one second long starts at 4.
        let mut j = job(QualityPreset::Balanced);
        j.speed = 2.0;
        j.effects.fade_out = Some(1.0);
        let chain = vf(&build_args(&j, "libx264", true, 1920, 1080, 30.0, None));
        assert!(chain.contains("fade=t=out:st=4.000:d=1.000"), "{chain}");
    }

    #[test]
    fn a_fade_longer_than_the_clip_is_trimmed_to_the_clip() {
        let mut j = job(QualityPreset::Balanced);
        j.out_point = j.in_point + 2.0;
        j.effects.fade_in = Some(30.0);
        j.effects.fade_out = Some(30.0);
        let chain = vf(&build_args(&j, "libx264", true, 1920, 1080, 30.0, None));
        assert!(chain.contains("fade=t=in:st=0:d=2.000"), "{chain}");
        assert!(chain.contains("fade=t=out:st=0.000:d=2.000"), "{chain}");
    }

    #[test]
    fn fades_sit_after_reverse_in_both_chains() {
        // reverse is the last filter that changes which end is the start, so a fade in put
        // ahead of it would be seen as a fade out.
        let mut j = job(QualityPreset::Balanced);
        j.reverse = true;
        j.effects.fade_in = Some(0.5);
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);

        let chain = vf(&args);
        assert!(
            chain.find("reverse").unwrap() < chain.find("fade=t=in").unwrap(),
            "{chain}"
        );

        let audio = value_after(&args, "-af").unwrap_or("");
        assert!(
            audio.find("areverse").unwrap() < audio.find("afade=t=in").unwrap(),
            "{audio}"
        );
    }

    #[test]
    fn the_audio_fades_with_the_picture() {
        let mut j = job(QualityPreset::Balanced);
        j.effects.fade_in = Some(0.5);
        j.effects.fade_out = Some(1.5);
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        assert_eq!(
            value_after(&args, "-af"),
            Some("afade=t=in:st=0:d=0.500,afade=t=out:st=8.500:d=1.500")
        );
    }

    #[test]
    fn an_audio_only_export_fades_but_takes_no_picture_effects() {
        let mut j = job(QualityPreset::Balanced);
        j.format = ExportFormat::Mp3;
        j.output = "C:\\clips\\out.mp3".to_string();
        j.effects.fade_in = Some(0.5);
        j.effects.blur = Some(9.0);
        j.effects.text = Some(overlay("hi"));
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, Some(&font()));

        assert!(value_after(&args, "-af").unwrap().contains("afade=t=in"), "{args:?}");
        assert!(!has(&args, "-vf"), "{args:?}");
        assert!(!args.iter().any(|a| a.contains("gblur") || a.contains("drawtext")), "{args:?}");
    }

    #[test]
    fn a_silent_source_gets_no_afade_either() {
        let mut j = job(QualityPreset::Balanced);
        j.effects.fade_in = Some(0.5);
        let args = build_args(&j, "libx264", false, 1920, 1080, 30.0, None);
        assert!(!has(&args, "-af"), "{args:?}");
        assert!(vf(&args).contains("fade=t=in"), "{args:?}");
    }

    #[test]
    fn the_gif_chain_carries_the_effects_into_its_filter_complex() {
        let mut j = job(QualityPreset::Balanced);
        j.format = ExportFormat::Gif;
        j.output = "C:\\clips\\out.gif".to_string();
        j.effects.blur = Some(3.0);
        j.effects.text = Some(overlay("hi"));
        j.effects.fade_in = Some(0.5);
        let chain = value_after(&build_args(&j, "libx264", true, 1920, 1080, 30.0, Some(&font())), "-filter_complex")
            .unwrap()
            .to_string();

        // Everything still has to land ahead of the palette pass, which is the only branch.
        let palette = chain.find("palettegen").expect("no palette pass");
        for needle in ["gblur", "drawtext", "fade=t=in"] {
            let at = chain.find(needle).unwrap_or_else(|| panic!("no {needle} in {chain}"));
            assert!(at < palette, "{needle} landed after the palette: {chain}");
        }
    }

    #[test]
    fn a_lossless_job_emits_no_effect_filters() {
        // export.rs refuses this combination; build_args is reached anyway by the tests, and
        // the stream-copy branch returns before any filter is considered.
        let mut j = job(QualityPreset::Balanced);
        j.lossless = true;
        j.effects.blur = Some(4.0);
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        assert!(!has(&args, "-vf"), "{args:?}");
        assert!(has_pair(&args, "-c", "copy"), "{args:?}");
    }

    // -- the IPC shape -------------------------------------------------------

    #[test]
    fn export_job_deserialises_the_camel_case_ipc_shape() {
        // This JSON is what the frontend's invoke() actually sends: a drifted serde rename fails
        // every export at the boundary, and this test is what names the field.
        let json = r#"{
            "input": "a.mp4", "output": "b.m4a",
            "inPoint": 0.0, "outPoint": 2.0,
            "speed": 1.0, "crop": null, "mute": false,
            "reverse": true, "normalize": true, "volume": 1.5,
            "format": "m4a", "quality": "fit",
            "targetMb": 2.5, "lossless": false,
            "outputHeight": 720, "videoKbps": null
        }"#;
        let j: ExportJob = serde_json::from_str(json).unwrap();
        assert!(j.reverse);
        assert!(j.normalize);
        assert_eq!(j.volume, 1.5);
        assert_eq!(j.format, ExportFormat::M4a);
        assert_eq!(j.quality, QualityPreset::Fit);
        assert_eq!(j.target_mb, Some(2.5));
        assert_eq!(j.output_height, Some(720));
        assert_eq!(j.video_kbps, None);
    }

    // -- trim ---------------------------------------------------------------

    #[test]
    fn lossless_trim_is_a_stream_copy_with_no_filters() {
        let mut j = job(QualityPreset::Balanced);
        j.lossless = true;
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);

        assert_eq!(
            args,
            vec![
                "-y",
                "-progress",
                "pipe:1",
                "-nostats",
                "-ss",
                "1.500",
                "-t",
                "10.000",
                "-i",
                "C:\\clips\\my video.mp4",
                "-map",
                "0:v:0",
                "-map",
                "0:a?",
                "-c",
                "copy",
                "-avoid_negative_ts",
                "make_zero",
                "-movflags",
                "+faststart",
                "C:\\clips\\my video_clip.mp4",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<String>>()
        );
    }

    #[test]
    fn lossless_on_a_silent_file_omits_the_audio_map() {
        let mut j = job(QualityPreset::Balanced);
        j.lossless = true;
        let args = build_args(&j, "libx264", false, 1920, 1080, 30.0, None);
        assert!(!has_pair(&args, "-map", "0:a:0?"));
        assert!(has_pair(&args, "-map", "0:v:0"));
        assert!(has_pair(&args, "-c", "copy"));
    }

    #[test]
    fn lossless_into_mkv_is_a_stream_copy_without_movflags() {
        // The mkv escape hatch of losslessEligible: any codec fits in
        // Matroska, but the Matroska muxer does not own -movflags.
        let mut j = job(QualityPreset::Balanced);
        j.lossless = true;
        j.format = ExportFormat::Mkv;
        j.output = "C:\\clips\\my video_clip.mkv".to_string();
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        assert!(has_pair(&args, "-c", "copy"));
        assert!(!has(&args, "-movflags"));
        assert_eq!(args.last().unwrap(), "C:\\clips\\my video_clip.mkv");
    }

    #[test]
    fn trim_uses_input_side_duration_not_output_side_to() {
        let mut j = job(QualityPreset::Balanced);
        j.in_point = 4.0;
        j.out_point = 9.0;
        j.speed = 2.0;
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);

        // -t is the source window (5s), unaffected by the 2x speed, and both
        // seek flags sit in front of -i.
        assert_eq!(value_after(&args, "-ss"), Some("4.000"));
        assert_eq!(value_after(&args, "-t"), Some("5.000"));
        assert!(!has(&args, "-to"));
        assert!(index_of(&args, "-ss").unwrap() < index_of(&args, "-i").unwrap());
        assert!(index_of(&args, "-t").unwrap() < index_of(&args, "-i").unwrap());
    }

    #[test]
    fn output_duration_divides_the_trim_by_speed() {
        let mut j = job(QualityPreset::Balanced);
        j.in_point = 2.0;
        j.out_point = 12.0;
        j.speed = 2.0;
        assert!((output_duration(&j) - 5.0).abs() < 1e-9);
        j.speed = 0.25;
        assert!((output_duration(&j) - 40.0).abs() < 1e-9);
        j.speed = 0.0;
        assert_eq!(output_duration(&j), 0.0);
        j.speed = 1.0;
        j.out_point = 1.0;
        assert_eq!(output_duration(&j), 0.0);
    }

    // -- speed --------------------------------------------------------------

    #[test]
    fn a_curve_settles_the_frame_rate_where_a_single_speed_does_not_need_to() {
        // One speed leaves the clip evenly spaced, just at another rate, and the muxer writes
        // that as it stands. A curve leaves frames bunched where it ran fast, and ffmpeg's own
        // conversion to a constant rate overshoots the length the audio is padded to.
        let mut j = job(QualityPreset::High);
        j.speed = 2.0;
        let graph = build_args(&j, "libx264", true, 1920, 1080, 30.0, None).join(" ");
        assert!(graph.contains("setpts=PTS/2.0"), "{graph}");
        assert!(!graph.contains("fps=30"), "{graph}");

        j.speed = 1.0;
        j.ramp = vec![
            SpeedPoint { t: 0.0, speed: 1.0 },
            SpeedPoint { t: 2.0, speed: 4.0 },
        ];
        let graph = build_args(&j, "libx264", true, 1920, 1080, 30.0, None).join(" ");
        assert!(graph.contains("setpts='("), "{graph}");
        assert!(graph.contains("fps=30"), "{graph}");
        // The expression itself, not a division: a curve has no single speed to divide by.
        assert!(!graph.contains("setpts=PTS/"), "{graph}");
    }

    #[test]
    fn a_curve_caps_the_frame_rate_it_settles_on() {
        let mut j = job(QualityPreset::High);
        j.ramp = vec![
            SpeedPoint { t: 0.0, speed: 1.0 },
            SpeedPoint { t: 2.0, speed: 4.0 },
        ];
        let graph = build_args(&j, "libx264", true, 1920, 1080, 1000.0, None).join(" ");
        assert!(graph.contains("fps=240"), "{graph}");
        assert!(!graph.contains("fps=1000"), "{graph}");
    }


    #[test]
    fn atempo_chains_outside_its_supported_range() {
        assert_eq!(atempo_chain(1.0), Vec::<String>::new());
        assert_eq!(atempo_chain(0.5), vec!["atempo=0.5"]);
        assert_eq!(atempo_chain(2.0), vec!["atempo=2.0"]);
        assert_eq!(atempo_chain(0.25), vec!["atempo=0.5", "atempo=0.5"]);
        assert_eq!(atempo_chain(4.0), vec!["atempo=2.0", "atempo=2.0"]);
        assert_eq!(atempo_chain(1.5), vec!["atempo=1.5"]);
        assert_eq!(atempo_chain(0.75), vec!["atempo=0.75"]);
        assert_eq!(atempo_chain(3.0), vec!["atempo=2.0", "atempo=1.5"]);
        assert_eq!(atempo_chain(0.3), vec!["atempo=0.5", "atempo=0.6"]);
    }

    #[test]
    fn atempo_chains_the_full_widened_range() {
        // 0.05 and 20 are the extremes the number input allows: four halving stages bring 0.05 up to
        // 0.8, four doubling stages bring 20 down to 1.25, every one inside atempo's 0.5..2.0 window.
        assert_eq!(
            atempo_chain(0.05),
            vec![
                "atempo=0.5",
                "atempo=0.5",
                "atempo=0.5",
                "atempo=0.5",
                "atempo=0.8"
            ]
        );
        assert_eq!(
            atempo_chain(20.0),
            vec![
                "atempo=2.0",
                "atempo=2.0",
                "atempo=2.0",
                "atempo=2.0",
                "atempo=1.25"
            ]
        );
    }

    #[test]
    fn atempo_stages_multiply_back_to_the_requested_speed() {
        for speed in [0.05f64, 0.1, 0.25, 0.3, 0.5, 0.75, 1.5, 2.0, 3.0, 4.0, 8.0, 20.0] {
            let product: f64 = atempo_chain(speed)
                .iter()
                .map(|part| part.trim_start_matches("atempo=").parse::<f64>().unwrap())
                .product();
            assert!(
                (product - speed).abs() < 1e-6,
                "chain for {} multiplied to {}",
                speed,
                product
            );
        }
    }

    #[test]
    fn speed_sets_both_setpts_and_atempo() {
        let mut j = job(QualityPreset::Balanced);
        j.speed = 0.25;
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        assert_eq!(value_after(&args, "-vf"), Some("setpts=PTS/0.25"));
        assert_eq!(value_after(&args, "-af"), Some("atempo=0.5,atempo=0.5"));

        j.speed = 4.0;
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        assert_eq!(value_after(&args, "-vf"), Some("setpts=PTS/4.0"));
        assert_eq!(value_after(&args, "-af"), Some("atempo=2.0,atempo=2.0"));

        j.speed = 2.0;
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        assert_eq!(value_after(&args, "-af"), Some("atempo=2.0"));
    }

    #[test]
    fn speed_of_one_emits_no_filters_at_all() {
        let args = build_args(
            &job(QualityPreset::Balanced),
            "libx264",
            true,
            1920,
            1080,
            30.0,
            None,
        );
        assert!(!has(&args, "-vf"));
        assert!(!has(&args, "-af"));
    }

    #[test]
    fn muted_and_silent_sources_get_no_atempo() {
        let mut j = job(QualityPreset::Balanced);
        j.speed = 2.0;
        j.mute = true;
        assert!(!has(
            &build_args(&j, "libx264", true, 1920, 1080, 30.0, None),
            "-af"
        ));

        j.mute = false;
        assert!(!has(
            &build_args(&j, "libx264", false, 1920, 1080, 30.0, None),
            "-af"
        ));
    }

    // -- volume -------------------------------------------------------------

    #[test]
    fn volume_sits_after_atempo_and_unity_volume_is_omitted() {
        let mut j = job(QualityPreset::Balanced);
        j.speed = 2.0;
        j.volume = 1.5;
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        assert_eq!(value_after(&args, "-af"), Some("atempo=2.0,volume=1.5"));

        // 1.0 is "unchanged": the filter must vanish, not read volume=1.0.
        j.volume = 1.0;
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        assert_eq!(value_after(&args, "-af"), Some("atempo=2.0"));

        // A very quiet source needs far more than the slider's 200%, and the filter takes it.
        j.volume = 9.5;
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        assert_eq!(value_after(&args, "-af"), Some("atempo=2.0,volume=9.5"));

        // Volume alone still produces an -af.
        j.speed = 1.0;
        j.volume = 0.5;
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        assert_eq!(value_after(&args, "-af"), Some("volume=0.5"));
    }

    #[test]
    fn normalising_replaces_the_manual_gain_and_sits_after_the_tempo_change() {
        let mut j = job(QualityPreset::Balanced);
        j.normalize = true;
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        assert_eq!(
            value_after(&args, "-af"),
            Some("aeval='val(ch)+0.00004*(random(ch)-0.5)':c=same:enable='lt(t,3.2)',loudnorm=I=-16:TP=-1.5:LRA=11:measured_thresh=-99,aresample=48000")
        );

        // atempo first, so loudnorm measures the audio at the speed it will be heard at.
        j.speed = 2.0;
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        assert_eq!(
            value_after(&args, "-af"),
            Some("atempo=2.0,aeval='val(ch)+0.00004*(random(ch)-0.5)':c=same:enable='lt(t,3.2)',loudnorm=I=-16:TP=-1.5:LRA=11:measured_thresh=-99,aresample=48000")
        );

        // The pair the UI actually produces: normalise to a known level, then trim from it.
        j.speed = 1.0;
        j.volume = 0.5;
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        assert_eq!(
            value_after(&args, "-af"),
            Some("aeval='val(ch)+0.00004*(random(ch)-0.5)':c=same:enable='lt(t,3.2)',loudnorm=I=-16:TP=-1.5:LRA=11:measured_thresh=-99,aresample=48000,volume=0.5")
        );
    }

    #[test]
    fn normalising_a_muted_export_emits_nothing() {
        let mut j = job(QualityPreset::Balanced);
        j.normalize = true;
        j.mute = true;
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        assert!(!has(&args, "-af"), "{args:?}");
    }

    #[test]
    fn volume_on_a_muted_export_emits_nothing() {
        let mut j = job(QualityPreset::Balanced);
        j.volume = 2.0;
        j.mute = true;
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        assert!(!has(&args, "-af"));
    }

    // -- reverse ------------------------------------------------------------

    #[test]
    fn reverse_is_appended_last_in_both_filter_chains() {
        let mut j = job(QualityPreset::Balanced);
        j.speed = 2.0;
        j.volume = 1.5;
        j.reverse = true;
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        assert_eq!(value_after(&args, "-vf"), Some("setpts=PTS/2.0,reverse"));
        assert_eq!(
            value_after(&args, "-af"),
            Some("atempo=2.0,volume=1.5,areverse")
        );
    }

    #[test]
    fn reverse_comes_after_the_fit_downscale() {
        // reverse buffers every frame it is handed, so it has to sit behind
        // the scale filter where the frames are already small.
        let mut j = fit_job(10.0);
        j.in_point = 0.0;
        j.out_point = 60.0;
        j.mute = true;
        j.reverse = true;
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        assert_eq!(value_after(&args, "-vf"), Some("scale=1280:-2,reverse"));
    }

    #[test]
    fn reverse_alone_still_reverses_both_streams() {
        let mut j = job(QualityPreset::Balanced);
        j.reverse = true;
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        assert_eq!(value_after(&args, "-vf"), Some("reverse"));
        assert_eq!(value_after(&args, "-af"), Some("areverse"));
    }

    // -- distortion ---------------------------------------------------------

    fn sky_lens() -> LensJob {
        LensJob {
            from: DistortFrom::Fisheye,
            cx: 1920.0,
            cy: 1065.0,
            r: 805.0,
            lens_fov: 180.0,
            projection: LensProjection::Equidistant,
            in_h_fov: 90.0,
            in_v_fov: 59.0,
            to: DistortTo::Normal,
            yaw: 0.0,
            pitch: 35.5,
            roll: -180.0,
            h_fov: 70.0,
            v_fov: 42.5,
            render_height: 0,
            crop_y: 0,
            width: 722,
            height: 406,
        }
    }

    const SKY_MASK: &str = "format=yuva420p[lenssq];color=c=white:s=1610x1610:r=1:d=1,format=gray,geq=lum='if(lte((X-804.5)*(X-804.5)+(Y-804.5)*(Y-804.5),648025),255,0)'[lensmask];[lenssq][lensmask]alphamerge,premultiply=inplace=1,format=yuv420p,";

    #[test]
    fn a_fisheye_is_cut_square_masked_to_its_circle_and_reprojected() {
        let mut j = job(QualityPreset::Balanced);
        j.lens = Some(sky_lens());
        let args = build_args(&j, "libx264", true, 3840, 2160, 30.0, None);
        assert_eq!(
            value_after(&args, "-vf"),
            Some(format!("crop=1610:1610:1114:260,{SKY_MASK}v360=input=fisheye:ih_fov=180:iv_fov=180:output=flat:h_fov=70:v_fov=42.5:yaw=0:pitch=35.5:roll=-180:w=722:h=406:interp=cubic,setsar=1").as_str())
        );
    }

    #[test]
    fn a_circle_past_the_frame_edge_is_padded_back_to_its_full_square() {
        let mut j = job(QualityPreset::Balanced);
        let mut lens = sky_lens();
        lens.cy = 700.0;
        lens.r = 800.0;
        j.lens = Some(lens);
        let args = build_args(&j, "libx264", true, 3840, 2160, 30.0, None);
        let vf = value_after(&args, "-vf").unwrap();
        assert!(vf.starts_with("crop=1600:1500:1120:0,pad=1600:1600:0:100:black,format=yuva420p[lenssq]"), "{vf}");
    }

    #[test]
    fn distortion_replaces_the_crop_and_sets_the_frame_size_downstream() {
        let mut j = job(QualityPreset::Balanced);
        j.crop = Some(Rect { x: 0, y: 0, w: 640, h: 360 });
        j.lens = Some(sky_lens());
        j.output_height = Some(360);
        let args = build_args(&j, "libx264", true, 3840, 2160, 30.0, None);
        let vf = value_after(&args, "-vf").unwrap();
        assert!(!vf.contains("crop=640"), "{vf}");
        // 722x406 scaled to a 360 short edge.
        assert!(vf.contains("setsar=1,scale="), "{vf}");
        assert_eq!(cropped_size(&j, 3840, 2160), (722, 406));
    }

    #[test]
    fn distortion_follows_the_turn() {
        let mut j = job(QualityPreset::Balanced);
        j.orientation = Orientation { rotate: 90, flip_h: false, flip_v: false };
        let mut lens = sky_lens();
        lens.cx = 1080.0;
        lens.cy = 1920.0;
        lens.r = 1080.0;
        j.lens = Some(lens);
        let args = build_args(&j, "libx264", true, 3840, 2160, 30.0, None);
        let vf = value_after(&args, "-vf").unwrap();
        assert!(vf.starts_with("transpose=1,crop=2160:2160:0:840,format=yuva420p"), "{vf}");
    }

    #[test]
    fn a_circle_barely_on_the_frame_cuts_on_even_pixels_only() {
        let mut j = job(QualityPreset::Balanced);
        let mut lens = sky_lens();
        lens.cx = -804.0;
        lens.cy = 1065.5;
        lens.r = 805.0;
        j.lens = Some(lens);
        let args = build_args(&j, "libx264", true, 1921, 1081, 30.0, None);
        let vf = value_after(&args, "-vf").unwrap();
        assert!(vf.starts_with("crop=2:2:0:0,scale=1610:1610,drawbox"), "{vf}");
        lens.cx = -803.0;
        lens.cy = 1065.0;
        j.lens = Some(lens);
        let args = build_args(&j, "libx264", true, 1921, 1081, 30.0, None);
        let vf = value_after(&args, "-vf").unwrap();
        assert!(vf.starts_with("crop=2:820:0:260,pad=1610:1610:1608:0:black,format=yuva420p"), "{vf}");
    }

    #[test]
    fn each_lens_type_and_view_has_its_v360_name() {
        let mut j = job(QualityPreset::Balanced);
        for (projection, name) in [
            (LensProjection::Equisolid, "input=equisolid:"),
            (LensProjection::Stereographic, "input=sg:"),
            (LensProjection::Orthographic, "input=og:"),
        ] {
            let mut lens = sky_lens();
            lens.projection = projection;
            j.lens = Some(lens);
            let args = build_args(&j, "libx264", true, 3840, 2160, 30.0, None);
            assert!(value_after(&args, "-vf").unwrap().contains(name));
        }
        for (to, name) in [
            (DistortTo::Panorama, "output=cylindrical:"),
            (DistortTo::Equirect, "output=e:"),
            (DistortTo::Fisheye, "output=fisheye:"),
            (DistortTo::Planet, "output=sg:"),
        ] {
            let mut lens = sky_lens();
            lens.to = to;
            j.lens = Some(lens);
            let args = build_args(&j, "libx264", true, 3840, 2160, 30.0, None);
            assert!(value_after(&args, "-vf").unwrap().contains(name));
        }
    }

    #[test]
    fn a_normal_source_gets_a_black_edge_and_the_field_that_covers_it() {
        let mut j = job(QualityPreset::Balanced);
        let mut lens = sky_lens();
        lens.from = DistortFrom::Normal;
        lens.in_h_fov = 90.0;
        lens.in_v_fov = 90.0;
        lens.to = DistortTo::Fisheye;
        j.lens = Some(lens);
        let args = build_args(&j, "libx264", true, 1000, 1000, 30.0, None);
        let vf = value_after(&args, "-vf").unwrap();
        // tan(45) * 1004 / 1000 is 1.004: 2 atan of that is 90.229 degrees.
        assert!(vf.starts_with("pad=iw+4:ih+4:2:2:black,v360=input=flat:ih_fov=90.229:iv_fov=90.229:output=fisheye:"), "{vf}");
        assert!(!vf.contains("geq"), "{vf}");
    }

    #[test]
    fn a_360_source_goes_straight_in_and_a_rise_renders_taller_then_cuts() {
        let mut j = job(QualityPreset::Balanced);
        let mut lens = sky_lens();
        lens.from = DistortFrom::Equirect;
        lens.render_height = 1700;
        lens.crop_y = 0;
        j.lens = Some(lens);
        let args = build_args(&j, "libx264", true, 3840, 1920, 30.0, None);
        let vf = value_after(&args, "-vf").unwrap();
        assert!(vf.starts_with("v360=input=e:output=flat:"), "{vf}");
        assert!(!vf.contains("v_offset"), "{vf}");
        assert!(vf.contains(&format!(":w={}:h=1700:interp=cubic,crop={}:{}:0:0,", lens.width, lens.width, lens.height)), "{vf}");
        // A crop past the rendered rows is held inside them.
        lens.crop_y = 9999;
        j.lens = Some(lens);
        let args = build_args(&j, "libx264", true, 3840, 1920, 30.0, None);
        let vf = value_after(&args, "-vf").unwrap();
        assert!(vf.contains(&format!("crop={}:{}:0:{},", lens.width, lens.height, 1700 - lens.height)), "{vf}");
        // No taller render, no cut.
        lens.render_height = 0;
        j.lens = Some(lens);
        let args = build_args(&j, "libx264", true, 3840, 1920, 30.0, None);
        let vf = value_after(&args, "-vf").unwrap();
        assert!(!vf.contains("crop="), "{vf}");
    }

    #[test]
    fn a_gif_takes_the_distortion_too() {
        let mut j = job(QualityPreset::Balanced);
        j.format = ExportFormat::Gif;
        j.output = "out.gif".to_string();
        j.lens = Some(sky_lens());
        let args = build_args(&j, "libx264", true, 3840, 2160, 30.0, None);
        let graph = value_after(&args, "-filter_complex").unwrap();
        assert!(graph.starts_with("crop=1610:1610:1114:260,format=yuva420p[lenssq]"), "{graph}");
    }

    #[test]
    fn a_lens_job_reads_from_the_ui_names() {
        let job: ExportJob = serde_json::from_value(serde_json::json!({
            "input": "in.mp4", "output": "out.mp4", "inPoint": 0.0, "outPoint": 1.0,
            "speed": 1.0, "crop": null, "mute": false, "reverse": false, "normalize": false,
            "volume": 1.0, "format": "mp4", "quality": "balanced", "targetMb": null,
            "lossless": false, "outputHeight": null, "videoKbps": null,
            "lens": { "from": "normal", "cx": 1.0, "cy": 2.0, "r": 3.0, "lensFov": 180.0,
                      "projection": "equisolid", "inHFov": 80.0, "inVFov": 50.0, "to": "planet",
                      "yaw": 1.0, "pitch": 2.0, "roll": 3.0, "hFov": 70.0, "vFov": 40.0,
                      "width": 640, "height": 360 }
        }))
        .unwrap();
        let lens = job.lens.unwrap();
        assert_eq!(lens.from, DistortFrom::Normal);
        assert_eq!(lens.to, DistortTo::Planet);
        assert_eq!(lens.projection, LensProjection::Equisolid);
        assert_eq!((lens.width, lens.height), (640, 360));
    }

    // -- crop ---------------------------------------------------------------

    #[test]
    fn crop_rounds_every_value_down_to_even() {
        let mut j = job(QualityPreset::Balanced);
        j.crop = Some(Rect {
            x: 101,
            y: 51,
            w: 641,
            h: 361,
        });
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        assert_eq!(value_after(&args, "-vf"), Some("crop=640:360:100:50"));
    }

    #[test]
    fn crop_is_clamped_inside_the_frame() {
        let mut j = job(QualityPreset::Balanced);
        // A drag that ran off the right and bottom edges. The width and height are deliberately
        // smaller than the frame, so an implementation carrying the original w/h across the clamp
        // cannot pass by landing on the frame size anyway.
        j.crop = Some(Rect {
            x: 1800,
            y: 1000,
            w: 400,
            h: 400,
        });
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        assert_eq!(value_after(&args, "-vf"), Some("crop=120:80:1800:1000"));
    }

    #[test]
    fn a_negative_crop_origin_keeps_the_region_the_user_dragged() {
        let mut j = job(QualityPreset::Balanced);
        // The pointer left the window mid-drag. The visible selection is 0..370 across and 0..390
        // down, so taking the width from the rect instead of its right edge would emit 400x400 and
        // shift the whole region.
        j.crop = Some(Rect {
            x: -30,
            y: -10,
            w: 400,
            h: 400,
        });
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        assert_eq!(value_after(&args, "-vf"), Some("crop=370:390:0:0"));

        // Overhanging both ends at once still yields the whole frame.
        j.crop = Some(Rect {
            x: -30,
            y: -10,
            w: 4000,
            h: 4000,
        });
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        assert_eq!(value_after(&args, "-vf"), Some("crop=1920:1080:0:0"));
    }

    #[test]
    fn a_degenerate_crop_is_dropped_rather_than_failing_the_export() {
        let mut j = job(QualityPreset::Balanced);
        j.crop = Some(Rect {
            x: 0,
            y: 0,
            w: 1,
            h: 1,
        });
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        assert!(!has(&args, "-vf"));

        j.crop = Some(Rect {
            x: 1920,
            y: 1080,
            w: 100,
            h: 100,
        });
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        assert!(!has(&args, "-vf"));
    }

    #[test]
    fn crop_comes_before_setpts_and_scale_in_the_chain() {
        let mut j = job(QualityPreset::Balanced);
        j.crop = Some(Rect {
            x: 10,
            y: 20,
            w: 1280,
            h: 720,
        });
        j.speed = 2.0;
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        assert_eq!(
            value_after(&args, "-vf"),
            Some("crop=1280:720:10:20,setpts=PTS/2.0")
        );
    }

    // -- mute ---------------------------------------------------------------

    #[test]
    fn mute_drops_the_audio_map_and_adds_an() {
        let mut j = job(QualityPreset::Balanced);
        j.mute = true;
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        assert!(has(&args, "-an"));
        assert!(has_pair(&args, "-map", "0:v:0"));
        assert!(!has_pair(&args, "-map", "0:a:0?"));
        assert!(!has(&args, "-c:a"));
        assert!(!has(&args, "-b:a"));
    }

    #[test]
    fn a_silent_source_gets_no_audio_flags_but_no_an_either() {
        let args = build_args(
            &job(QualityPreset::Balanced),
            "libx264",
            false,
            1920,
            1080,
            30.0,
            None,
        );
        assert!(!has_pair(&args, "-map", "0:a:0?"));
        assert!(!has(&args, "-c:a"));
        // The explicit video-only map already excludes audio, so -an would be
        // noise; asserting it stays out keeps the vector honest.
        assert!(!has(&args, "-an"));
    }

    // -- quality ------------------------------------------------------------

    #[test]
    fn libx264_uses_crf_and_the_veryfast_preset() {
        for (quality, crf, abr) in [
            (QualityPreset::High, "18", "160k"),
            (QualityPreset::Balanced, "23", "128k"),
            (QualityPreset::Small, "28", "96k"),
        ] {
            let args = build_args(&job(quality), "libx264", true, 1920, 1080, 30.0, None);
            assert!(has_pair(&args, "-c:v", "libx264"));
            assert!(has_pair(&args, "-preset", "veryfast"), "{:?}", quality);
            assert_eq!(value_after(&args, "-crf"), Some(crf), "{:?}", quality);
            assert_eq!(value_after(&args, "-b:a"), Some(abr), "{:?}", quality);
            assert!(has_pair(&args, "-c:a", "aac"));
            assert!(!has(&args, "-cq"));
            assert!(!has(&args, "-global_quality"));
        }
    }

    #[test]
    fn nvenc_uses_cq_with_an_explicit_zero_bitrate() {
        for (quality, cq) in [
            (QualityPreset::High, "19"),
            (QualityPreset::Balanced, "24"),
            (QualityPreset::Small, "29"),
        ] {
            let args = build_args(&job(quality), "h264_nvenc", true, 1920, 1080, 30.0, None);
            assert!(has_pair(&args, "-c:v", "h264_nvenc"));
            assert!(has_pair(&args, "-rc", "vbr"));
            assert_eq!(value_after(&args, "-cq"), Some(cq));
            // Without this the VBR controller ignores -cq and caps the stream.
            assert!(has_pair(&args, "-b:v", "0"));
            assert!(!has(&args, "-crf"));
            assert!(!has(&args, "-preset"));
        }
    }

    #[test]
    fn qsv_uses_global_quality() {
        for (quality, gq) in [
            (QualityPreset::High, "19"),
            (QualityPreset::Balanced, "24"),
            (QualityPreset::Small, "29"),
        ] {
            let args = build_args(&job(quality), "h264_qsv", true, 1920, 1080, 30.0, None);
            assert!(has_pair(&args, "-c:v", "h264_qsv"));
            assert_eq!(value_after(&args, "-global_quality"), Some(gq));
            assert!(!has(&args, "-crf"));
            assert!(!has(&args, "-cq"));
        }
    }

    #[test]
    fn amf_uses_cqp_quantisers() {
        for (quality, qp) in [
            (QualityPreset::High, "19"),
            (QualityPreset::Balanced, "24"),
            (QualityPreset::Small, "29"),
        ] {
            let args = build_args(&job(quality), "h264_amf", true, 1920, 1080, 30.0, None);
            assert!(has_pair(&args, "-c:v", "h264_amf"));
            assert!(has_pair(&args, "-rc", "cqp"));
            assert_eq!(value_after(&args, "-qp_i"), Some(qp));
            assert_eq!(value_after(&args, "-qp_p"), Some(qp));
            assert_eq!(value_after(&args, "-qp_b"), Some(qp));
            assert!(!has(&args, "-crf"));
            assert!(!has(&args, "-global_quality"));
        }
    }

    // -- webm ---------------------------------------------------------------

    #[test]
    fn webm_uses_vp9_and_opus_with_the_speed_flags() {
        for (quality, crf) in [
            (QualityPreset::High, "30"),
            (QualityPreset::Balanced, "34"),
            (QualityPreset::Small, "38"),
        ] {
            let mut j = job(quality);
            j.format = ExportFormat::Webm;
            j.output = "C:\\clips\\out.webm".to_string();
            // The encoder argument is the detected h264 hardware encoder; a
            // webm job must ignore it entirely.
            let args = build_args(&j, "h264_nvenc", true, 1920, 1080, 30.0, None);
            assert!(has_pair(&args, "-c:v", "libvpx-vp9"), "{:?}", quality);
            assert!(!has_pair(&args, "-c:v", "h264_nvenc"));
            assert!(has_pair(&args, "-b:v", "0"));
            assert_eq!(value_after(&args, "-crf"), Some(crf), "{:?}", quality);
            assert!(has_pair(&args, "-row-mt", "1"));
            assert!(has_pair(&args, "-cpu-used", "4"));
            assert!(has_pair(&args, "-c:a", "libopus"));
            assert_eq!(value_after(&args, "-b:a"), Some("128k"));
            assert!(has_pair(&args, "-pix_fmt", "yuv420p"));
            assert!(!has(&args, "-movflags"));
            assert!(!has(&args, "-preset"));
            assert!(!has(&args, "-cq"));
        }
    }

    #[test]
    fn webm_fit_computes_a_constrained_vp9_bitrate() {
        let mut j = fit_job(10.0);
        j.format = ExportFormat::Webm;
        j.output = "C:\\clips\\out.webm".to_string();
        j.in_point = 0.0;
        j.out_point = 20.0;
        j.mute = true;
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        // (10_000_000 * 8 * 0.93 - 0) / 20 / 1000 = 3720
        assert!(has_pair(&args, "-c:v", "libvpx-vp9"));
        assert_eq!(value_after(&args, "-b:v"), Some("3720k"));
        assert_eq!(value_after(&args, "-maxrate"), Some("3720k"));
        assert_eq!(value_after(&args, "-bufsize"), Some("7440k"));
        assert!(has_pair(&args, "-row-mt", "1"));
        assert!(!has(&args, "-crf"));

        // With audio, the 128k opus allowance comes off the video budget:
        // (10_000_000 * 8 * 0.93 - 128_000 * 20) / 20 / 1000 = 3592
        j.mute = false;
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        assert_eq!(value_after(&args, "-b:v"), Some("3592k"));
        assert!(has_pair(&args, "-c:a", "libopus"));
        assert_eq!(value_after(&args, "-b:a"), Some("128k"));
    }

    // -- gif ----------------------------------------------------------------

    #[test]
    fn gif_builds_the_palette_chain_for_each_quality() {
        for (quality, expected) in [
            (
                QualityPreset::High,
                "fps=20,scale='min(iw,640)':-2:flags=lanczos,split[a][b];[a]palettegen=stats_mode=diff[p];[b][p]paletteuse=dither=bayer:bayer_scale=5",
            ),
            (
                QualityPreset::Balanced,
                "fps=15,scale='min(iw,480)':-2:flags=lanczos,split[a][b];[a]palettegen=stats_mode=diff[p];[b][p]paletteuse=dither=bayer:bayer_scale=5",
            ),
            (
                QualityPreset::Small,
                "fps=10,scale='min(iw,360)':-2:flags=lanczos,split[a][b];[a]palettegen=stats_mode=diff[p];[b][p]paletteuse=dither=bayer:bayer_scale=5",
            ),
        ] {
            let mut j = job(quality);
            j.format = ExportFormat::Gif;
            j.output = "C:\\clips\\out.gif".to_string();
            let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
            assert_eq!(
                value_after(&args, "-filter_complex"),
                Some(expected),
                "{:?}",
                quality
            );
            assert!(has_pair(&args, "-loop", "0"), "{:?}", quality);
            // The graph output is the only mapped stream, so none of the
            // stream-selection or video-codec flags may appear.
            assert!(!has(&args, "-map"));
            assert!(!has(&args, "-an"));
            assert!(!has(&args, "-vf"));
            assert!(!has(&args, "-c:v"));
            assert!(!has(&args, "-c:a"));
            assert!(!has(&args, "-pix_fmt"));
            assert!(!has(&args, "-movflags"));
            assert_eq!(args.last().unwrap(), "C:\\clips\\out.gif");
        }
    }

    #[test]
    fn gif_prepends_crop_setpts_and_reverse_into_the_complex_chain() {
        let mut j = job(QualityPreset::Balanced);
        j.format = ExportFormat::Gif;
        j.output = "C:\\clips\\out.gif".to_string();
        j.crop = Some(Rect {
            x: 10,
            y: 20,
            w: 1280,
            h: 720,
        });
        j.speed = 2.0;
        j.reverse = true;
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        assert_eq!(
            value_after(&args, "-filter_complex"),
            Some(
                "crop=1280:720:10:20,setpts=PTS/2.0,reverse,fps=15,scale='min(iw,480)':-2:flags=lanczos,split[a][b];[a]palettegen=stats_mode=diff[p];[b][p]paletteuse=dither=bayer:bayer_scale=5"
            )
        );
    }

    // -- audio-only formats --------------------------------------------------

    #[test]
    fn audio_formats_pick_the_right_codec_and_bitrate_per_quality() {
        for (format, ext, codec, rates) in [
            (ExportFormat::Mp3, "mp3", "libmp3lame", ["256k", "192k", "128k"]),
            (ExportFormat::M4a, "m4a", "aac", ["256k", "160k", "96k"]),
            (ExportFormat::Opus, "opus", "libopus", ["192k", "128k", "96k"]),
        ] {
            for (quality, rate) in [
                (QualityPreset::High, rates[0]),
                (QualityPreset::Balanced, rates[1]),
                (QualityPreset::Small, rates[2]),
            ] {
                let mut j = job(quality);
                j.format = format;
                j.output = format!("C:\\clips\\out.{}", ext);
                let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
                assert!(has(&args, "-vn"), "{:?} {:?}", format, quality);
                assert!(has_pair(&args, "-map", "0:a:0"), "{:?}", format);
                assert!(has_pair(&args, "-c:a", codec), "{:?} {:?}", format, quality);
                assert_eq!(
                    value_after(&args, "-b:a"),
                    Some(rate),
                    "{:?} {:?}",
                    format,
                    quality
                );
                // Nothing video-shaped may leak into an audio export.
                assert!(!has(&args, "-c:v"), "{:?}", format);
                assert!(!has(&args, "-pix_fmt"), "{:?}", format);
                assert!(!has(&args, "-vf"), "{:?}", format);
            }
        }
    }

    #[test]
    fn wav_and_flac_ignore_the_quality_dial() {
        for (format, ext, codec) in [
            (ExportFormat::Wav, "wav", "pcm_s16le"),
            (ExportFormat::Flac, "flac", "flac"),
        ] {
            for quality in [QualityPreset::High, QualityPreset::Small] {
                let mut j = job(quality);
                j.format = format;
                j.output = format!("C:\\clips\\out.{}", ext);
                let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
                assert!(has_pair(&args, "-c:a", codec), "{:?}", format);
                assert!(!has(&args, "-b:a"), "{:?} {:?}", format, quality);
                assert!(!has(&args, "-q:a"), "{:?} {:?}", format, quality);
            }
        }
    }

    #[test]
    fn ogg_uses_the_vorbis_quality_scale() {
        for (quality, q) in [
            (QualityPreset::High, "7"),
            (QualityPreset::Balanced, "5"),
            (QualityPreset::Small, "3"),
        ] {
            let mut j = job(quality);
            j.format = ExportFormat::Ogg;
            j.output = "C:\\clips\\out.ogg".to_string();
            let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
            assert!(has_pair(&args, "-c:a", "libvorbis"));
            assert_eq!(value_after(&args, "-q:a"), Some(q), "{:?}", quality);
            assert!(!has(&args, "-b:a"), "{:?}", quality);
        }
    }

    #[test]
    fn audio_exports_apply_speed_volume_and_reverse() {
        let mut j = job(QualityPreset::Balanced);
        j.format = ExportFormat::Mp3;
        j.output = "C:\\clips\\out.mp3".to_string();
        j.speed = 2.0;
        j.volume = 0.5;
        j.reverse = true;
        // Crop is irrelevant on this path - the video it would apply to is
        // dropped by -vn - and must not sneak in as a -vf.
        j.crop = Some(Rect {
            x: 0,
            y: 0,
            w: 640,
            h: 360,
        });
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        assert_eq!(
            value_after(&args, "-af"),
            Some("atempo=2.0,volume=0.5,areverse")
        );
        assert!(!has(&args, "-vf"));
    }

    #[test]
    fn audio_fit_gives_the_whole_budget_to_the_bitrate() {
        let mut j = fit_job(2.0);
        j.format = ExportFormat::Mp3;
        j.output = "C:\\clips\\out.mp3".to_string();
        j.in_point = 0.0;
        j.out_point = 60.0;
        // (2_000_000 * 8 * 0.93) / 60 / 1000 = 248 - no audio allowance to
        // subtract because the audio IS the budget.
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        assert!(has_pair(&args, "-c:a", "libmp3lame"));
        assert_eq!(value_after(&args, "-b:a"), Some("248k"));
        assert!(!has(&args, "-b:v"));
        assert!(!has(&args, "-maxrate"));

        // A pathological budget clamps to the 32k floor instead of asking lame
        // for a rate it refuses.
        let mut j = fit_job(0.5);
        j.format = ExportFormat::Mp3;
        j.output = "C:\\clips\\out.mp3".to_string();
        j.in_point = 0.0;
        j.out_point = 200.0;
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        assert_eq!(value_after(&args, "-b:a"), Some("32k"));
    }

    #[test]
    fn ogg_fit_switches_from_quality_scale_to_bitrate() {
        let mut j = fit_job(2.0);
        j.format = ExportFormat::Ogg;
        j.output = "C:\\clips\\out.ogg".to_string();
        j.in_point = 0.0;
        j.out_point = 60.0;
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        assert!(has_pair(&args, "-c:a", "libvorbis"));
        assert_eq!(value_after(&args, "-b:a"), Some("248k"));
        assert!(!has(&args, "-q:a"));
    }

    // -- size targets -------------------------------------------------------

    #[test]
    fn fit_bitrate_arithmetic_muted() {
        let mut j = fit_job(10.0);
        j.in_point = 0.0;
        j.out_point = 30.0;
        j.mute = true;
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);

        // (10_000_000 * 8 * 0.93 - 0) / 30 / 1000 = 2480
        assert_eq!(value_after(&args, "-b:v"), Some("2480k"));
        assert_eq!(value_after(&args, "-maxrate"), Some("2480k"));
        assert_eq!(value_after(&args, "-bufsize"), Some("4960k"));
        assert!(!has(&args, "-crf"));
    }

    #[test]
    fn fit_bitrate_arithmetic_subtracts_the_audio_allowance() {
        let mut j = fit_job(10.0);
        j.in_point = 0.0;
        j.out_point = 20.0;
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);

        // (10_000_000 * 8 * 0.93 - 128_000 * 20) / 20 / 1000 = 3592
        assert_eq!(value_after(&args, "-b:v"), Some("3592k"));
        assert_eq!(value_after(&args, "-bufsize"), Some("7184k"));
        assert_eq!(value_after(&args, "-b:a"), Some("128k"));
    }

    #[test]
    fn fit_bitrate_arithmetic_accounts_for_speed() {
        let mut j = fit_job(25.0);
        j.in_point = 0.0;
        j.out_point = 120.0;
        j.speed = 2.0;
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);

        // Output is 60s long, not 120s:
        // (25_000_000 * 8 * 0.93 - 128_000 * 60) / 60 / 1000 = 2972
        assert_eq!(value_after(&args, "-b:v"), Some("2972k"));
        assert_eq!(value_after(&args, "-maxrate"), Some("2972k"));
    }

    #[test]
    fn a_fit_without_a_target_falls_back_to_constant_quality() {
        // export.rs validates target_mb whenever quality is Fit, so this pair should never arrive -
        // but a balanced CRF beats a panic or a 100 kbps slideshow.
        let mut j = job(QualityPreset::Fit);
        j.target_mb = None;
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        assert!(!has(&args, "-b:v"));
        assert_eq!(value_after(&args, "-crf"), Some("23"));
    }

    #[test]
    fn a_size_target_on_a_hardware_encoder_still_uses_bitrate_not_cq() {
        let mut j = fit_job(10.0);
        j.in_point = 0.0;
        j.out_point = 20.0;
        let args = build_args(&j, "h264_nvenc", true, 1920, 1080, 30.0, None);
        assert_eq!(value_after(&args, "-b:v"), Some("3592k"));
        assert!(!has(&args, "-cq"));
        assert!(!has(&args, "-preset"));
    }

    // -- auto-downscale -----------------------------------------------------

    #[test]
    fn auto_downscale_does_not_fire_when_the_budget_is_comfortable() {
        let mut j = fit_job(10.0);
        j.in_point = 0.0;
        j.out_point = 10.0;
        j.mute = true;
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        // 7440 kbps over 1920x1080x30 is 0.12 bpp, well clear of the floor.
        assert_eq!(value_after(&args, "-b:v"), Some("7440k"));
        assert!(!has(&args, "-vf"));
    }

    #[test]
    fn auto_downscale_steps_to_720p() {
        let mut j = fit_job(10.0);
        j.in_point = 0.0;
        j.out_point = 60.0;
        j.mute = true;
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        // 1240 kbps is 0.020 bpp at 1080p and 0.045 bpp at 720p.
        assert_eq!(value_after(&args, "-b:v"), Some("1240k"));
        assert_eq!(value_after(&args, "-vf"), Some("scale=1280:-2"));
    }

    #[test]
    fn auto_downscale_keeps_stepping_when_720p_is_still_too_thin() {
        let mut j = fit_job(10.0);
        j.in_point = 0.0;
        j.out_point = 120.0;
        j.mute = true;
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        // 620 kbps is 0.022 bpp at 720p and 0.050 bpp at 854x480.
        assert_eq!(value_after(&args, "-b:v"), Some("620k"));
        assert_eq!(value_after(&args, "-vf"), Some("scale=854:-2"));
    }

    #[test]
    fn auto_downscale_stops_at_the_bottom_rung() {
        let mut j = fit_job(10.0);
        j.in_point = 0.0;
        j.out_point = 900.0;
        j.mute = true;
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        assert_eq!(value_after(&args, "-vf"), Some("scale=640:-2"));
    }

    #[test]
    fn auto_downscale_never_upscales_a_small_source() {
        let mut j = fit_job(10.0);
        j.in_point = 0.0;
        j.out_point = 900.0;
        j.mute = true;
        let args = build_args(&j, "libx264", true, 640, 360, 30.0, None);
        assert!(!has(&args, "-vf"));
    }

    #[test]
    fn auto_downscale_measures_the_cropped_size_not_the_source_size() {
        let mut j = fit_job(10.0);
        j.in_point = 0.0;
        j.out_point = 60.0;
        j.mute = true;
        // Cropping 1080p down to 720p already fixes the bits-per-pixel, so no
        // scale filter should be appended even though the source is 1080p.
        j.crop = Some(Rect {
            x: 0,
            y: 0,
            w: 1280,
            h: 720,
        });
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        assert_eq!(value_after(&args, "-vf"), Some("crop=1280:720:0:0"));
    }

    #[test]
    fn auto_downscale_is_only_a_size_target_behaviour() {
        let mut j = job(QualityPreset::Small);
        j.in_point = 0.0;
        j.out_point = 900.0;
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        assert!(!has(&args, "-vf"));
        assert!(!has(&args, "-b:v"));
    }

    // -- always-on flags ----------------------------------------------------

    #[test]
    fn every_reencode_carries_the_compatibility_and_progress_flags() {
        let mut j = job(QualityPreset::High);
        j.speed = 1.5;
        j.crop = Some(Rect {
            x: 4,
            y: 4,
            w: 800,
            h: 600,
        });
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);

        assert_eq!(args[0], "-y");
        assert!(has_pair(&args, "-pix_fmt", "yuv420p"));
        assert!(has_pair(&args, "-movflags", "+faststart"));
        assert!(has_pair(&args, "-progress", "pipe:1"));
        assert!(has(&args, "-nostats"));
        assert_eq!(args.last().unwrap(), "C:\\clips\\my video_clip.mp4");
    }

    #[test]
    fn a_non_mp4_output_does_not_get_movflags() {
        // The mov/mp4 muxer owns -movflags, so passing it to the Matroska or
        // WebM muxer aborts the run outright.
        for (name, format) in [
            ("out.mkv", ExportFormat::Mkv),
            ("out.webm", ExportFormat::Webm),
            ("out", ExportFormat::Mkv),
        ] {
            let mut j = job(QualityPreset::Balanced);
            j.format = format;
            j.output = format!("C:\\clips\\{}", name);
            let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
            assert!(!has(&args, "-movflags"), "{}", name);
            assert!(has_pair(&args, "-pix_fmt", "yuv420p"), "{}", name);

            j.lossless = true;
            let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
            assert!(!has(&args, "-movflags"), "lossless {}", name);
            assert_eq!(args.last().unwrap(), &format!("C:\\clips\\{}", name));
        }

        // The rest of the mp4 family keeps it, in both modes.
        for name in ["out.MP4", "out.m4v", "out.mov"] {
            let mut j = job(QualityPreset::Balanced);
            j.output = format!("C:\\clips\\{}", name);
            let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
            assert!(has_pair(&args, "-movflags", "+faststart"), "{}", name);

            j.lossless = true;
            let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
            assert!(
                has_pair(&args, "-movflags", "+faststart"),
                "lossless {}",
                name
            );
        }
    }

    #[test]
    fn faststart_covers_m4a_but_no_other_audio_container() {
        // .m4a is the mov/mp4 muxer wearing another extension, so it wants +faststart; every other
        // audio container's muxer would abort on the unknown option.
        let mut j = job(QualityPreset::Balanced);
        j.format = ExportFormat::M4a;
        j.output = "C:\\clips\\out.m4a".to_string();
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        assert!(has_pair(&args, "-movflags", "+faststart"));

        for (format, ext) in [
            (ExportFormat::Mp3, "mp3"),
            (ExportFormat::Wav, "wav"),
            (ExportFormat::Flac, "flac"),
            (ExportFormat::Ogg, "ogg"),
            (ExportFormat::Opus, "opus"),
        ] {
            let mut j = job(QualityPreset::Balanced);
            j.format = format;
            j.output = format!("C:\\clips\\out.{}", ext);
            let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
            assert!(!has(&args, "-movflags"), "{:?}", format);
        }
    }

    #[test]
    fn the_full_combination_produces_the_exact_expected_vector() {
        let mut j = job(QualityPreset::Balanced);
        j.in_point = 2.0;
        j.out_point = 12.0;
        j.speed = 2.0;
        j.crop = Some(Rect {
            x: 11,
            y: 21,
            w: 1281,
            h: 721,
        });
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);

        assert_eq!(
            args,
            vec![
                "-y",
                "-progress",
                "pipe:1",
                "-nostats",
                "-ss",
                "2.000",
                "-t",
                "10.000",
                "-i",
                "C:\\clips\\my video.mp4",
                "-map",
                "0:v:0",
                "-map",
                "0:a:0?",
                "-vf",
                "crop=1280:720:10:20,setpts=PTS/2.0",
                "-af",
                "atempo=2.0",
                "-c:v",
                "libx264",
                "-preset",
                "veryfast",
                "-crf",
                "23",
                "-c:a",
                "aac",
                "-b:a",
                "128k",
                "-pix_fmt",
                "yuv420p",
                "-movflags",
                "+faststart",
                "C:\\clips\\my video_clip.mp4",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<String>>()
        );
    }

    // -- explicit output size ------------------------------------------------

    #[test]
    fn an_explicit_height_scales_the_short_edge_of_a_landscape_frame() {
        let mut j = job(QualityPreset::Balanced);
        j.output_height = Some(720);
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        // "720p" names the height here, and -2 works out the width.
        assert_eq!(value_after(&args, "-vf"), Some("scale=-2:720"));
    }

    #[test]
    fn an_explicit_height_scales_the_width_of_a_portrait_frame() {
        let mut j = job(QualityPreset::Balanced);
        j.output_height = Some(720);
        let args = build_args(&j, "libx264", true, 1080, 1920, 30.0, None);
        // A phone clip's short edge is its width, so the same "720p" request
        // has to land on the other axis or the frame comes out 405 wide.
        assert_eq!(value_after(&args, "-vf"), Some("scale=720:-2"));
    }

    #[test]
    fn an_explicit_height_never_upscales() {
        for (source_w, source_h) in [(1280i64, 720i64), (720, 1280)] {
            for requested in [720, 1080, 2160] {
                let mut j = job(QualityPreset::Balanced);
                j.output_height = Some(requested);
                let args = build_args(&j, "libx264", true, source_w, source_h, 30.0, None);
                assert!(
                    !has(&args, "-vf"),
                    "{requested} on {source_w}x{source_h} emitted a scale filter"
                );
            }
        }
    }

    #[test]
    fn an_explicit_height_measures_the_crop_not_the_source() {
        let mut j = job(QualityPreset::Balanced);
        // A portrait region cut out of a landscape source: the crop decides
        // which axis is the short one, so this has to flip to a width scale.
        j.crop = Some(Rect {
            x: 0,
            y: 0,
            w: 608,
            h: 1080,
        });
        j.output_height = Some(480);
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        assert_eq!(
            value_after(&args, "-vf"),
            Some("crop=608:1080:0:0,scale=480:-2")
        );

        // And a crop that is already smaller than the request is left alone.
        j.output_height = Some(720);
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        assert_eq!(value_after(&args, "-vf"), Some("crop=608:1080:0:0"));
    }

    #[test]
    fn the_scale_sits_between_setpts_and_reverse() {
        let mut j = job(QualityPreset::Balanced);
        j.crop = Some(Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1080,
        });
        j.speed = 2.0;
        j.reverse = true;
        j.output_height = Some(480);
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        assert_eq!(
            value_after(&args, "-vf"),
            Some("crop=1920:1080:0:0,setpts=PTS/2.0,scale=-2:480,reverse")
        );
    }

    #[test]
    fn an_explicit_height_wins_over_the_fit_ladder() {
        let mut j = fit_job(10.0);
        j.in_point = 0.0;
        j.out_point = 900.0;
        j.mute = true;
        // Left alone this budget walks the ladder all the way to 640 wide.
        j.output_height = Some(1080);
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        assert!(!has(&args, "-vf"), "the ladder overrode the explicit height");

        j.output_height = Some(480);
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        assert_eq!(value_after(&args, "-vf"), Some("scale=-2:480"));
    }

    #[test]
    fn gif_and_audio_formats_ignore_the_explicit_size_and_rate() {
        let mut j = job(QualityPreset::Balanced);
        j.output_height = Some(360);
        j.video_kbps = Some(4000);

        j.format = ExportFormat::Gif;
        j.output = "C:\\clips\\out.gif".to_string();
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        // The gif chain owns its own width and frame rate caps.
        assert_eq!(
            value_after(&args, "-filter_complex"),
            Some("fps=15,scale='min(iw,480)':-2:flags=lanczos,split[a][b];[a]palettegen=stats_mode=diff[p];[b][p]paletteuse=dither=bayer:bayer_scale=5")
        );
        assert!(!has(&args, "-b:v"));

        j.format = ExportFormat::Mp3;
        j.output = "C:\\clips\\out.mp3".to_string();
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        assert!(!has(&args, "-vf"));
        assert!(!has(&args, "-b:v"));
        assert_eq!(value_after(&args, "-b:a"), Some("192k"));
    }

    // -- explicit bitrate ----------------------------------------------------

    #[test]
    fn an_explicit_bitrate_replaces_the_constant_quality_flags() {
        for encoder in ["libx264", "h264_nvenc", "h264_qsv", "h264_amf"] {
            let mut j = job(QualityPreset::High);
            j.video_kbps = Some(2500);
            let args = build_args(&j, encoder, true, 1920, 1080, 30.0, None);

            assert_eq!(value_after(&args, "-b:v"), Some("2500k"), "{encoder}");
            assert_eq!(value_after(&args, "-maxrate"), Some("2500k"), "{encoder}");
            assert_eq!(value_after(&args, "-bufsize"), Some("5000k"), "{encoder}");
            assert!(!has(&args, "-crf"), "{encoder}");
            assert!(!has(&args, "-cq"), "{encoder}");
            assert!(!has(&args, "-global_quality"), "{encoder}");
            assert!(!has(&args, "-qp_i"), "{encoder}");
            // The audio rate still comes from the quality preset.
            assert_eq!(value_after(&args, "-b:a"), Some("160k"), "{encoder}");
        }
    }

    #[test]
    fn an_explicit_bitrate_drives_vp9_too() {
        let mut j = job(QualityPreset::Balanced);
        j.format = ExportFormat::Webm;
        j.output = "C:\\clips\\out.webm".to_string();
        j.video_kbps = Some(1500);
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        assert!(has_pair(&args, "-c:v", "libvpx-vp9"));
        assert_eq!(value_after(&args, "-b:v"), Some("1500k"));
        assert_eq!(value_after(&args, "-bufsize"), Some("3000k"));
        // -b:v 0 is the constant-quality spelling; with a real rate it must go.
        assert!(!has_pair(&args, "-b:v", "0"));
        assert!(!has(&args, "-crf"));
        assert!(has_pair(&args, "-row-mt", "1"));
    }

    #[test]
    fn a_size_target_overrides_an_explicit_bitrate() {
        // export.rs refuses this pair, so this only pins what a job that
        // skipped validation does: the target owns the rate.
        let mut j = fit_job(10.0);
        j.in_point = 0.0;
        j.out_point = 30.0;
        j.mute = true;
        j.video_kbps = Some(9999);
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        assert_eq!(value_after(&args, "-b:v"), Some("2480k"));
    }

    // -- size estimation -----------------------------------------------------

    #[test]
    fn the_estimate_of_an_explicit_bitrate_is_arithmetic() {
        let mut j = job(QualityPreset::Balanced);
        j.video_kbps = Some(2000);
        j.mute = true;
        // 2000 kbps across the 10 s trim.
        assert_eq!(
            estimate_output_bytes(&j, 1920, 1080, 30.0, true),
            2_500_000
        );

        // Unmuted adds the preset's 128k aac.
        j.mute = false;
        assert_eq!(
            estimate_output_bytes(&j, 1920, 1080, 30.0, true),
            2_660_000
        );
        // A source with no audio track pays nothing for one.
        assert_eq!(
            estimate_output_bytes(&j, 1920, 1080, 30.0, false),
            2_500_000
        );
    }

    #[test]
    fn the_estimate_of_a_size_target_is_the_budget_it_aimed_at() {
        let mut j = fit_job(10.0);
        j.in_point = 0.0;
        j.out_point = 20.0;
        j.mute = true;
        // The 0.93 overhead margin is deliberate undershoot, so the estimate
        // has to report 9.3 MB rather than the 10 MB the user typed.
        assert_eq!(estimate_output_bytes(&j, 1920, 1080, 30.0, true), 9_300_000);

        // With audio the two streams still add back up to the same budget.
        j.mute = false;
        assert_eq!(estimate_output_bytes(&j, 1920, 1080, 30.0, true), 9_300_000);
    }

    #[test]
    fn the_constant_quality_estimate_uses_bits_per_pixel() {
        let j = job(QualityPreset::Balanced);
        // 0.065 * 1920 * 1080 * 30 fps * 10 s, plus 128k of aac, in bytes.
        assert_eq!(estimate_output_bytes(&j, 1920, 1080, 30.0, true), 5_214_400);

        let mut j = job(QualityPreset::Small);
        j.mute = true;
        assert_eq!(estimate_output_bytes(&j, 1920, 1080, 30.0, true), 2_721_600);
    }

    #[test]
    fn the_estimate_counts_frames_rather_than_seconds_through_a_speed_change() {
        let mut j = job(QualityPreset::Balanced);
        j.speed = 2.0;
        // Half the output length at twice the frame rate: the same frames, so
        // only the audio allowance halves.
        assert_eq!(estimate_output_bytes(&j, 1920, 1080, 30.0, true), 5_134_400);
    }

    #[test]
    fn the_estimate_measures_the_frame_after_crop_and_scale() {
        let mut j = job(QualityPreset::Balanced);
        j.output_height = Some(720);
        // 0.065 * 1280 * 720 * 30 * 10, plus the audio.
        assert_eq!(estimate_output_bytes(&j, 1920, 1080, 30.0, true), 2_406_400);

        // A request the never-upscale rule drops must not shrink the estimate.
        j.output_height = Some(2160);
        assert_eq!(estimate_output_bytes(&j, 1920, 1080, 30.0, true), 5_214_400);

        // Cropping counts even without a scale.
        j.output_height = None;
        j.crop = Some(Rect {
            x: 0,
            y: 0,
            w: 1280,
            h: 720,
        });
        assert_eq!(estimate_output_bytes(&j, 1920, 1080, 30.0, true), 2_406_400);
    }

    #[test]
    fn the_estimate_of_an_audio_export_is_its_bitrate() {
        let mut j = job(QualityPreset::Balanced);
        j.format = ExportFormat::Mp3;
        j.output = "C:\\clips\\out.mp3".to_string();
        assert_eq!(estimate_output_bytes(&j, 1920, 1080, 30.0, true), 240_000);
        // No audio track means no file worth predicting.
        assert_eq!(estimate_output_bytes(&j, 1920, 1080, 30.0, false), 0);

        let mut j = fit_job(2.0);
        j.format = ExportFormat::Mp3;
        j.in_point = 0.0;
        j.out_point = 60.0;
        // The 248k the fit arithmetic asks lame for, over 60 s.
        assert_eq!(estimate_output_bytes(&j, 1920, 1080, 30.0, true), 1_860_000);
    }

    #[test]
    fn the_estimate_of_a_gif_counts_quantised_frames() {
        let mut j = job(QualityPreset::Balanced);
        j.format = ExportFormat::Gif;
        j.output = "C:\\clips\\out.gif".to_string();
        // 480x270 at the balanced 15 fps cap for 10 s.
        assert_eq!(estimate_output_bytes(&j, 1920, 1080, 30.0, true), 6_804_000);
    }

    #[test]
    fn an_empty_or_unmeasurable_job_estimates_nothing() {
        let mut j = job(QualityPreset::Balanced);
        j.out_point = j.in_point;
        assert_eq!(estimate_output_bytes(&j, 1920, 1080, 30.0, true), 0);

        let j = job(QualityPreset::Balanced);
        assert_eq!(estimate_output_bytes(&j, 0, 0, 30.0, true), 0);
    }

    #[test]
    fn a_lossless_trim_is_estimated_from_the_source_frame() {
        let mut j = job(QualityPreset::Balanced);
        j.lossless = true;
        // A stream copy ignores crop, so the crop must not shrink the answer.
        j.crop = Some(Rect {
            x: 0,
            y: 0,
            w: 640,
            h: 360,
        });
        // 0.10 * 1920 * 1080 * 30 * 10, plus 128k of audio, in bytes.
        assert_eq!(estimate_output_bytes(&j, 1920, 1080, 30.0, true), 7_936_000);
    }

    /// The estimate against a real encode, which is the only thing that can tell a wrong constant
    /// from a plausible one. #[ignore]: `cargo test -- --ignored estimate_lands`.
    #[test]
    #[ignore]
    fn the_estimate_lands_within_a_factor_of_two_of_a_real_export() {
        let ffmpeg_missing = std::process::Command::new("ffmpeg")
            .arg("-version")
            .output()
            .map(|out| !out.status.success())
            .unwrap_or(true);
        if ffmpeg_missing {
            return;
        }

        let dir = std::env::temp_dir().join("flipperclipper-test-clips");
        std::fs::create_dir_all(&dir).expect("could not create the fixture directory");
        let src = dir.join("estimate-source.mp4");
        if !src.exists() {
            let status = std::process::Command::new("ffmpeg")
                .args([
                    "-hide_banner", "-loglevel", "error", "-y",
                    "-f", "lavfi", "-i", "testsrc2=size=1920x1080:rate=30:duration=10",
                    "-f", "lavfi", "-i", "sine=frequency=440:duration=10",
                    "-c:v", "libx264", "-preset", "veryfast", "-pix_fmt", "yuv420p",
                    "-c:a", "aac", "-b:a", "128k", "-shortest",
                ])
                .arg(&src)
                .status()
                .expect("could not run ffmpeg");
            assert!(status.success(), "could not build the fixture");
        }

        let check = |name: &str, tune: &dyn Fn(&mut ExportJob)| {
            let mut j = job(QualityPreset::Balanced);
            j.input = src.to_string_lossy().into_owned();
            j.output = dir.join(name).to_string_lossy().into_owned();
            j.in_point = 0.0;
            j.out_point = 5.0;
            tune(&mut j);

            let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
            let out = std::process::Command::new("ffmpeg")
                .args(&args)
                .output()
                .expect("could not run ffmpeg");
            assert!(
                out.status.success(),
                "ffmpeg refused the arguments: {}",
                String::from_utf8_lossy(&out.stderr)
            );

            let actual = std::fs::metadata(&j.output).expect("no output file").len() as f64;
            let estimate = estimate_output_bytes(&j, 1920, 1080, 30.0, true) as f64;
            let ratio = estimate / actual;
            assert!(
                (0.5..=2.0).contains(&ratio),
                "{name}: estimated {estimate} bytes against an actual {actual}"
            );
        };

        check("estimate-balanced.mp4", &|_| {});
        check("estimate-bitrate.mp4", &|j| j.video_kbps = Some(2000));
    }

    // -- parse_probe --------------------------------------------------------

    const LANDSCAPE_JSON: &str = r#"{
      "streams": [
        {
          "index": 0, "codec_name": "h264", "codec_type": "video",
          "width": 1920, "height": 1080,
          "r_frame_rate": "30000/1001", "avg_frame_rate": "30000/1001",
          "duration": "20.020000",
          "disposition": { "default": 1, "attached_pic": 0 }
        },
        {
          "index": 1, "codec_name": "aac", "codec_type": "audio",
          "sample_rate": "48000", "channels": 2, "duration": "20.011000",
          "disposition": { "default": 1, "attached_pic": 0 }
        }
      ],
      "format": {
        "filename": "C:\\clips\\a.mp4", "nb_streams": 2,
        "format_name": "mov,mp4,m4a,3gp,3g2,mj2",
        "duration": "20.021000", "size": "5242880", "bit_rate": "2094000"
      }
    }"#;

    #[test]
    fn parse_probe_reads_a_plain_landscape_clip() {
        let info = parse_probe(LANDSCAPE_JSON, "C:\\clips\\a.mp4", 5_242_880).unwrap();
        assert_eq!(info.path, "C:\\clips\\a.mp4");
        assert_eq!(info.width, 1920);
        assert_eq!(info.height, 1080);
        assert_eq!(info.rotation, 0);
        assert!((info.duration - 20.021).abs() < 1e-6);
        assert!((info.fps - 29.970_029_97).abs() < 1e-6);
        assert!(info.has_audio);
        assert_eq!(info.video_codec, "h264");
        assert_eq!(info.audio_codec.as_deref(), Some("aac"));
        assert_eq!(info.size_bytes, 5_242_880);
    }

    #[test]
    fn parse_probe_swaps_the_dimensions_of_a_rotated_portrait_clip() {
        let json = r#"{
          "streams": [
            {
              "index": 0, "codec_name": "hevc", "codec_type": "video",
              "width": 1920, "height": 1080, "r_frame_rate": "30/1",
              "side_data_list": [
                { "side_data_type": "Display Matrix",
                  "displaymatrix": "00000000: 0 65536 0", "rotation": -90 }
              ],
              "tags": { "rotate": "90" }
            },
            { "index": 1, "codec_name": "aac", "codec_type": "audio" }
          ],
          "format": { "duration": "12.500000" }
        }"#;
        let info = parse_probe(json, "C:\\clips\\phone.mov", 1_000).unwrap();
        // Stored 1920x1080, displayed 1080x1920. The crop overlay measures the
        // displayed frame, so this is the pair everything downstream uses.
        assert_eq!(info.width, 1080);
        assert_eq!(info.height, 1920);
        assert_eq!(info.rotation, 270);
        assert_eq!(info.video_codec, "hevc");
    }

    #[test]
    fn parse_probe_falls_back_to_the_legacy_rotate_tag() {
        let json = r#"{
          "streams": [
            { "codec_name": "h264", "codec_type": "video",
              "width": 1280, "height": 720, "r_frame_rate": "25/1",
              "tags": { "rotate": "270" } }
          ],
          "format": { "duration": "5.0" }
        }"#;
        let info = parse_probe(json, "x.mov", 0).unwrap();
        assert_eq!(info.rotation, 270);
        assert_eq!(info.width, 720);
        assert_eq!(info.height, 1280);
    }

    #[test]
    fn parse_probe_does_not_swap_at_180_degrees() {
        let json = r#"{
          "streams": [
            { "codec_name": "h264", "codec_type": "video",
              "width": 1280, "height": 720, "r_frame_rate": "25/1",
              "tags": { "rotate": "180" } }
          ],
          "format": { "duration": "5.0" }
        }"#;
        let info = parse_probe(json, "x.mov", 0).unwrap();
        assert_eq!(info.rotation, 180);
        assert_eq!(info.width, 1280);
        assert_eq!(info.height, 720);
    }

    #[test]
    fn parse_probe_reports_a_file_with_no_audio() {
        let json = r#"{
          "streams": [
            { "codec_name": "h264", "codec_type": "video",
              "width": 854, "height": 480, "r_frame_rate": "60/1" }
          ],
          "format": { "duration": "3.25" }
        }"#;
        let info = parse_probe(json, "silent.mp4", 42).unwrap();
        assert!(!info.has_audio);
        assert_eq!(info.audio_codec, None);
        assert!((info.fps - 60.0).abs() < 1e-9);
        assert!((info.duration - 3.25).abs() < 1e-9);
    }

    #[test]
    fn parse_probe_reports_six_recording_tracks_with_titles() {
        let audio = (0..6)
            .map(|index| {
                format!(
                    r#"{{"codec_type":"audio","codec_name":"aac","channels":2,"tags":{{"title":"Track {}"}}}}"#,
                    index + 1
                )
            })
            .collect::<Vec<_>>()
            .join(",");
        let json = format!(
            r#"{{"streams":[{{"codec_type":"video","codec_name":"h264","width":1280,"height":720,"r_frame_rate":"30/1"}},{audio}],"format":{{"duration":"2"}}}}"#
        );
        let info = parse_probe(&json, "six.mkv", 10).unwrap();
        assert_eq!(info.audio_tracks.len(), 6);
        assert_eq!(info.audio_tracks[5].index, 5);
        assert_eq!(info.audio_tracks[5].title.as_deref(), Some("Track 6"));
        assert_eq!(info.audio_tracks[5].channels, 2);
    }

    #[test]
    fn selected_audio_tracks_are_aligned_gained_and_mixed_before_master_filters() {
        let mut j = job(QualityPreset::High);
        j.audio_tracks = vec![
            AudioTrackEdit { index: 0, volume: 0.5, mute: false },
            AudioTrackEdit { index: 1, volume: 1.0, mute: true },
            AudioTrackEdit { index: 5, volume: 2.0, mute: false },
        ];
        j.normalize = true;
        j.volume = 0.8;
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        let graph = value_after(&args, "-filter_complex").unwrap();
        assert!(graph.contains("[0:a:0]aresample=async=1:first_pts=0,aformat=channel_layouts=stereo,volume=0.5[track0]"));
        assert!(!graph.contains("[0:a:1]"));
        assert!(graph.contains("[0:a:5]aresample=async=1:first_pts=0,aformat=channel_layouts=stereo,volume=2.0[track1]"));
        assert!(graph.contains("amix=inputs=2:normalize=0[mixed]"));
        assert!(graph.contains("[mixed]aeval='val(ch)+0.00004*(random(ch)-0.5)':c=same:enable='lt(t,3.2)',loudnorm=I=-16:TP=-1.5:LRA=11:measured_thresh=-99,aresample=48000,volume=0.8[aout]"));
        assert_eq!(value_after(&args, "-map"), Some("0:v:0"));
        assert!(!has(&args, "-af"));
    }

    #[test]
    fn lossless_copy_maps_every_audio_track() {
        let mut j = job(QualityPreset::High);
        j.lossless = true;
        let args = build_args(&j, "libx264", true, 1920, 1080, 30.0, None);
        assert!(args.windows(2).any(|pair| pair == ["-map", "0:a?"]));
    }

    #[test]
    fn parse_probe_ignores_cover_art_when_looking_for_the_video_track() {
        let json = r#"{
          "streams": [
            { "codec_name": "mjpeg", "codec_type": "video",
              "width": 600, "height": 600, "r_frame_rate": "90000/1",
              "disposition": { "attached_pic": 1 } },
            { "codec_name": "h264", "codec_type": "video",
              "width": 1920, "height": 1080, "r_frame_rate": "24/1",
              "disposition": { "attached_pic": 0 } }
          ],
          "format": { "duration": "8.0" }
        }"#;
        let info = parse_probe(json, "art.mp4", 0).unwrap();
        assert_eq!(info.width, 1920);
        assert_eq!(info.video_codec, "h264");
    }

    #[test]
    fn parse_probe_reads_a_variable_frame_rate_from_avg_not_the_timebase() {
        // ffprobe 9.0 output for real variable-rate test files.
        let probe = |rates: &str, path: &str| {
            let json = format!(
                r#"{{"streams":[{{"codec_name":"vp9","codec_type":"video","width":640,"height":360,{rates}}}],"format":{{"duration":"12.941"}}}}"#
            );
            parse_probe(&json, path, 0).unwrap().fps
        };
        let mp4 = probe(r#""r_frame_rate":"2000/1","avg_frame_rate":"40000/2157""#, "vfr.mp4");
        assert!((mp4 - 40000.0 / 2157.0).abs() < 1e-9, "{mp4}");
        let webm = probe(r#""r_frame_rate":"1000/1","avg_frame_rate":"0/0""#, "vfr.webm");
        assert!((webm - 30.0).abs() < 1e-9, "{webm}");
    }

    #[test]
    fn parse_probe_defaults_a_broken_frame_rate_to_thirty() {
        let json = r#"{
          "streams": [
            { "codec_name": "h264", "codec_type": "video",
              "width": 640, "height": 360,
              "r_frame_rate": "0/0", "avg_frame_rate": "0/0" }
          ],
          "format": { "duration": "1.0" }
        }"#;
        let info = parse_probe(json, "vfr.mkv", 0).unwrap();
        assert!((info.fps - 30.0).abs() < 1e-9);
    }

    #[test]
    fn parse_probe_falls_back_to_the_stream_duration() {
        let json = r#"{
          "streams": [
            { "codec_name": "h264", "codec_type": "video",
              "width": 640, "height": 360, "r_frame_rate": "30/1",
              "duration": "7.5" }
          ],
          "format": { "size": "1000" }
        }"#;
        let info = parse_probe(json, "nodur.mkv", 0).unwrap();
        assert!((info.duration - 7.5).abs() < 1e-9);
    }

    #[test]
    fn parse_probe_falls_back_when_the_container_advertises_a_zero_duration() {
        // Remuxed MKV/TS files and several screen recorders write a literal zero at the format level
        // rather than omitting the key, so a fallback that only triggers on a missing key never runs
        // on the files that need it most.
        let json = r#"{
          "streams": [
            { "codec_name": "h264", "codec_type": "video",
              "width": 1920, "height": 1080, "r_frame_rate": "30/1",
              "duration": "63.400000" }
          ],
          "format": { "duration": "0.000000", "size": "1000" }
        }"#;
        let info = parse_probe(json, "remux.mkv", 0).unwrap();
        assert!((info.duration - 63.4).abs() < 1e-9);
    }

    #[test]
    fn parse_probe_rejects_files_it_cannot_edit() {
        assert!(parse_probe("not json", "x", 0).is_err());
        assert!(parse_probe(r#"{"format":{}}"#, "x", 0).is_err());
        let audio_only = r#"{
          "streams": [ { "codec_name": "mp3", "codec_type": "audio" } ],
          "format": { "duration": "60.0" }
        }"#;
        assert!(parse_probe(audio_only, "song.mp3", 0).is_err());
    }

    // -- tool resolution ----------------------------------------------------

    #[test]
    fn the_app_own_copy_is_the_first_directory_tried() {
        // Ahead of PATH on purpose: it is the one binary this app verified itself.
        let Some(managed) = managed_dir() else {
            return;
        };
        assert_eq!(candidate_dirs().next(), Some(managed));
    }

    #[test]
    fn the_managed_dir_sits_under_the_app_identifier() {
        if std::env::var_os("LOCALAPPDATA").is_none() {
            return;
        }
        let dir = managed_dir().expect("a managed dir where LOCALAPPDATA exists");
        assert!(
            dir.ends_with(PathBuf::from(APP_IDENTIFIER).join("ffmpeg")),
            "{dir:?}"
        );
    }

    #[test]
    fn a_path_string_splits_on_semicolons() {
        let dirs = split_path_list(
            "C:\\Windows;;  C:\\Program Files\\ffmpeg\\bin  ;\"C:\\quoted dir\";",
        );
        assert_eq!(
            dirs,
            vec![
                PathBuf::from("C:\\Windows"),
                PathBuf::from("C:\\Program Files\\ffmpeg\\bin"),
                PathBuf::from("C:\\quoted dir"),
            ]
        );
        assert!(split_path_list("").is_empty());
        assert!(split_path_list(" ; ; ").is_empty());
    }

    #[test]
    fn env_expansion_substitutes_known_names_and_keeps_the_rest_literal() {
        let lookup = |name: &str| match name {
            "LOCALAPPDATA" => Some("C:\\Users\\Kiera\\AppData\\Local".to_string()),
            "SystemRoot" => Some("C:\\Windows".to_string()),
            _ => None,
        };
        assert_eq!(
            expand_env_vars("%LOCALAPPDATA%\\Microsoft\\WinGet\\Links", lookup),
            "C:\\Users\\Kiera\\AppData\\Local\\Microsoft\\WinGet\\Links"
        );
        assert_eq!(
            expand_env_vars("%SystemRoot%\\system32;%NOPE%\\bin", lookup),
            "C:\\Windows\\system32;%NOPE%\\bin"
        );
        // An unpaired % is data, not the start of a reference.
        assert_eq!(expand_env_vars("C:\\100% done", lookup), "C:\\100% done");
        assert_eq!(expand_env_vars("plain", lookup), "plain");
    }

    #[test]
    fn candidate_directories_dedupe_without_losing_priority_order() {
        let dirs: Vec<PathBuf> = dedupe_dirs(
            vec![
                PathBuf::from("C:\\Windows"),
                PathBuf::from("C:\\ffmpeg\\bin"),
                // Same folder, three spellings Windows treats as one.
                PathBuf::from("c:\\windows"),
                PathBuf::from("C:\\Windows\\"),
                PathBuf::from("C:\\choco\\bin"),
            ]
            .into_iter(),
        )
        .collect();
        assert_eq!(
            dirs,
            vec![
                PathBuf::from("C:\\Windows"),
                PathBuf::from("C:\\ffmpeg\\bin"),
                PathBuf::from("C:\\choco\\bin"),
            ]
        );
    }

    /// The bug this whole resolver exists for: the app the installer launched inherited an
    /// environment that could not find ffmpeg, and a restart fixed it. Strip PATH to where the
    /// inherited tier cannot answer and assert the later tiers still do. #[ignore] because it
    /// mutates process-wide environment: `cargo test -- --ignored --test-threads=1`.
    #[test]
    #[ignore]
    fn ffmpeg_is_found_with_the_inherited_path_stripped() {
        let real_path = std::env::var_os("PATH");

        forget_resolved_tools();
        assert!(
            resolve_tool("ffmpeg").is_some(),
            "ffmpeg is not installed on this machine, so this test proves nothing"
        );

        // Only System32 - enough for PowerShell to exist, not enough to find
        // ffmpeg, which is what a stale inherited environment looks like.
        let system32 = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_string());
        std::env::set_var("PATH", format!("{system32}\\System32"));
        forget_resolved_tools();

        let found = resolve_tool("ffmpeg");

        match real_path {
            Some(path) => std::env::set_var("PATH", path),
            None => std::env::remove_var("PATH"),
        }
        forget_resolved_tools();

        let found = found.expect("no tier after the inherited PATH could find ffmpeg");
        assert!(
            found.is_absolute(),
            "resolution must yield an absolute path, got {found:?}"
        );
        assert!(
            run_version(&found).is_some(),
            "the winner must actually run: a zero-byte WinGet alias must never be accepted"
        );
    }

    // --- A timeline of clips ---

    #[test]
    fn a_frame_the_hardware_refuses_is_encoded_in_software() {
        let pick = |job: &ExportJob, w, h| encoder_for(job, "h264_nvenc", true, w, h, 30.0).to_string();
        let mut job = job(QualityPreset::Balanced);
        assert_eq!(pick(&job, 3840, 2160), "h264_nvenc");
        assert_eq!(pick(&job, 5760, 2880), "libx264");
        // The finished frame decides, not the source.
        job.output_height = Some(1080);
        assert_eq!(pick(&job, 5760, 2880), "h264_nvenc");
        job.output_height = None;
        job.crop = Some(Rect { x: 0, y: 0, w: 120, h: 400 });
        assert_eq!(pick(&job, 1920, 1080), "libx264");
        job.crop = None;
        job.orientation.rotate = 90;
        assert_eq!(pick(&job, 1080, 5000), "libx264");
    }

    #[test]
    fn stretched_pixels_are_read_and_near_square_ones_are_not() {
        let of = |text: &str, rotation| read_sample_aspect(&serde_json::json!({ "sample_aspect_ratio": text }), rotation);
        assert!((of("64:45", 0) - 64.0 / 45.0).abs() < 1e-9);
        assert!((of("64:45", 90) - 45.0 / 64.0).abs() < 1e-9);
        for square in ["1:1", "0:1", "N/A", "1280:1279"] {
            assert_eq!(of(square, 0), 1.0, "{square}");
        }
    }

    fn planned(path: &str, start: f64, end: f64, tracks: usize) -> PlannedClip {
        PlannedClip { path: path.to_string(), start, end, audio_tracks: tracks, sample_aspect: 1.0 }
    }

    fn timeline() -> Vec<PlannedClip> {
        vec![
            planned("C:\\clips\\a.mp4", 0.0, 10.0, 1),
            planned("C:\\clips\\b.mp4", 5.0, 8.0, 1),
        ]
    }

    fn timeline_job() -> ExportJob {
        let mut j = job(QualityPreset::Balanced);
        j.in_point = 0.0;
        j.out_point = 13.0;
        j
    }

    #[test]
    fn a_timeline_reads_each_clip_and_joins_them_in_one_graph() {
        let clips = timeline();
        let args = build_args_with_clips(&timeline_job(), "libx264", true, 1920, 1080, 30.0, None, Some(&clips));
        let inputs: Vec<&String> = args.iter().filter(|a| a.as_str() == "-i").collect();
        assert_eq!(inputs.len(), 2);
        let graph = value_after(&args, "-filter_complex").expect("a timeline needs a filter graph");
        assert!(graph.contains("concat=n=2:v=1:a=1[sv][sa0]"), "{graph}");
        assert!(graph.contains(";[sv]null[vout]"), "{graph}");
        assert!(graph.contains("[sa0]anull[aout]"), "{graph}");
        assert!(!has(&args, "-vf") && !has(&args, "-af"), "-vf and -af cannot reach a graph output: {args:?}");
        let maps: Vec<&str> = args.iter().enumerate()
            .filter(|(_, a)| a.as_str() == "-map")
            .map(|(i, _)| args[i + 1].as_str())
            .collect();
        assert_eq!(maps, ["[vout]", "[aout]"]);
    }

    #[test]
    fn a_timeline_trim_drops_the_footage_outside_it() {
        let mut j = timeline_job();
        j.in_point = 9.0;
        j.out_point = 12.0;
        let args = build_args_with_clips(&j, "libx264", true, 1920, 1080, 30.0, None, Some(&timeline()));
        let graph = value_after(&args, "-filter_complex").unwrap();
        assert!(graph.contains("concat=n=2"), "{graph}");
        // a.mp4 from 9 to 10, then b.mp4 from 5 to 7.
        assert_eq!(&args[args.iter().position(|a| a == "-ss").unwrap()..][..6], ["-ss", "9.000", "-t", "1.000", "-i", "C:\\clips\\a.mp4"]);
        assert!(args.windows(6).any(|w| w == ["-ss", "5.000", "-t", "2.000", "-i", "C:\\clips\\b.mp4"]));
    }

    #[test]
    fn a_timeline_runs_the_same_picture_and_sound_filters_after_the_join() {
        let mut j = timeline_job();
        j.speed = 2.0;
        j.volume = 1.5;
        j.reverse = true;
        let args = build_args_with_clips(&j, "libx264", true, 1920, 1080, 30.0, None, Some(&timeline()));
        let graph = value_after(&args, "-filter_complex").unwrap();
        assert!(graph.contains(";[sv]setpts=PTS/2.0,reverse[vout]"), "{graph}");
        assert!(graph.contains("[sa0]atempo=2.0,volume=1.5,areverse[aout]"), "{graph}");
    }

    #[test]
    fn a_timeline_mix_reads_the_joined_tracks() {
        let mut j = timeline_job();
        j.audio_tracks = vec![
            AudioTrackEdit { index: 0, volume: 1.0, mute: false },
            AudioTrackEdit { index: 1, volume: 1.0, mute: true },
            AudioTrackEdit { index: 2, volume: 0.5, mute: false },
        ];
        let clips = vec![planned("a.mkv", 0.0, 4.0, 3), planned("b.mp4", 0.0, 2.0, 1)];
        let mut job6 = j.clone();
        job6.out_point = 6.0;
        let args = build_args_with_clips(&job6, "libx264", true, 1920, 1080, 30.0, None, Some(&clips));
        let graph = value_after(&args, "-filter_complex").unwrap();
        assert!(graph.contains("concat=n=2:v=1:a=2[sv][sa0][sa2]"), "{graph}");
        assert!(graph.contains("[sa0]aresample=async=1:first_pts=0,aformat=channel_layouts=stereo,volume=1.0[track0]"), "{graph}");
        assert!(graph.contains("[sa2]aresample"), "{graph}");
        assert!(!graph.contains("[sa1]"), "a muted track is not carried out of the join: {graph}");
        assert!(graph.contains("anullsrc"), "b.mp4 has no third track: {graph}");
    }

    #[test]
    fn a_muted_timeline_carries_no_sound_out_of_the_join() {
        let mut j = timeline_job();
        j.mute = true;
        let args = build_args_with_clips(&j, "libx264", true, 1920, 1080, 30.0, None, Some(&timeline()));
        let graph = value_after(&args, "-filter_complex").unwrap();
        assert!(graph.contains("concat=n=2:v=1:a=0[sv]"), "{graph}");
        assert!(!args.iter().any(|a| a == "[aout]"));
    }

    #[test]
    fn a_timeline_gif_and_audio_export_join_only_what_they_use() {
        let mut gif = timeline_job();
        gif.format = ExportFormat::Gif;
        gif.output = "C:\\clips\\out.gif".to_string();
        let args = build_args_with_clips(&gif, "libx264", true, 1920, 1080, 30.0, None, Some(&timeline()));
        let graph = value_after(&args, "-filter_complex").unwrap();
        assert!(graph.contains("concat=n=2:v=1:a=0[sv];[sv]"), "{graph}");
        assert!(graph.contains("palettegen"), "{graph}");

        let mut audio = timeline_job();
        audio.format = ExportFormat::M4a;
        audio.output = "C:\\clips\\out.m4a".to_string();
        let args = build_args_with_clips(&audio, "libx264", true, 1920, 1080, 30.0, None, Some(&timeline()));
        let graph = value_after(&args, "-filter_complex").unwrap();
        assert!(graph.contains("concat=n=2:v=0:a=1[sa0]"), "{graph}");
        assert!(!graph.contains("scale="), "{graph}");
        assert_eq!(value_after(&args, "-map"), Some("[aout]"));
    }

    #[test]
    fn a_timeline_is_never_stream_copied() {
        let mut j = timeline_job();
        j.lossless = true;
        let args = build_args_with_clips(&j, "libx264", true, 1920, 1080, 30.0, None, Some(&timeline()));
        assert!(!args.windows(2).any(|w| w == ["-c", "copy"]));
        assert!(has(&args, "-filter_complex"));
    }

    #[test]
    fn one_file_without_clips_builds_what_it_always_built() {
        let j = job(QualityPreset::Balanced);
        assert_eq!(
            build_args(&j, "libx264", true, 1920, 1080, 30.0, None),
            build_args_with_clips(&j, "libx264", true, 1920, 1080, 30.0, None, None)
        );
    }
}
