//! The speed curve: how fast the clip runs at each moment, rather than all the way through.
//!
//! A ramp is a list of points on the source timeline, each a multiplier on the job's speed.
//! Outside the points the curve holds flat. No points means a flat 1, and every caller here
//! falls back to the single-speed path it had before.
//!
//! Between two points the speed moves GEOMETRICALLY, by equal ratios rather than equal steps:
//! halfway from 8x to 1x is 2.83x, not 4.5x. Speed is multiplicative, and the lane draws it on
//! a log axis, so this is the move that draws as a straight line between the two points.
//!
//! Output time is the integral of 1/speed. A geometric ramp integrates in closed form, and
//! that same form is what `setpts` is handed, so the file's length matches what src/ramp.ts
//! predicted for the preview and the size estimate down to frame quantisation.
//!
//! Audio cannot follow the same curve. `atempo` only takes one factor at a time, so the tempo
//! is stepped through the ramp by `asendcmd` instead. Measured on a 440 Hz sine: stepping
//! leaves the waveform continuous, where splitting the stream and concatenating per-segment
//! `atempo` put 22 discontinuities in it, some jumping two thirds of peak. The cost is that
//! `atempo` loses a sliver of audio at every tempo change, so the steps are kept coarse and
//! the result is padded back to the length the video works out to.

use serde::{Deserialize, Serialize};

/// Bounds on one point, matching the speed slider's own range in src/ramp.ts.
pub const RAMP_MIN: f64 = 0.05;
pub const RAMP_MAX: f64 = 20.0;

/// Two points closer than this are the same instant, and the segment between them integrates
/// to nothing worth emitting.
pub const RAMP_EPSILON: f64 = 0.001;

/// How long the audio holds one tempo inside a ramp. Every change costs a fraction of a
/// millisecond of audio: measured over a 60 s source, 0.1 s steps lost 123 ms and 0.5 s steps
/// lost 37 ms. Half a second is slow enough to keep that small and fast enough that the tempo
/// glide is not heard as a staircase.
pub const AUDIO_STEP_SECONDS: f64 = 0.5;

/// How much earlier than its command a tempo change lands in rubberband: it works on a buffer,
/// and the new tempo applies to what is already in it. Measured with a marked source at 0.055 to
/// 0.06 s for 44.1, 48 and 96 kHz. Uncorrected, a curve starting at 0.05x put the sound after it
/// 1.1 s ahead of the picture.
const RUBBERBAND_LEAD_SECONDS: f64 = 0.055;

/// The most points a curve may carry. Each one nests another `if()` into the setpts
/// expression, and an expression ffmpeg cannot parse fails the export rather than the point.
pub const MAX_POINTS: usize = 24;

/// Where the commanded atempo stage sits at the ramp's slowest moment.
///
/// atempo aborts the whole export on an internal assertion when a tempo command lands it at or
/// below 2 - `read_size <= atempo->ring || atempo->tempo > 2.0`, af_atempo.c:445 - and that
/// assertion carries its own exemption above 2, so the driven stage is kept clear of it and the
/// fixed stages carry what is left. Measured on ffmpeg 9.0: a curve running 0.05 to 1 and back
/// drove the stage between 1.9 and 8.6 and died on the way back down; the same curve scaled to
/// run between 4.8 and 21.6 exported clean.
pub const AUDIO_DRIVEN_FLOOR: f64 = 2.5;

/// atempo takes up to 100 in one stage, and the driven one starts at AUDIO_DRIVEN_FLOOR rather
/// than 1, so a curve may span 40 between its slowest and fastest moment before the audio has to
/// be refused. Wider than that and export.rs asks for the clip to be muted instead.
pub const MAX_AUDIO_SPAN: f64 = 40.0;

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpeedPoint {
    /// Seconds into the source, not into the trim.
    pub t: f64,
    /// Multiplier on the job's speed.
    pub speed: f64,
}

/// One piece of the curve, in time relative to the trim start - which is what ffmpeg sees,
/// because `-ss` before `-i` rebases the timestamps it hands the filter graph.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Segment {
    pub from: f64,
    pub to: f64,
    /// Effective speed, the job's speed already folded in.
    pub speed_from: f64,
    pub speed_to: f64,
}

impl Segment {
    fn is_flat(&self) -> bool {
        (self.speed_to - self.speed_from).abs() < 1e-6
    }
}

/// Whether the curve does anything. A curve of all 1s is the speed slider on its own, and
/// every path below leaves it to the code that was there before ramps existed.
pub fn has_ramp(points: &[SpeedPoint]) -> bool {
    points.iter().any(|p| (p.speed - 1.0).abs() > 1e-9)
}

/// The multiplier at a source time, holding flat outside the points.
pub fn multiplier_at(points: &[SpeedPoint], t: f64) -> f64 {
    let Some(first) = points.first() else {
        return 1.0;
    };
    if t <= first.t {
        return first.speed;
    }
    let last = points[points.len() - 1];
    if t >= last.t {
        return last.speed;
    }
    for pair in points.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        if t <= b.t {
            let span = b.t - a.t;
            if span <= RAMP_EPSILON {
                return b.speed;
            }
            return between_speeds(a.speed, b.speed, (t - a.t) / span);
        }
    }
    last.speed
}

/// A speed part way from one to another, by equal ratios rather than equal steps. On the
/// lane's log axis this is the straight line between the two points.
pub fn between_speeds(from: f64, to: f64, fraction: f64) -> f64 {
    if from <= 0.0 || to <= 0.0 {
        return from;
    }
    from * (to / from).powf(fraction)
}

/// The curve cut into flat and sloped pieces across the trim, rebased so the first starts at
/// zero. Every calculation below walks these, so the trim edges and the points outside it are
/// handled once here.
pub fn segments(points: &[SpeedPoint], base: f64, in_point: f64, out_point: f64) -> Vec<Segment> {
    let mut out = Vec::new();
    if !base.is_finite() || base <= 0.0 || out_point - in_point <= RAMP_EPSILON {
        return out;
    }

    let mut cuts = vec![in_point];
    for point in points {
        if point.t > in_point + RAMP_EPSILON && point.t < out_point - RAMP_EPSILON {
            cuts.push(point.t);
        }
    }
    cuts.push(out_point);

    for pair in cuts.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        if b - a <= RAMP_EPSILON {
            continue;
        }
        out.push(Segment {
            from: a - in_point,
            to: b - in_point,
            speed_from: base * multiplier_at(points, a),
            speed_to: base * multiplier_at(points, b),
        });
    }
    out
}

/// How long one piece lasts in the finished clip. A flat piece divides; a geometric one
/// integrates in closed form, which is exact rather than a fine-enough sum of slices.
pub fn segment_output(segment: &Segment) -> f64 {
    let span = segment.to - segment.from;
    if span <= 0.0 || segment.speed_from <= 0.0 || segment.speed_to <= 0.0 {
        return 0.0;
    }
    if segment.is_flat() {
        return span / segment.speed_from;
    }
    span * (1.0 / segment.speed_from - 1.0 / segment.speed_to)
        / (segment.speed_to / segment.speed_from).ln()
}

/// The finished clip's length under the curve.
pub fn ramped_duration(points: &[SpeedPoint], base: f64, in_point: f64, out_point: f64) -> f64 {
    segments(points, base, in_point, out_point)
        .iter()
        .map(segment_output)
        .sum::<f64>()
        .max(0.0)
}

/// The slowest and fastest the clip actually runs, for the checks that need to know whether a
/// filter can follow the whole curve.
pub fn speed_bounds(segments: &[Segment]) -> Option<(f64, f64)> {
    let mut lo = f64::INFINITY;
    let mut hi: f64 = 0.0;
    for segment in segments {
        lo = lo.min(segment.speed_from).min(segment.speed_to);
        hi = hi.max(segment.speed_from).max(segment.speed_to);
    }
    (lo.is_finite() && hi > 0.0).then_some((lo, hi))
}

/// The `setpts` value: output time as a function of `T`, the input timestamp in seconds.
///
/// Nested `if()`s, one per piece, each mapping its own stretch of input time. The last piece
/// is the final else, so a frame past the end extends its slope rather than falling off.
pub fn setpts_expression(segments: &[Segment]) -> Option<String> {
    let last = segments.len().checked_sub(1)?;

    let mut offset = 0.0;
    let mut offsets = Vec::with_capacity(segments.len());
    for segment in segments {
        offsets.push(offset);
        offset += segment_output(segment);
    }

    let mut expr = branch(&segments[last], offsets[last]);
    for i in (0..last).rev() {
        expr = format!(
            "if(lt(T,{}),{},{})",
            num(segments[i].to),
            branch(&segments[i], offsets[i]),
            expr
        );
    }
    Some(expr)
}

/// One piece's contribution: where output time sits partway through it.
fn branch(segment: &Segment, offset: f64) -> String {
    if segment.is_flat() {
        return format!(
            "{}+(T-{})/{}",
            num(offset),
            num(segment.from),
            num(segment.speed_from)
        );
    }
    // Speed is s0*e^(k(T-from)), so the integral of 1/speed is (1 - e^(-k(T-from)))/(s0*k).
    let k = (segment.speed_to / segment.speed_from).ln() / (segment.to - segment.from);
    format!(
        "{}+{}*(1-exp({}*(T-{})))",
        num(offset),
        num(1.0 / (segment.speed_from * k)),
        num(-k),
        num(segment.from)
    )
}

/// The audio chain for a ramp: the tempo stepped through each slope, flat pieces left as one
/// command apiece.
///
/// The fixed stages carry the slow end and the driven stage carries what is left, so the driven
/// one starts at AUDIO_DRIVEN_FLOOR and only ever climbs. That keeps it inside the single range
/// atempo accepts without the chain changing shape partway through the clip, and clear of the
/// two assertions inside atempo that a commanded tempo can otherwise trip.
pub fn audio_stages(segments: &[Segment], step: f64) -> Option<Vec<String>> {
    let (lo, hi) = speed_bounds(segments)?;
    if lo <= 0.0 || hi / lo > MAX_AUDIO_SPAN {
        return None;
    }

    // What the fixed stages carry. Dividing by the floor is what lifts the driven stage off 1.
    let fixed = lo / AUDIO_DRIVEN_FLOOR;

    let commands = tempo_commands(segments, step, "atempo@ramp", fixed, 0.0)?;
    let initial = first_tempo(&commands)?;

    // The driven stage goes ahead of the fixed ones, on the audio at its original rate. Behind
    // them it reads a stream the chain has already stretched, and a large tempo command
    // arriving in that state trips an assertion inside atempo and kills the export:
    // `atempo->position[0] <= stop_here failed at af_atempo.c:494`. Measured against ffmpeg 9.0
    // on a ramp from 0.05 to 1: behind a 0.05 chain it dies at the first command above about 6,
    // in front of it the same commands run clean. The product of the stages is the same either
    // way, so only the order had to move.
    let mut stages = vec![format!("asendcmd=c='{}'", commands.join(";"))];
    stages.push(format!("atempo@ramp={}", initial));
    stages.extend(crate::ffmpeg::atempo_chain(fixed));
    Some(stages)
}

/// The audio chain for a ramp on a build that has rubberband.
///
/// One stage, driven straight from the curve. rubberband takes 0.01 to 100 in a single instance
/// and export.rs already holds the combined speed inside 0.05 to 20, so nothing sits underneath
/// it and nothing has to be cancelled: a moment at 1x is handed tempo 1 and comes through as it
/// went in. That is the whole reason to prefer it, and it is also why MAX_AUDIO_SPAN does not
/// apply here - the span that atempo cannot follow is one rubberband does not notice.
///
/// Each command goes out RUBBERBAND_LEAD_SECONDS late. Measured on a curve from 0.05x to 1x, the
/// sound is then within 0.1 s of the picture after the curve and 0.3 s inside it. apad and atrim
/// in ffmpeg.rs still put the total right.
pub fn rubberband_stages(segments: &[Segment], step: f64) -> Option<Vec<String>> {
    let commands = tempo_commands(segments, step, "rubberband@ramp", 1.0, RUBBERBAND_LEAD_SECONDS)?;
    let initial = first_tempo(&commands)?;
    Some(vec![
        format!("asendcmd=c='{}'", commands.join(";")),
        format!("rubberband@ramp=tempo={}", initial),
    ])
}

/// The tempo the curve asks for at each step, as asendcmd lines. `divisor` is what the fixed
/// stages carry, so the caller that has none passes 1. `delay` moves every command but the one
/// at the start, which the filter is built with anyway.
fn tempo_commands(
    segments: &[Segment],
    step: f64,
    target: &str,
    divisor: f64,
    delay: f64,
) -> Option<Vec<String>> {
    if divisor <= 0.0 {
        return None;
    }
    let mut commands: Vec<String> = Vec::new();
    let mut push = |at: f64, speed: f64| {
        commands.push(format!(
            "{} {} tempo {}",
            num(if at > 0.0 { at + delay } else { 0.0 }),
            target,
            num(speed / divisor)
        ));
    };

    for segment in segments {
        if segment.is_flat() {
            push(segment.from, segment.speed_from);
            continue;
        }
        let mut t = segment.from;
        let span = segment.to - segment.from;
        while t < segment.to - 1e-9 {
            let end = (t + step).min(segment.to);
            // Not the speed at the midpoint but the one constant speed that takes exactly as
            // long over this step as the curve does. Stepping is already the audio's whole
            // compromise; there is no reason to add an approximation on top of it.
            let slice = Segment {
                from: t,
                to: end,
                speed_from: between_speeds(
                    segment.speed_from,
                    segment.speed_to,
                    (t - segment.from) / span,
                ),
                speed_to: between_speeds(
                    segment.speed_from,
                    segment.speed_to,
                    (end - segment.from) / span,
                ),
            };
            let taken = segment_output(&slice);
            push(t, if taken > 0.0 { (end - t) / taken } else { slice.speed_from });
            t = end;
        }
    }
    if commands.is_empty() {
        None
    } else {
        Some(commands)
    }
}

fn first_tempo(commands: &[String]) -> Option<String> {
    commands
        .first()
        .and_then(|c| c.rsplit(' ').next())
        .map(str::to_string)
}

/// Six decimals, trailing zeros trimmed. Matches ffmpeg.rs's own formatting so a ramp reads
/// like the rest of the graph.
fn num(v: f64) -> String {
    let mut s = format!("{:.6}", v);
    if s.contains('.') {
        while s.ends_with('0') {
            s.pop();
        }
        if s.ends_with('.') {
            s.push('0');
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn points(pairs: &[(f64, f64)]) -> Vec<SpeedPoint> {
        pairs.iter().map(|(t, speed)| SpeedPoint { t: *t, speed: *speed }).collect()
    }

    /// The commands back out of the `asendcmd=c='...'` the stage wraps them in.
    fn commands_in(stage: &str) -> Vec<&str> {
        stage
            .trim_start_matches("asendcmd=c='")
            .trim_end_matches('\'')
            .split(';')
            .collect()
    }

    #[test]
    fn an_empty_curve_is_the_speed_slider_on_its_own() {
        assert!(!has_ramp(&[]));
        assert!(!has_ramp(&points(&[(0.0, 1.0), (5.0, 1.0)])));
        assert!(has_ramp(&points(&[(0.0, 1.0), (5.0, 2.0)])));
        assert_eq!(multiplier_at(&[], 3.0), 1.0);
    }

    #[test]
    fn the_multiplier_holds_flat_outside_the_points() {
        let p = points(&[(2.0, 1.0), (4.0, 3.0)]);
        assert_eq!(multiplier_at(&p, 0.0), 1.0);
        assert_eq!(multiplier_at(&p, 2.0), 1.0);
        // Halfway between the points is the geometric middle of 1 and 3, not the average.
        assert!((multiplier_at(&p, 3.0) - 3.0_f64.sqrt()).abs() < 1e-12);
        assert_eq!(multiplier_at(&p, 4.0), 3.0);
        assert_eq!(multiplier_at(&p, 9.0), 3.0);
    }

    #[test]
    fn a_flat_curve_divides_the_trim_the_way_one_speed_would() {
        let d = ramped_duration(&[], 2.0, 10.0, 20.0);
        assert!((d - 5.0).abs() < 1e-9, "{d}");
    }

    #[test]
    fn a_ramp_integrates_rather_than_averaging_its_ends() {
        // 1x to 4x over 2 seconds. The mean of the ends would say 2/2.5 = 0.8s; the integral of
        // 1/speed over the geometric curve says 2(1 - 1/4)/ln(4) = 1.082s, and the file is the
        // length of the integral.
        let p = points(&[(0.0, 1.0), (2.0, 4.0)]);
        let d = ramped_duration(&p, 1.0, 0.0, 2.0);
        let expected = 2.0 * (1.0 - 0.25) / 4.0_f64.ln();
        assert!((d - expected).abs() < 1e-9, "{d} vs {expected}");
        assert!(d > 0.8, "the integral must exceed the average of the ends");
    }

    #[test]
    fn the_speed_halfway_along_a_ramp_is_the_geometric_middle() {
        // The whole reason the lane's line is straight: 8x to 1x passes through 2.83x, not 4.5x.
        let p = points(&[(0.0, 8.0), (4.0, 1.0)]);
        let mid = multiplier_at(&p, 2.0);
        assert!((mid - 8.0_f64.sqrt()).abs() < 1e-9, "{mid}");
    }

    #[test]
    fn the_job_speed_multiplies_through_the_whole_curve() {
        let p = points(&[(0.0, 1.0), (2.0, 4.0)]);
        let single = ramped_duration(&p, 1.0, 0.0, 2.0);
        let doubled = ramped_duration(&p, 2.0, 0.0, 2.0);
        assert!((doubled - single / 2.0).abs() < 1e-9, "{doubled} vs {single}");
    }

    #[test]
    fn segments_are_rebased_onto_the_trim() {
        // ffmpeg's -ss rebases timestamps, so a point 12s into the source is 2s into the graph.
        let p = points(&[(10.0, 1.0), (12.0, 2.0)]);
        let segs = segments(&p, 1.0, 10.0, 14.0);
        assert_eq!(segs.len(), 2);
        assert_eq!(segs[0].from, 0.0);
        assert_eq!(segs[0].to, 2.0);
        assert_eq!(segs[1].to, 4.0);
        // Held flat past the last point.
        assert_eq!(segs[1].speed_from, 2.0);
        assert_eq!(segs[1].speed_to, 2.0);
    }

    #[test]
    fn a_point_outside_the_trim_still_bends_the_speed_inside_it() {
        // The curve is a property of the source, so trimming into the middle of a ramp starts
        // partway up it rather than at 1x.
        let p = points(&[(0.0, 1.0), (10.0, 3.0)]);
        let segs = segments(&p, 1.0, 5.0, 6.0);
        assert_eq!(segs.len(), 1);
        // Halfway along a 1x to 3x ramp is sqrt(3), not 2.
        assert!((segs[0].speed_from - 3.0_f64.sqrt()).abs() < 1e-9, "{:?}", segs[0]);
        assert!((segs[0].speed_to - 3.0_f64.powf(0.6)).abs() < 1e-9, "{:?}", segs[0]);
    }

    #[test]
    fn a_flat_curve_emits_a_plain_division_rather_than_an_exponential() {
        let segs = segments(&[], 2.0, 0.0, 5.0);
        let expr = setpts_expression(&segs).expect("a flat curve still has one segment");
        assert!(!expr.contains("exp"), "{expr}");
        assert!(expr.contains("/2.0"), "{expr}");
    }

    #[test]
    fn the_expression_nests_one_branch_per_segment() {
        let p = points(&[(0.0, 1.0), (2.0, 4.0), (4.0, 4.0)]);
        let segs = segments(&p, 1.0, 0.0, 6.0);
        let expr = setpts_expression(&segs).expect("three segments");
        assert_eq!(segs.len(), 3);
        assert_eq!(expr.matches("if(lt(T,").count(), 2, "{expr}");
        assert_eq!(expr.matches("exp(").count(), 1, "{expr}");
    }

    /// The expression is what ffmpeg will evaluate, so evaluating it here is the only check
    /// that the arithmetic in `branch` matches the integral in `segment_output`.
    fn eval(segments: &[Segment], t: f64) -> f64 {
        let mut offset = 0.0;
        for segment in segments {
            if t < segment.to || std::ptr::eq(segment, &segments[segments.len() - 1]) {
                let part = Segment { to: t.min(segment.to), ..*segment };
                let part = if segment.is_flat() {
                    (part.to - part.from) / part.speed_from
                } else {
                    let k = (segment.speed_to / segment.speed_from).ln()
                        / (segment.to - segment.from);
                    (1.0 / (segment.speed_from * k))
                        * (1.0 - (-k * (part.to - part.from)).exp())
                };
                return offset + part;
            }
            offset += segment_output(segment);
        }
        offset
    }

    #[test]
    fn the_expression_lands_on_the_same_duration_the_integral_predicts() {
        let p = points(&[(0.0, 1.0), (3.0, 1.0), (5.0, 4.0), (8.0, 4.0), (10.0, 1.0)]);
        let segs = segments(&p, 1.0, 0.0, 10.0);
        let predicted = ramped_duration(&p, 1.0, 0.0, 10.0);
        let walked = eval(&segs, 10.0);
        assert!((walked - predicted).abs() < 1e-9, "{walked} vs {predicted}");
        // The same curve read arithmetically came to 5.598392; geometrically it is longer,
        // because the speed spends less of the ramp near the fast end.
        assert!((predicted - 5.914043).abs() < 1e-5, "{predicted}");
    }

    #[test]
    fn a_flat_stretch_costs_one_tempo_command_however_long_it_is() {
        // Every tempo change loses a sliver of audio, so a constant section must not be
        // stepped just because it sits beside a ramp.
        let p = points(&[(0.0, 1.0), (60.0, 1.0)]);
        let segs = segments(&p, 1.0, 0.0, 60.0);
        let stages = audio_stages(&segs, AUDIO_STEP_SECONDS).expect("a flat curve still steps");
        assert_eq!(stages[0].matches(';').count(), 0, "{}", stages[0]);
    }

    #[test]
    fn a_slope_is_stepped_at_the_audio_interval() {
        let p = points(&[(0.0, 1.0), (4.0, 2.0)]);
        let segs = segments(&p, 1.0, 0.0, 4.0);
        let stages = audio_stages(&segs, AUDIO_STEP_SECONDS).expect("a slope steps");
        // Four seconds at half-second steps.
        assert_eq!(stages[0].matches(';').count(), 7, "{}", stages[0]);
    }

    #[test]
    fn the_driven_stage_clears_two_and_the_fixed_stages_carry_the_slow_end() {
        // atempo refuses anything under 0.5, so a quarter-speed ramp has to put the slow end
        // into fixed stages and drive only what is left.
        let p = points(&[(0.0, 0.25), (4.0, 1.0)]);
        let segs = segments(&p, 1.0, 0.0, 4.0);
        let stages = audio_stages(&segs, AUDIO_STEP_SECONDS).expect("a slow ramp still steps");
        let joined = stages.join(",");
        assert!(joined.contains("atempo=0.5"), "{joined}");
        assert!(joined.contains("atempo@ramp="), "{joined}");
        // Never at or below 2, which is where atempo asserts on a commanded tempo.
        for command in commands_in(&stages[0]) {
            let tempo: f64 = command.rsplit(' ').next().unwrap().parse().unwrap();
            assert!(tempo > 2.0, "{command}");
        }
    }

    /// The order is what keeps a big tempo command off a stream the fixed stages have already
    /// stretched, which is the other way atempo aborts an export.
    #[test]
    fn the_driven_stage_runs_before_the_fixed_ones() {
        let p = points(&[(0.0, 0.05), (4.0, 1.0)]);
        let segs = segments(&p, 1.0, 0.0, 4.0);
        let stages = audio_stages(&segs, AUDIO_STEP_SECONDS).expect("a slow ramp still steps");
        let driven = stages.iter().position(|s| s.starts_with("atempo@ramp=")).unwrap();
        let first_fixed = stages.iter().position(|s| s.starts_with("atempo=")).unwrap();
        assert!(driven < first_fixed, "{stages:?}");
    }

    /// Both ends of the curve drive the same stage, so a curve that comes back down has to stay
    /// clear of 2 on the way as well as on the way up.
    #[test]
    fn a_curve_that_comes_back_down_never_drives_the_stage_to_two() {
        let p = points(&[(0.0, 0.05), (1.0, 1.0), (2.0, 0.05)]);
        let segs = segments(&p, 1.0, 0.0, 2.0);
        let stages = audio_stages(&segs, AUDIO_STEP_SECONDS).expect("a swinging ramp steps");
        for command in commands_in(&stages[0]) {
            let tempo: f64 = command.rsplit(' ').next().unwrap().parse().unwrap();
            assert!(tempo > 2.0, "{command}");
            assert!(tempo <= 100.0, "past what one atempo stage takes: {command}");
        }
    }

    /// rubberband needs no fixed stages under it, so the tempo it is handed is the speed
    /// itself. That is the whole point: a moment at 1x is tempo 1 and is not touched.
    #[test]
    fn rubberband_is_driven_by_the_speed_itself() {
        let p = points(&[(0.0, 0.05), (2.0, 1.0), (12.0, 1.0)]);
        let segs = segments(&p, 1.0, 0.0, 12.0);
        let stages = rubberband_stages(&segs, AUDIO_STEP_SECONDS).expect("a curve drives it");
        // One asendcmd and one filter, and nothing underneath to cancel.
        assert_eq!(stages.len(), 2, "{stages:?}");
        assert!(stages[1].starts_with("rubberband@ramp=tempo="), "{stages:?}");
        assert!(!stages.iter().any(|s| s.contains("atempo")), "{stages:?}");

        let tempos: Vec<f64> = commands_in(&stages[0])
            .into_iter()
            .map(|c| c.rsplit(' ').next().unwrap().parse().unwrap())
            .collect();
        // The flat 1x tail asks for exactly 1, which is what leaves the audio alone.
        assert!(
            tempos.iter().any(|t| (t - 1.0).abs() < 1e-9),
            "no untouched 1x step: {tempos:?}"
        );
        // Everything inside the one range rubberband takes.
        for t in &tempos {
            assert!(*t >= 0.01 && *t <= 100.0, "{t} is outside rubberband's range");
        }
    }

    #[test]
    fn rubberband_commands_go_out_late_by_the_filters_lead() {
        let segs = segments(&points(&[(0.0, 0.1), (4.0, 1.0)]), 1.0, 0.0, 6.0);
        let times = |stage: &str| -> Vec<f64> {
            commands_in(stage).iter().map(|c| c.split(' ').next().unwrap().parse().unwrap()).collect()
        };
        let rubberband = times(&rubberband_stages(&segs, 1.0).unwrap()[0]);
        let atempo = times(&audio_stages(&segs, 1.0).unwrap()[0]);
        assert_eq!(atempo, [0.0, 1.0, 2.0, 3.0, 4.0]);
        assert_eq!(rubberband, [0.0, 1.055, 2.055, 3.055, 4.055]);
    }

    /// The span atempo cannot follow is one rubberband does not notice, so the whole of the
    /// slider's range has to come back as a chain rather than None.
    #[test]
    fn rubberband_carries_a_curve_atempo_would_refuse() {
        let p = points(&[(0.0, 0.05), (4.0, 20.0)]);
        let segs = segments(&p, 1.0, 0.0, 4.0);
        assert!(audio_stages(&segs, AUDIO_STEP_SECONDS).is_none());
        assert!(rubberband_stages(&segs, AUDIO_STEP_SECONDS).is_some());
    }

    /// The widest curve the audio still carries, and the first one past it.
    #[test]
    fn the_span_limit_is_where_the_driven_stage_reaches_atempos_ceiling() {
        let widest = points(&[(0.0, 0.5), (4.0, 0.5 * MAX_AUDIO_SPAN)]);
        let segs = segments(&widest, 1.0, 0.0, 4.0);
        let stages = audio_stages(&segs, AUDIO_STEP_SECONDS).expect("the widest curve still steps");
        for command in commands_in(&stages[0]) {
            let tempo: f64 = command.rsplit(' ').next().unwrap().parse().unwrap();
            assert!(tempo <= 100.0, "past what one atempo stage takes: {command}");
        }

        let past = points(&[(0.0, 0.5), (4.0, 0.5 * MAX_AUDIO_SPAN * 1.1)]);
        let segs = segments(&past, 1.0, 0.0, 4.0);
        assert!(audio_stages(&segs, AUDIO_STEP_SECONDS).is_none());
    }

    #[test]
    fn a_curve_wider_than_atempo_can_follow_is_refused_rather_than_clipped() {
        let p = points(&[(0.0, 0.05), (4.0, 20.0)]);
        let segs = segments(&p, 1.0, 0.0, 4.0);
        assert!(speed_bounds(&segs).is_some());
        assert!(audio_stages(&segs, AUDIO_STEP_SECONDS).is_none());
    }
}
