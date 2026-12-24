// Playhead position is deliberately not here: it changes every presented frame and would
// re-render the control row with it. player.ts owns it.

import { defaultEffects } from './effects';
import { afterPatch, beforePatch, clearHistory } from './history';
import { forgetLoudness } from './loudness';
import { remapEdit, remapFrame, timelineMedia, wholeClip } from './sequence';
import {
  AUDIO_FORMATS,
  NO_ORIENTATION,
  DEFAULT_SETTINGS,
  defaultFormatFor,
  isTurned,
  type AppSettings,
  type AudioTrackSettings,
  type Clip,
  type EditState,
  type ExportFormat,
  type MediaInfo,
  type OutputHeight,
  type QualityPreset,
} from './types';

export interface UiState {
  ffmpegAvailable: boolean;
  effectsOpen: boolean;
  rampOpen: boolean;
  playing: boolean;
  cropping: boolean;
  /** The redaction the panel, the picture and the timeline lane are editing. */
  redactSelected: number;
  exporting: boolean;
  exportPercent: number;
  filmstrip: string[];
}

const QUALITY_KEY = 'flipperclipper.quality';
const TARGET_MB_KEY = 'flipperclipper.targetMb';
const QUALITIES: QualityPreset[] = ['high', 'balanced', 'small', 'fit'];

function rememberedQuality(): QualityPreset | null {
  const raw = localStorage.getItem(QUALITY_KEY);
  return QUALITIES.find((q) => q === raw) ?? null;
}

function rememberedTargetMb(): number | null {
  const raw = Number(localStorage.getItem(TARGET_MB_KEY));
  return Number.isFinite(raw) && raw >= 0.5 && raw <= 10_000 ? raw : null;
}

export const settings: AppSettings = { ...DEFAULT_SETTINGS };

export const edit: EditState = {
  media: null,
  clips: [],
  src: null,
  inPoint: 0,
  outPoint: 0,
  speed: 1,
  ramp: [],
  orientation: NO_ORIENTATION,
  crop: null,
  mute: false,
  reverse: false,
  normalize: false,
  volume: 1,
  audioTracks: [],
  format: 'mp4',
  audioOnly: false,
  targetMb: rememberedTargetMb() ?? settings.defaultTargetMb,
  quality: rememberedQuality() ?? settings.defaultQuality,
  outputHeight: settings.defaultOutputHeight,
  videoKbps: null,
  lossless: false,
  effects: defaultEffects(),
};

/** Goes up each time a file is opened, so a view can tell a new file from a changed timeline. */
export let openedFiles = 0;

export const ui: UiState = {
  ffmpegAvailable: true,
  effectsOpen: false,
  rampOpen: false,
  playing: false,
  cropping: false,
  redactSelected: 1,
  exporting: false,
  exportPercent: 0,
  filmstrip: [],
};

type Listener = () => void;
const listeners = new Set<Listener>();

export function subscribe(listener: Listener): () => void {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

function notify(): void {
  // A copy, so a listener that unsubscribes itself mid-call cannot skip the one after it.
  for (const listener of [...listeners]) listener();
}

export function patchEdit(patch: Partial<EditState>): void {
  beforePatch();
  Object.assign(edit, patch);
  afterPatch();
  notify();
}

/** Puts a remembered edit back, for undo and redo. Not patchEdit: this must not be recorded
 *  as a new edit, and history.ts is the only caller. */
export function replaceEdit(state: Partial<EditState>): void {
  Object.assign(edit, state);
  notify();
}

// Separate from patchEdit: the app demotes quality itself when a format cannot hit a size
// target, and persisting that would erase a remembered 'fit'.
export function rememberQuality(quality: QualityPreset): void {
  localStorage.setItem(QUALITY_KEY, quality);
}

export function rememberTargetMb(targetMb: number): void {
  localStorage.setItem(TARGET_MB_KEY, String(targetMb));
}

export function patchUi(patch: Partial<UiState>): void {
  Object.assign(ui, patch);
  if (!settings.showFilmstrip) dropFilmstrip();
  notify();
}

export function setSettings(next: AppSettings): void {
  Object.assign(settings, next);
  if (rememberedQuality() === null) edit.quality = settings.defaultQuality;
  if (rememberedTargetMb() === null) edit.targetMb = settings.defaultTargetMb;
  if (!settings.showFilmstrip) dropFilmstrip();
  notify();
}

// Only when there is something to drop: timeline.ts compares array identity.
function dropFilmstrip(): void {
  if (ui.filmstrip.length > 0) ui.filmstrip = [];
}

// A new file starts from the saved settings, except where the user changed quality or fit
// size by hand this session.
export function loadMedia(media: MediaInfo, src: string): void {
  openedFiles += 1;
  forgetLoudness();
  // Straight Object.assign below, not patchEdit, so nothing else clears the stack - and the
  // previous clip's trim points mean nothing against a different file's length anyway.
  clearHistory();
  let format: ExportFormat =
    settings.defaultFormat === 'source' ? defaultFormatFor(media.path) : settings.defaultFormat;
  let audioOnly = (AUDIO_FORMATS as string[]).includes(format);
  if (audioOnly && !media.hasAudio) {
    format = defaultFormatFor(media.path);
    audioOnly = false;
  }

  Object.assign(edit, {
    media,
    clips: [wholeClip(media, 1)],
    src,
    inPoint: 0,
    outPoint: media.duration,
    speed: 1,
    ramp: [],
    orientation: NO_ORIENTATION,
    crop: null,
    mute: false,
    reverse: false,
    normalize: false,
    volume: 1,
    audioTracks: defaultAudioTracks(media),
    format,
    audioOnly,
    quality: rememberedQuality() ?? settings.defaultQuality,
    targetMb: rememberedTargetMb() ?? settings.defaultTargetMb,
    outputHeight: seedOutputHeight(media),
    videoKbps: null,
    lossless: false,
    // A new clip starts clean, the same as speed, crop and volume do.
    effects: defaultEffects(),
  } satisfies Partial<EditState>);
  Object.assign(ui, {
    playing: false,
    cropping: false,
    filmstrip: [],
  } satisfies Partial<UiState>);
  notify();
}

/** A new clip order, recorded for undo like any other edit. The trim, the speed curve and the
 *  keyframes move with the footage they were set on. */
export function setClips(clips: Clip[]): void {
  if (clips.length === 0 || !edit.media) return;
  const media = timelineMedia(clips);
  if (!media) return;
  const audioTracks = mergedAudioTracks(media, edit.audioTracks);
  const shown = (m: MediaInfo) =>
    isTurned(edit.orientation) ? { width: m.height, height: m.width } : { width: m.width, height: m.height };
  const moved = remapEdit(edit, clips);
  patchEdit({
    ...moved,
    ...remapFrame({ crop: edit.crop, effects: moved.effects }, shown(edit.media), shown(media)),
    clips,
    media,
    audioTracks,
    // With the last clip that had sound gone, an audio-only export would have nothing in it.
    ...(edit.audioOnly && !media.hasAudio ? { audioOnly: false, format: defaultFormatFor(media.path) } : {}),
  });
}

/** Keeps the mixer settings of tracks that are still there. */
function mergedAudioTracks(media: MediaInfo, current: AudioTrackSettings[]): AudioTrackSettings[] {
  const fresh = defaultAudioTracks(media);
  if (fresh.length === current.length && fresh.every((track, i) => track.index === current[i].index)) {
    return current;
  }
  return fresh.map((track) => current.find((old) => old.index === track.index) ?? track);
}

function defaultAudioTracks(media: MediaInfo): AudioTrackSettings[] {
  return (media.audioTracks ?? [])
    .filter((track) => track.index >= 0 && track.index < 6)
    .map((track) => ({ index: track.index, volume: 1, mute: false }));
}

function seedOutputHeight(media: MediaInfo): OutputHeight {
  const wanted = settings.defaultOutputHeight;
  if (wanted === null) return null;
  return wanted > Math.min(media.width, media.height) ? null : wanted;
}

export function refresh(): void {
  notify();
}
