/**
 * Several clips on one timeline. Every time the rest of the app works with (the playhead, the
 * trim, keyframes, the speed curve) is a time on the timeline the clips make in order. This
 * module turns those times into a clip and a moment in its file, and back.
 *
 * DOM-free, so the tests can run it.
 */

import { RAMP_EPSILON } from './ramp';
import { clampRegion } from './redact';
import {
  CLIP_EPSILON,
  isPlainClips,
  type Clip,
  type ClipPiece,
  type EditState,
  type EffectsState,
  type MediaInfo,
  type Rect,
  type RedactItem,
  type RedactRegion,
} from './types';

/** Past this the export command line gets too long for Windows. */
export const MAX_CLIPS = 32;

/** The shortest clip a split leaves behind. Shorter than this is a slip of the pointer. */
export const MIN_CLIP_SECONDS = 0.1;

export const isPlain = isPlainClips;

export function clipLength(clip: Clip): number {
  return Math.max(0, clip.end - clip.start);
}

export function totalDuration(clips: Clip[]): number {
  return clips.reduce((sum, clip) => sum + clipLength(clip), 0);
}

/** Where each clip starts on the timeline. */
export function clipStarts(clips: Clip[]): number[] {
  const starts: number[] = [];
  let at = 0;
  for (const clip of clips) {
    starts.push(at);
    at += clipLength(clip);
  }
  return starts;
}

export interface Located {
  index: number;
  /** Seconds into the clip's file. */
  local: number;
}

/**
 * The clip under a timeline time. A time on the edge between two clips belongs to the later
 * one, because that is the frame that shows there; `atEnd` gives it to the earlier one, which
 * is what an out point or the end of a range means.
 */
export function locate(clips: Clip[], t: number, atEnd = false): Located | null {
  if (clips.length === 0) return null;
  let at = 0;
  for (let index = 0; index < clips.length; index += 1) {
    const clip = clips[index];
    const length = clipLength(clip);
    const inside = atEnd ? t <= at + length + CLIP_EPSILON : t < at + length - CLIP_EPSILON;
    if (inside || index === clips.length - 1) {
      const offset = Math.min(Math.max(t - at, 0), length);
      return { index, local: clip.start + offset };
    }
    at += length;
  }
  return null;
}

export function timelineTime(clips: Clip[], index: number, local: number): number {
  const clip = clips[index];
  if (!clip) return 0;
  const offset = Math.min(Math.max(local - clip.start, 0), clipLength(clip));
  return clipStarts(clips)[index] + offset;
}

/** What the timeline as a whole looks like, as far as the rest of the app asks: its length,
 *  the largest clip's frame, which the export fits every other clip into, and the most audio
 *  tracks any clip has, since a clip without one of them plays silence there. The largest
 *  rather than the first, so moving a clip to the front does not change the export's size. */
export function timelineMedia(clips: Clip[]): MediaInfo | null {
  if (clips.length === 0) return null;
  if (isPlain(clips)) return clips[0].media;
  const frame = clips.reduce((best, clip) => (biggerFrame(clip.media, best) ? clip.media : best), clips[0].media);
  const richest = clips.reduce(
    (best, clip) => (clip.media.audioTracks.length > best.audioTracks.length ? clip.media : best),
    frame,
  );
  const square = squareSize(frame);
  const sizeBytes = clips.reduce((sum, clip) => {
    const share = clip.media.duration > 0 ? clipLength(clip) / clip.media.duration : 0;
    return sum + clip.media.sizeBytes * share;
  }, 0);
  return {
    ...frame,
    width: square.width,
    height: square.height,
    sampleAspect: 1,
    // The first clip names the export and picks its default format.
    path: clips[0].media.path,
    duration: totalDuration(clips),
    hasAudio: clips.some((clip) => clip.media.hasAudio),
    audioCodec: richest.audioCodec,
    audioTracks: richest.audioTracks,
    sizeBytes: Math.round(sizeBytes),
  };
}

/** The frame with square pixels, grown on the short axis so no detail is lost. A joined
 *  timeline has one pixel shape, so a clip stored with stretched pixels is laid out as it
 *  plays. sequence.rs square_size makes the same choice. */
export function squareSize(media: Pick<MediaInfo, 'width' | 'height' | 'sampleAspect'>): Size {
  const aspect = media.sampleAspect || 1;
  return aspect >= 1
    ? { width: Math.round(media.width * aspect), height: media.height }
    : { width: media.width, height: Math.round(media.height / aspect) };
}

/** Larger area wins, then the wider frame, the higher rate and the path, so the choice does
 *  not depend on the order of the clips. sysutil.rs plan_clips makes the same choice. */
function biggerFrame(a: MediaInfo, b: MediaInfo): boolean {
  const keys = (m: MediaInfo): [number, number, number] => {
    const { width, height } = squareSize(m);
    return [width * height, width, m.fps];
  };
  const [ka, kb] = [keys(a), keys(b)];
  for (let i = 0; i < ka.length; i += 1) if (ka[i] !== kb[i]) return ka[i] > kb[i];
  return a.path < b.path;
}

export function toPieces(clips: Clip[]): ClipPiece[] {
  return clips.map((clip) => ({ path: clip.media.path, start: clip.start, end: clip.end }));
}

/** Names the timeline, so anything cached against it (loudness, the audio preview, the
 *  filmstrip) can tell when it changed. One file played whole is named by its path. */
export function timelineKey(clips: Clip[]): string {
  if (clips.length === 0) return '';
  if (isPlain(clips)) return clips[0].media.path;
  return JSON.stringify(toPieces(clips));
}

export function nextClipId(clips: Clip[]): number {
  return clips.reduce((max, clip) => Math.max(max, clip.id), 0) + 1;
}

export function wholeClip(media: MediaInfo, id: number): Clip {
  return { id, media, start: 0, end: media.duration };
}

/** Cuts the clip under `t` in two. Null when `t` is too close to an edge to leave a usable
 *  clip either side. */
export function splitAt(clips: Clip[], t: number): Clip[] | null {
  if (clips.length >= MAX_CLIPS) return null;
  const hit = locate(clips, t);
  if (!hit) return null;
  const clip = clips[hit.index];
  if (hit.local - clip.start < MIN_CLIP_SECONDS || clip.end - hit.local < MIN_CLIP_SECONDS) return null;
  const id = nextClipId(clips);
  const head: Clip = { ...clip, end: hit.local };
  const tail: Clip = { ...clip, id, origin: clip.id, start: hit.local };
  return [...clips.slice(0, hit.index), head, tail, ...clips.slice(hit.index + 1)];
}

export function moveClip(clips: Clip[], from: number, to: number): Clip[] | null {
  if (from === to || from < 0 || to < 0 || from >= clips.length || to >= clips.length) return null;
  const next = [...clips];
  const [moved] = next.splice(from, 1);
  next.splice(to, 0, moved);
  return next;
}

export function removeClip(clips: Clip[], index: number): Clip[] | null {
  if (clips.length <= 1 || index < 0 || index >= clips.length) return null;
  return clips.filter((_, i) => i !== index);
}

export function appendClips(clips: Clip[], media: MediaInfo[]): Clip[] {
  const room = Math.max(0, MAX_CLIPS - clips.length);
  let id = nextClipId(clips);
  return [...clips, ...media.slice(0, room).map((m) => wholeClip(m, id++))];
}

/**
 * Where a moment of footage sits after the clips changed: found by its file and its time in
 * that file, so a keyframe moves with the picture it was set on. Null when that footage is no
 * longer on the timeline.
 */
export function remapTime(before: Clip[], after: Clip[], t: number, atEnd = false): number | null {
  const hit = locate(before, t, atEnd);
  if (!hit) return null;
  const source = before[hit.index];
  const local = hit.local;
  const contains = (clip: Clip) => clip.media.path === source.media.path
    && local >= clip.start - CLIP_EPSILON && local <= clip.end + CLIP_EPSILON;
  // On a shared edge the earlier clip owns an end and the later one owns a start.
  const strictly = (clip: Clip) => (atEnd ? local > clip.start + CLIP_EPSILON : local < clip.end - CLIP_EPSILON);
  // The same file can be on the timeline more than once, so the clip itself is followed: by
  // its id, the tail a split just cut from it, or the clip an undone split had cut it from.
  // Anything else showing that file is other footage, and a removed clip's moments are gone.
  const known = new Set(before.map((clip) => clip.id));
  const same = (clip: Clip) => clip.id === source.id
    || (!known.has(clip.id) && clip.origin === source.id)
    // Only when it grew back over the tail: at its old edge it is just the head.
    || (source.origin !== undefined && clip.id === source.origin && strictly(clip));
  const candidates = after
    .map((clip, index) => ({ clip, index }))
    .filter(({ clip }) => same(clip) && contains(clip));
  if (candidates.length === 0) return null;
  const { index } = candidates.find(({ clip }) => strictly(clip)) ?? candidates[0];
  return timelineTime(after, index, local);
}

/** A trim edge after the clips changed. When the clip it was in is gone, the edge goes to the
 *  nearest footage still on the timeline inside the trim, so what was trimmed away stays away. */
function remapEdge(before: Clip[], after: Clip[], t: number, atEnd: boolean): number | null {
  const direct = remapTime(before, after, t, atEnd);
  const hit = locate(before, t, atEnd);
  if (direct !== null || !hit) return direct;
  const starts = clipStarts(before);
  const step = atEnd ? -1 : 1;
  for (let i = hit.index + step; i >= 0 && i < before.length; i += step) {
    const edge = atEnd ? starts[i] + clipLength(before[i]) : starts[i];
    const moved = remapTime(before, after, edge, atEnd);
    if (moved !== null) return moved;
  }
  return null;
}

type Timed = { t: number };

function remapKeys<T extends Timed>(before: Clip[], after: Clip[], keys: T[]): T[] {
  const moved: T[] = [];
  for (const key of keys) {
    const t = remapTime(before, after, key.t);
    if (t !== null) moved.push({ ...key, t });
  }
  return moved.sort((a, b) => a.t - b.t);
}

/** Points that a removed clip brought closer together than export.rs accepts: the later goes. */
function apart<T extends Timed>(keys: T[]): T[] {
  const kept: T[] = [];
  for (const key of keys) {
    if (kept.length === 0 || key.t - kept[kept.length - 1].t >= RAMP_EPSILON * 2) kept.push(key);
  }
  return kept;
}

function remapEffects(before: Clip[], after: Clip[], effects: EffectsState): EffectsState {
  const settings = { ...effects.settings } as Record<string, unknown>;
  let changed = false;
  for (const [id, value] of Object.entries(effects.settings)) {
    const setting = value as { keys?: Timed[]; items?: { keys: Timed[]; on: boolean }[] };
    if (Array.isArray(setting.keys) && setting.keys.length > 0) {
      settings[id] = { ...setting, keys: remapKeys(before, after, setting.keys) };
      changed = true;
    }
    if (Array.isArray(setting.items) && setting.items.some((item) => item.keys.length > 0)) {
      changed = true;
      settings[id] = {
        ...setting,
        items: setting.items.map((item) => {
          if (item.keys.length === 0) return item;
          const keys = remapKeys(before, after, item.keys);
          // Every keyframe was on footage that is gone, and so was what it hid.
          return keys.length === 0 ? { ...item, keys, on: false } : { ...item, keys };
        }),
      };
    }
  }
  if (!changed) return effects;
  return { ...effects, settings: settings as unknown as EffectsState['settings'] };
}

/** The edit fields that live on the timeline, carried over to a new clip order. */
export function remapEdit(
  state: Pick<EditState, 'clips' | 'inPoint' | 'outPoint' | 'ramp' | 'effects'>,
  after: Clip[],
): Pick<EditState, 'inPoint' | 'outPoint' | 'ramp' | 'effects'> {
  const before = state.clips;
  const oldTotal = totalDuration(before);
  const newTotal = totalDuration(after);
  const whole = state.inPoint <= CLIP_EPSILON && state.outPoint >= oldTotal - CLIP_EPSILON;
  let inPoint = 0;
  let outPoint = newTotal;
  if (!whole) {
    const mappedIn = remapEdge(before, after, state.inPoint, false) ?? 0;
    const mappedOut = remapEdge(before, after, state.outPoint, true) ?? newTotal;
    // A reorder can carry the out point ahead of the in point; the whole timeline is the
    // only range that still means something then.
    if (mappedOut - mappedIn > MIN_CLIP_SECONDS / 2) {
      inPoint = mappedIn;
      outPoint = mappedOut;
    }
  }
  return {
    inPoint,
    outPoint,
    ramp: state.ramp.length > 0 ? apart(remapKeys(before, after, state.ramp)) : state.ramp,
    effects: remapEffects(before, after, state.effects),
  };
}

export interface Size {
  width: number;
  height: number;
}

/** Where a picture of one size sits in a frame it is fitted inside, centred with bars. */
export function fitInside(picture: Size, frame: Size): Rect {
  const scale = Math.min(frame.width / picture.width, frame.height / picture.height);
  const w = picture.width * scale;
  const h = picture.height * scale;
  return { x: (frame.width - w) / 2, y: (frame.height - h) / 2, w, h };
}

/** Maps a rectangle of the old frame onto the new one, following the picture it was drawn on:
 *  the smaller of the two frames is the one fitted inside the other. */
function frameMapper(from: Size, to: Size): (r: Rect) => Rect {
  const [areaFrom, areaTo] = [from.width * from.height, to.width * to.height];
  const grows = areaTo !== areaFrom ? areaTo > areaFrom : to.width > from.width;
  const inner = grows ? fitInside(from, to) : fitInside(to, from);
  const kx = grows ? inner.w / from.width : to.width / inner.w;
  const ky = grows ? inner.h / from.height : to.height / inner.h;
  const ox = grows ? inner.x : -inner.x * kx;
  const oy = grows ? inner.y : -inner.y * ky;
  return (r) => ({ x: r.x * kx + ox, y: r.y * ky + oy, w: r.w * kx, h: r.h * ky });
}

function cutTo(r: Rect, frame: Rect): Rect | null {
  const x = Math.max(r.x, frame.x);
  const y = Math.max(r.y, frame.y);
  const w = Math.min(r.x + r.w, frame.x + frame.w) - x;
  const h = Math.min(r.y + r.h, frame.y + frame.h) - y;
  return w > 0 && h > 0 ? { x, y, w, h } : null;
}

/** The smallest crop kept when the frame changes, as crop.ts allows by hand. */
const MIN_CROP = 16;

/**
 * The crop, the lens circle and the redactions carried onto a timeline whose frame has another
 * size, so they stay on the same part of the picture. Both sizes are of the turned frame.
 */
export function remapFrame(
  state: Pick<EditState, 'crop' | 'effects'>,
  from: Size,
  to: Size,
): Pick<EditState, 'crop' | 'effects'> {
  const { crop, effects } = state;
  if (from.width === to.width && from.height === to.height) return { crop, effects };
  if (Math.min(from.width, from.height, to.width, to.height) <= 0) return { crop, effects };
  const map = frameMapper(from, to);
  const whole = { x: 0, y: 0, w: to.width, h: to.height };

  const cut = crop ? cutTo(map(crop), whole) : null;
  let next = cut && cut.w >= MIN_CROP && cut.h >= MIN_CROP
    ? { x: Math.round(cut.x), y: Math.round(cut.y), w: Math.round(cut.w), h: Math.round(cut.h) }
    : null;
  if (next && next.x <= 1 && next.y <= 1 && next.w >= to.width - 1 && next.h >= to.height - 1) next = null;

  const settings = { ...effects.settings };
  const lens = settings.distortion;
  if (lens && lens.r > 0) {
    const circle = map({ x: lens.cx - lens.r, y: lens.cy - lens.r, w: lens.r * 2, h: lens.r * 2 });
    settings.distortion = { ...lens, cx: circle.x + circle.w / 2, cy: circle.y + circle.h / 2, r: circle.w / 2 };
  }

  // A redaction is held in fractions of the frame it was drawn on: the crop when there is one.
  // Under Distortion that is the effect's own output, which does not change here.
  if (settings.redact && !effects.on.distortion) {
    const oldBase = crop ?? { x: 0, y: 0, w: from.width, h: from.height };
    const newBase = next ?? whole;
    const carry = <T extends RedactRegion>(r: T): T => {
      const placed = map({
        x: oldBase.x + r.x * oldBase.w,
        y: oldBase.y + r.y * oldBase.h,
        w: r.w * oldBase.w,
        h: r.h * oldBase.h,
      });
      const seen = cutTo(placed, newBase) ?? placed;
      const region = clampRegion({
        x: (seen.x - newBase.x) / newBase.w,
        y: (seen.y - newBase.y) / newBase.h,
        w: seen.w / newBase.w,
        h: seen.h / newBase.h,
      });
      return { ...r, ...region };
    };
    const items = settings.redact.items.map((item): RedactItem => ({
      ...item,
      region: carry(item.region),
      keys: item.keys.map(carry),
    }));
    settings.redact = { ...settings.redact, items };
  }
  return { crop: next, effects: { ...effects, settings } };
}

export function fileName(path: string): string {
  const cut = Math.max(path.lastIndexOf('\\'), path.lastIndexOf('/'));
  return cut >= 0 ? path.slice(cut + 1) : path;
}

/** Natural order, so "Replay 2" comes before "Replay 10". */
export function byFileName(a: string, b: string): number {
  return fileName(a).localeCompare(fileName(b), undefined, { numeric: true, sensitivity: 'base' });
}
