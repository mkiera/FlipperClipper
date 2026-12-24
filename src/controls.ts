import {
  cancelExport,
  copyFileToClipboard,
  estimateExportSize,
  ffmpegStatus,
  installFfmpeg,
  onExportDone,
  onExportError,
  onExportProgress,
  onFfmpegProgress,
  pickExportTarget,
  revealInExplorer,
  startExport,
} from './ipc';
import { edit, patchEdit, patchUi, refresh, rememberQuality, rememberTargetMb, settings, subscribe, ui } from './state';
import { currentTime, onTime, onTrackLevels, togglePlay, trackPreviewStatus } from './player';
import { toggleCrop } from './crop';
import { lensJob } from './lens';
import { enabledIds, toEffectsJob } from './effects';
import { toggleEffectsPanel } from './effectspanel';
import { ensureMeasured } from './loudness';
import { outputTimeAt } from './ramp';
import { isPlain, timelineKey, toPieces } from './sequence';
import { recordError } from './devpanel';
import { initMixerWindowResize, nextFrame, pinWorkspace, type MixerWindowResize } from './mixer-window';
import {
  AUDIO_FORMATS,
  OUTPUT_HEIGHTS,
  VIDEO_FORMATS,
  VIDEO_KBPS_MAX,
  VIDEO_KBPS_MIN,
  VOLUME_MAX,
  defaultFormatFor,
  frameHeight,
  frameWidth,
  losslessEligible,
  outputDuration,
  shortEdge,
  type AudioTrackInfo,
  type ExportFormat,
  type ExportJob,
  type LensJob,
  type QualityPreset,
} from './types';

const TOAST_MS = 9000;

// The slider's travel in log2(speed): -2 is 0.25x, 3 is 8x.
const SPEED_SLIDER_MIN = -2;
const SPEED_SLIDER_MAX = 3;

const SPEED_MIN = 0.05;
const SPEED_MAX = 20;

// ffmpeg buffers every decoded frame to reverse a clip, so long ones eat memory.
const REVERSE_WARN_SECONDS = 30;
let reverseWarned = false;

const ESTIMATE_DEBOUNCE_MS = 250;

const DEFAULT_MANUAL_KBPS = 4000;
let manualKbps = DEFAULT_MANUAL_KBPS;

export interface ToastAction {
  label: string;
  run: () => void;
}

export interface BannerOptions {
  message: string;
  actionLabel?: string;
  onAction?: () => void | Promise<void>;
  dismissible?: boolean;
}

export interface ControlsDeps {
  openFile: () => void;
}

let deps!: ControlsDeps;

let openBtn!: HTMLButtonElement;
let playBtn!: HTMLButtonElement;
let timeLabel!: HTMLElement;
let speedSlider!: HTMLInputElement;
let speedInput!: HTMLInputElement;
let reverseBtn!: HTMLButtonElement;
let cropBtn!: HTMLButtonElement;
let effectsBtn!: HTMLButtonElement;
let effectsBadge!: HTMLElement;
let muteBtn!: HTMLButtonElement;
let normalizeBtn!: HTMLButtonElement;
let volumeGroup!: HTMLElement;
let volumeSlider!: HTMLInputElement;
let volumeInput!: HTMLInputElement;
let audioTrackControls!: HTMLElement;
let audioTrackStatus!: HTMLElement;
let audioTracksToggle!: HTMLButtonElement;
let audioTracksCount!: HTMLElement;
let audioTracksOpen = false;
// The track list rather than the media: a clip edit makes a new timeline with the same tracks,
// and that must not close the mixer.
let audioTrackMedia: AudioTrackInfo[] | null = null;
let mixerWindowResize: MixerWindowResize | null = null;
let audioTracksTransition = false;
let audioOnlyBtn!: HTMLButtonElement;
let formatSelect!: HTMLSelectElement;
let qualitySelect!: HTMLSelectElement;
let fitMbInput!: HTMLInputElement;
let resSelect!: HTMLSelectElement;
let bitrateMode!: HTMLSelectElement;
let bitrateInput!: HTMLInputElement;
let estimateLabel!: HTMLElement;
let exportBtn!: HTMLButtonElement;
let exportRunning!: HTMLElement;
let exportFill!: HTMLElement;
let exportText!: HTMLElement;
let popover!: HTMLElement;
let losslessBox!: HTMLInputElement;
let banners!: HTMLElement;
let toast!: HTMLElement;
let toastMsg!: HTMLElement;
let toastActions!: HTMLElement;

let toastTimer = 0;

let estimateTimer = 0;
// Bumped per request, so a slow answer cannot overwrite a newer one.
let estimateToken = 0;
let estimateKey = '';

let formatListIsAudio: boolean | null = null;
const audioTrackRows = new Map<number, AudioTrackRow>();
const audioTrackLevels = new Map<number, number>();

interface AudioTrackRow {
  row: HTMLElement;
  name: HTMLElement;
  meter: HTMLElement;
  volume: HTMLInputElement;
  input: HTMLInputElement;
  mute: HTMLButtonElement;
}

function el<T extends HTMLElement>(id: string): T {
  const found = document.getElementById(id);
  if (!found) throw new Error(`FlipperClipper: index.html is missing #${id}`);
  return found as T;
}

export function initControls(controlsDeps: ControlsDeps): void {
  deps = controlsDeps;

  openBtn = el<HTMLButtonElement>('open-btn');
  playBtn = el<HTMLButtonElement>('play-btn');
  timeLabel = el('time');
  speedSlider = el<HTMLInputElement>('speed-slider');
  speedInput = el<HTMLInputElement>('speed-input');
  reverseBtn = el<HTMLButtonElement>('reverse-btn');
  cropBtn = el<HTMLButtonElement>('crop-btn');
  effectsBtn = el<HTMLButtonElement>('effects-btn');
  effectsBadge = el('effects-badge');
  muteBtn = el<HTMLButtonElement>('mute-btn');
  normalizeBtn = el<HTMLButtonElement>('normalize-btn');
  volumeGroup = el('volume-group');
  volumeSlider = el<HTMLInputElement>('volume-slider');
  volumeInput = el<HTMLInputElement>('volume-input');
  audioTrackControls = el('audio-track-controls');
  audioTracksToggle = el<HTMLButtonElement>('audio-tracks-toggle');
  audioTracksCount = el('audio-tracks-count');
  audioTracksToggle.addEventListener('click', () => void toggleAudioTracks());
  audioTrackStatus = document.createElement('span');
  audioTrackStatus.className = 'audio-track-status';
  audioTrackStatus.setAttribute('role', 'status');
  audioTrackControls.appendChild(audioTrackStatus);
  mixerWindowResize = initMixerWindowResize();
  onTrackLevels(renderAudioLevels);
  audioOnlyBtn = el<HTMLButtonElement>('audio-only-btn');
  formatSelect = el<HTMLSelectElement>('format-select');
  qualitySelect = el<HTMLSelectElement>('quality-select');
  fitMbInput = el<HTMLInputElement>('fit-mb');
  resSelect = el<HTMLSelectElement>('res-select');
  bitrateMode = el<HTMLSelectElement>('bitrate-mode');
  bitrateInput = el<HTMLInputElement>('bitrate-kbps');
  estimateLabel = el('size-estimate');
  exportBtn = el<HTMLButtonElement>('export-btn');
  exportRunning = el('export-running');
  exportFill = el('export-fill');
  exportText = el('export-text');
  popover = el('export-popover');
  losslessBox = el<HTMLInputElement>('lossless');
  banners = el('banners');
  toast = el('toast');
  toastMsg = el('toast-msg');
  toastActions = el('toast-actions');

  speedInput.title = 'Speed, 0.05 to 20. The preview tops out at 16x; export uses the exact value.';
  volumeInput.title = `Volume percent, 0 to ${VOLUME_MAX * 100}. The slider stops at 200; type a bigger number to boost a very quiet clip further.`;

  openBtn.addEventListener('click', () => deps.openFile());
  playBtn.addEventListener('click', togglePlay);
  cropBtn.addEventListener('click', toggleCrop);
  effectsBtn.addEventListener('click', toggleEffectsPanel);
  muteBtn.addEventListener('click', () => patchEdit({ mute: !edit.mute }));
  reverseBtn.addEventListener('click', toggleReverse);
  normalizeBtn.addEventListener('click', toggleNormalize);
  audioOnlyBtn.addEventListener('click', toggleAudioOnly);

  speedSlider.addEventListener('input', () => {
    // Two decimals, or a notch reads 1.5 and exports 1.50006.
    const speed = Math.round(2 ** Number(speedSlider.value) * 100) / 100;
    patchEdit({ speed });
  });

  speedInput.addEventListener('change', () => {
    const raw = Number(speedInput.value);
    if (!Number.isFinite(raw) || raw === 0) {
      speedInput.value = String(edit.speed);
      return;
    }
    const speed = clamp(raw, SPEED_MIN, SPEED_MAX);
    if (speed !== raw) speedInput.value = String(speed);
    patchEdit({ speed });
  });

  volumeSlider.addEventListener('input', () => {
    patchEdit({ volume: Number(volumeSlider.value) / 100 });
  });

  volumeInput.addEventListener('change', () => {
    // A number input hands back an empty string for anything it could not parse, and Number('')
    // is 0 - which is a real volume here, so emptiness has to be caught before the parse.
    const text = volumeInput.value.trim();
    const raw = Number(text);
    if (text === '' || !Number.isFinite(raw)) {
      volumeInput.value = String(Math.round(edit.volume * 100));
      return;
    }
    const percent = Math.round(clamp(raw, 0, VOLUME_MAX * 100));
    if (percent !== raw) volumeInput.value = String(percent);
    patchEdit({ volume: percent / 100 });
  });

  formatSelect.addEventListener('change', () => {
    patchEdit({ format: formatSelect.value as ExportFormat });
  });

  qualitySelect.addEventListener('change', () => {
    const quality = qualitySelect.value as QualityPreset;
    rememberQuality(quality);
    patchEdit({ quality });
  });

  fitMbInput.addEventListener('change', () => {
    const raw = typedNumber(fitMbInput);
    // The bounds export.rs validates, enforced here so a typo is fixed at the input.
    const clamped = raw === null ? edit.targetMb : clamp(raw, 0.5, 10_000);
    fitMbInput.value = String(clamped);
    rememberTargetMb(clamped);
    patchEdit({ targetMb: clamped });
  });

  resSelect.addEventListener('change', () => {
    const raw = resSelect.value;
    patchEdit({ outputHeight: raw === 'auto' ? null : Number(raw) });
  });

  bitrateMode.addEventListener('change', () => {
    patchEdit({ videoKbps: bitrateMode.value === 'manual' ? manualKbps : null });
  });

  bitrateInput.addEventListener('change', () => {
    const raw = typedNumber(bitrateInput);
    const clamped = raw === null ? manualKbps : Math.round(clamp(raw, VIDEO_KBPS_MIN, VIDEO_KBPS_MAX));
    bitrateInput.value = String(clamped);
    manualKbps = clamped;
    patchEdit({ videoKbps: clamped });
  });

  exportBtn.addEventListener('click', beginExport);
  el('export-cancel').addEventListener('click', cancelRunningExport);

  el('popover-cancel').addEventListener('click', closePopover);
  el('popover-go').addEventListener('click', () => {
    patchEdit({ lossless: losslessBox.checked });
    closePopover();
    void runExport();
  });

  el('toast-close').addEventListener('click', dismissToast);

  document.addEventListener('pointerdown', (e) => {
    if (popover.hidden) return;
    const target = e.target as Node;
    if (!popover.contains(target) && !exportBtn.contains(target)) closePopover();
  });

  void onExportProgress((p) => patchUi({ exportPercent: clamp01(p.percent) }));
  void onExportDone(onExportFinished);
  void onExportError((failure) => {
    patchUi({ exporting: false, exportPercent: 0 });
    // The panel gets FFmpeg's own words; the toast gets the one line worth reading.
    recordError(failure.detail ? `${failure.message}
${failure.detail}` : failure.message);
    const gone = failure.cleanedUp ? ' The part-written file was removed.' : '';
    const actions = lastAttempt
      ? [{ label: 'Try again', run: () => void runExport(lastAttempt as string) }]
      : [];
    showToast(`${failure.message}${gone}`, actions, true);
  });

  subscribe(render);
  onTime(renderTime);
  render();
}

/** The gain normalising would apply, for the preview. Several clips are measured as the one
 *  timeline they make. */
function measureTimeline(): void {
  if (!edit.media) return;
  const clips = isPlain(edit.clips) ? null : toPieces(edit.clips);
  void ensureMeasured(edit.media.path, refresh, edit.audioTracks, clips);
}

/** Exported because N in shortcuts.ts toggles it too. */
export function toggleNormalize(): void {
  const normalize = !edit.normalize;
  patchEdit({ normalize });
  // The gain is not known until the file has been measured, so the preview reaches its real
  // level a moment after the button lights up.
  if (normalize && edit.media) measureTimeline();
}

export function toggleReverse(): void {
  if (!edit.media) return;
  const reverse = !edit.reverse;
  patchEdit({ reverse });
  if (reverse && !reverseWarned && outputDuration(edit) > REVERSE_WARN_SECONDS) {
    reverseWarned = true;
    showToast("Reversing buffers the whole clip in ffmpeg's memory - long clips can need gigabytes.");
  }
}

function toggleAudioOnly(): void {
  if (edit.audioOnly) {
    const format = (AUDIO_FORMATS as string[]).includes(edit.format)
      ? defaultFormatFor(edit.media?.path ?? '')
      : edit.format;
    patchEdit({ audioOnly: false, format });
  } else {
    const format: ExportFormat = (AUDIO_FORMATS as string[]).includes(edit.format)
      ? edit.format
      : 'm4a';
    patchEdit({ audioOnly: true, format });
  }
}

function renderAudioTracks(): void {
  if (audioTrackMedia !== (edit.media?.audioTracks ?? null)) {
    const wasOpen = audioTracksOpen;
    audioTrackMedia = edit.media?.audioTracks ?? null;
    audioTracksOpen = false;
    audioTrackLevels.clear();
    if (wasOpen) {
      const releaseWorkspace = pinWorkspace();
      void closeMixerAfterMediaChange(releaseWorkspace);
    }
  }
  const tracks = (edit.media?.audioTracks ?? []).filter((track) => track.index >= 0 && track.index < 6);
  const showTracks = tracks.length > 1;
  audioTracksToggle.hidden = !showTracks;
  audioTracksToggle.setAttribute('aria-expanded', String(showTracks && audioTracksOpen));
  audioTracksCount.textContent = String(tracks.length);
  audioTrackControls.hidden = !showTracks || !audioTracksOpen;
  if (audioTrackControls.hidden) return;

  const previewStatus = trackPreviewStatus();
  audioTrackStatus.hidden = previewStatus === null;
  audioTrackStatus.textContent = previewStatus ?? '';

  const present = new Set(tracks.map((track) => track.index));
  for (const [index, controls] of audioTrackRows) {
    if (!present.has(index)) {
      controls.row.remove();
      audioTrackRows.delete(index);
    }
  }

  for (const track of tracks) {
    let controls = audioTrackRows.get(track.index);
    if (!controls) {
      controls = createAudioTrackRow(track.index, track.title);
      audioTrackRows.set(track.index, controls);
      audioTrackControls.appendChild(controls.row);
    }
    const setting = edit.audioTracks.find((item) => item.index === track.index) ?? {
      index: track.index,
      volume: 1,
      mute: false,
    };
    const percent = Math.round(setting.volume * 100);
    const name = track.title?.trim() || `Track ${track.index + 1}`;
    controls.name.textContent = name;
    controls.name.title = name;
    controls.row.classList.toggle('is-muted', setting.mute);
    controls.volume.setAttribute('aria-label', `${name} volume`);
    controls.input.setAttribute('aria-label', `${name} volume percent`);
    controls.volume.disabled = edit.mute;
    controls.input.disabled = edit.mute;
    controls.mute.disabled = edit.mute;
    controls.mute.classList.toggle('active', setting.mute);
    controls.mute.textContent = setting.mute ? 'Unmute' : 'Mute';
    controls.mute.setAttribute('aria-label', `${setting.mute ? 'Unmute' : 'Mute'} ${name}`);
    controls.mute.setAttribute('aria-pressed', String(setting.mute));
    controls.volume.value = String(Math.min(percent, 200));
    controls.volume.style.setProperty('--track-volume', `${Math.min(percent, 200) / 2}%`);
    setTrackMeter(controls, audioTrackLevels.get(track.index) ?? 0, edit.mute || setting.mute);
    if (document.activeElement !== controls.input) controls.input.value = String(percent);
  }
}

async function toggleAudioTracks(): Promise<void> {
  if (audioTracksTransition) return;
  audioTracksTransition = true;
  const releaseWorkspace = pinWorkspace();
  if (audioTracksOpen) {
    try {
      audioTracksOpen = false;
      renderAudioTracks();
      await mixerWindowResize?.close();
      await nextFrame();
    } finally {
      releaseWorkspace();
      audioTracksTransition = false;
    }
    return;
  }

  try {
    const controls = document.getElementById('controls');
    const closedHeight = controls?.getBoundingClientRect().height ?? 0;
    audioTracksOpen = true;
    renderAudioTracks();
    audioTrackControls.style.visibility = 'hidden';
    await nextFrame();
    const addedHeight = (controls?.getBoundingClientRect().height ?? closedHeight) - closedHeight;
    await mixerWindowResize?.open(addedHeight);
    audioTrackControls.style.visibility = '';
    await nextFrame();
  } finally {
    audioTrackControls.style.visibility = '';
    releaseWorkspace();
    audioTracksTransition = false;
  }
}

async function closeMixerAfterMediaChange(releaseWorkspace: () => void): Promise<void> {
  try {
    await mixerWindowResize?.close();
    await nextFrame();
  } finally {
    releaseWorkspace();
  }
}

function createAudioTrackRow(index: number, title: string | null): AudioTrackRow {
  const row = document.createElement('div');
  row.className = 'audio-track-row';
  row.dataset.trackIndex = String(index);

  const label = document.createElement('span');
  label.className = 'audio-track-name';
  label.textContent = title?.trim() || `Track ${index + 1}`;

  const volume = document.createElement('input');
  volume.type = 'range';
  volume.min = '0';
  volume.max = '200';
  volume.step = '1';
  volume.setAttribute('aria-label', `${label.textContent} volume`);

  const slider = document.createElement('div');
  slider.className = 'audio-track-slider';
  const meter = document.createElement('span');
  meter.className = 'audio-track-meter';
  meter.setAttribute('aria-hidden', 'true');
  slider.append(meter, volume);

  const input = document.createElement('input');
  input.className = 'audio-track-volume';
  input.type = 'number';
  input.min = '0';
  input.max = String(VOLUME_MAX * 100);
  input.step = '1';
  input.setAttribute('aria-label', `${label.textContent} volume percent`);

  const mute = document.createElement('button');
  mute.className = 'btn small audio-track-mute';
  mute.type = 'button';
  mute.setAttribute('aria-label', `Mute ${label.textContent}`);

  volume.addEventListener('input', () => updateAudioTrack(index, { volume: Number(volume.value) / 100 }));
  input.addEventListener('change', () => {
    const text = input.value.trim();
    const raw = Number(text);
    const current = edit.audioTracks.find((track) => track.index === index)?.volume ?? 1;
    if (text === '' || !Number.isFinite(raw)) {
      input.value = String(Math.round(current * 100));
      return;
    }
    const percent = Math.round(clamp(raw, 0, VOLUME_MAX * 100));
    if (percent !== raw) input.value = String(percent);
    updateAudioTrack(index, { volume: percent / 100 });
  });
  mute.addEventListener('click', () => {
    const current = edit.audioTracks.find((track) => track.index === index);
    updateAudioTrack(index, { mute: !(current?.mute ?? false) });
  });

  const value = document.createElement('div');
  value.className = 'audio-track-value';
  const unit = document.createElement('span');
  unit.textContent = '%';
  unit.setAttribute('aria-hidden', 'true');
  value.append(input, unit);
  row.append(label, slider, value, mute);
  return { row, name: label, meter, volume, input, mute };
}

function renderAudioLevels(levels: ReadonlyMap<number, number>): void {
  audioTrackLevels.clear();
  for (const [index, level] of levels) audioTrackLevels.set(index, clamp01(level));
  for (const [index, controls] of audioTrackRows) {
    const setting = edit.audioTracks.find((track) => track.index === index);
    setTrackMeter(controls, audioTrackLevels.get(index) ?? 0, edit.mute || Boolean(setting?.mute));
  }
}

function setTrackMeter(controls: AudioTrackRow, level: number, muted: boolean): void {
  controls.meter.style.width = `${muted ? 0 : clamp01(level) * 100}%`;
}

function updateAudioTrack(index: number, patch: Partial<{ volume: number; mute: boolean }>): void {
  const existing = edit.audioTracks.find((track) => track.index === index) ?? { index, volume: 1, mute: false };
  const next = { ...existing, ...patch };
  patchEdit({
    audioTracks: edit.audioTracks.map((track) => (track.index === index ? next : track)),
  });
  if (edit.normalize && edit.media) measureTimeline();
}

/* --- Rendering --- */

function rebuildFormatOptions(): void {
  if (formatListIsAudio === edit.audioOnly) return;
  formatListIsAudio = edit.audioOnly;

  const formats: ExportFormat[] = edit.audioOnly ? AUDIO_FORMATS : VIDEO_FORMATS;
  const options = formats.map((format) => {
    const option = document.createElement('option');
    option.value = format;
    option.textContent = format.toUpperCase();
    return option;
  });
  formatSelect.replaceChildren(...options);
}

// gif, wav and flac have no rate control, so export.rs refuses a size target.
function fitAllowed(format: ExportFormat): boolean {
  return format !== 'gif' && format !== 'wav' && format !== 'flac';
}

function render(): void {
  const hasMedia = edit.media !== null;
  const hasAudio = edit.media?.hasAudio ?? false;

  if (edit.normalize && edit.media) measureTimeline();

  // Corrected here, not in the handlers: loadMedia can arrive holding a remembered 'fit'.
  if (edit.quality === 'fit' && !fitAllowed(edit.format)) {
    patchEdit({ quality: settings.defaultQuality === 'fit' ? 'balanced' : settings.defaultQuality });
    return;
  }

  if (edit.quality === 'fit' && edit.videoKbps !== null) {
    patchEdit({ videoKbps: null });
    return;
  }

  const edge = shortEdge(edit);
  if (edit.outputHeight !== null && edge !== null && edit.outputHeight > edge) {
    patchEdit({ outputHeight: null });
    return;
  }

  playBtn.disabled = !hasMedia;
  playBtn.classList.toggle('is-playing', ui.playing);
  playBtn.setAttribute('aria-label', ui.playing ? 'Pause' : 'Play');

  speedSlider.disabled = !hasMedia;
  speedInput.disabled = !hasMedia;
  speedSlider.value = String(clamp(Math.log2(edit.speed), SPEED_SLIDER_MIN, SPEED_SLIDER_MAX));
  if (document.activeElement !== speedInput) speedInput.value = String(edit.speed);

  reverseBtn.disabled = !hasMedia;
  reverseBtn.classList.toggle('active', edit.reverse);

  // Distortion reshapes the frame the crop would be drawn on, so it takes the crop's place.
  const distorted = edit.effects.on.distortion;
  cropBtn.disabled = !hasMedia || distorted;
  cropBtn.title = distorted ? 'Crop is off while the Distortion effect is on' : 'Crop (C)';
  cropBtn.classList.toggle('active', ui.cropping || (edit.crop !== null && !distorted));

  const effectCount = enabledIds(edit.effects).length;
  effectsBtn.disabled = !hasMedia;
  effectsBtn.classList.toggle('active', ui.effectsOpen || effectCount > 0);
  // The badge is the answer to "what is on this clip" from outside the tab.
  effectsBadge.hidden = effectCount === 0;
  effectsBadge.textContent = String(effectCount);

  muteBtn.hidden = hasMedia && !hasAudio;
  muteBtn.disabled = !hasMedia || edit.audioOnly;
  muteBtn.classList.toggle('is-muted', edit.mute);
  muteBtn.classList.toggle('active', edit.mute);

  normalizeBtn.hidden = hasMedia && !hasAudio;
  normalizeBtn.disabled = !hasMedia || edit.mute;
  normalizeBtn.classList.toggle('active', edit.normalize);

  volumeGroup.hidden = hasMedia && !hasAudio;
  // Live beside normalise, not instead of it: normalising sets a known level and the slider
  // then trims from there, which is the order the filter chain already emits.
  volumeSlider.disabled = !hasMedia || edit.mute;
  volumeInput.disabled = !hasMedia || edit.mute;
  const volumePercent = Math.round(edit.volume * 100);
  // The slider covers 0..200; a typed boost above that pins it to the end while the real
  // value stands in the number input beside it.
  volumeSlider.value = String(Math.min(volumePercent, 200));
  // Left alone while being typed in, the same as the speed input.
  if (document.activeElement !== volumeInput) volumeInput.value = String(volumePercent);

  renderAudioTracks();

  audioOnlyBtn.disabled = !hasMedia || !hasAudio || edit.mute;
  audioOnlyBtn.classList.toggle('active', edit.audioOnly);

  rebuildFormatOptions();
  formatSelect.value = edit.format;
  formatSelect.disabled = !hasMedia || ui.exporting;

  const fitOption = qualitySelect.querySelector<HTMLOptionElement>('option[value="fit"]');
  if (fitOption) fitOption.disabled = !fitAllowed(edit.format);
  qualitySelect.value = edit.quality;
  qualitySelect.disabled = ui.exporting;

  fitMbInput.hidden = edit.quality !== 'fit';
  fitMbInput.disabled = ui.exporting;
  if (document.activeElement !== fitMbInput) fitMbInput.value = String(edit.targetMb);

  resSelect.hidden = edit.audioOnly;
  resSelect.disabled = !hasMedia || ui.exporting;
  for (const height of OUTPUT_HEIGHTS) {
    const option = resSelect.querySelector<HTMLOptionElement>(`option[value="${height}"]`);
    if (option) option.disabled = edge !== null && height > edge;
  }
  resSelect.value = edit.outputHeight === null ? 'auto' : String(edit.outputHeight);

  const fitOwnsRate = edit.quality === 'fit';
  bitrateMode.hidden = edit.audioOnly;
  bitrateMode.disabled = !hasMedia || ui.exporting || fitOwnsRate;
  bitrateMode.value = edit.videoKbps === null ? 'auto' : 'manual';
  bitrateMode.title = fitOwnsRate
    ? 'Fit under… works out the bitrate itself.'
    : 'Video bitrate. Auto lets the quality setting decide.';

  bitrateInput.hidden = edit.audioOnly || edit.videoKbps === null;
  bitrateInput.disabled = ui.exporting;
  if (document.activeElement !== bitrateInput && edit.videoKbps !== null) {
    bitrateInput.value = String(edit.videoKbps);
  }

  scheduleEstimate();

  exportBtn.hidden = ui.exporting;
  exportBtn.disabled = !hasMedia || !ui.ffmpegAvailable;
  exportRunning.hidden = !ui.exporting;

  const percent = Math.round(ui.exportPercent * 100);
  exportFill.style.width = `${percent}%`;
  exportText.textContent = `${percent}%`;

  renderTime(currentTime());
}

function renderTime(t: number): void {
  const total = outputDuration(edit);
  const position = outputTimeAt(edit, t);
  timeLabel.textContent = `${formatTime(clamp(position, 0, total))} / ${formatTime(total)}`;
}

function formatTime(seconds: number): string {
  const safe = Math.max(0, seconds);
  const minutes = Math.floor(safe / 60);
  const rest = safe - minutes * 60;
  const whole = Math.floor(rest);
  const tenths = Math.floor((rest - whole) * 10);
  return `${minutes}:${String(whole).padStart(2, '0')}.${tenths}`;
}

/* --- Size estimate --- */

// Only what the estimate depends on: export progress re-renders several times a second.
function estimateSignature(): string {
  const crop = edit.crop;
  return [
    timelineKey(edit.clips) || (edit.media?.path ?? ''),
    edit.inPoint,
    edit.outPoint,
    edit.speed,
    edit.ramp.map((point) => `${point.t}:${point.speed}`).join(','),
    crop ? `${crop.x},${crop.y},${crop.w},${crop.h}` : '',
    distortionJob() ? JSON.stringify(distortionJob()) : '',
    edit.mute,
    edit.reverse,
    edit.volume,
    edit.audioTracks.map((track) => `${track.index}:${track.volume}:${track.mute}`).join(','),
    edit.format,
    edit.audioOnly,
    edit.quality,
    edit.targetMb,
    edit.outputHeight,
    edit.videoKbps,
    edit.lossless,
    // Not because an effect changes the projected size - none of them are modelled - but
    // because switching one on takes the lossless stream copy away, which does.
    enabledIds(edit.effects).join('+'),
  ].join('|');
}

function scheduleEstimate(): void {
  const signature = estimateSignature();
  if (signature === estimateKey) return;
  estimateKey = signature;

  window.clearTimeout(estimateTimer);
  if (!edit.media) {
    estimateToken += 1;
    estimateLabel.hidden = true;
    return;
  }
  estimateTimer = window.setTimeout(() => void refreshEstimate(), ESTIMATE_DEBOUNCE_MS);
}

async function refreshEstimate(): Promise<void> {
  const media = edit.media;
  if (!media) return;

  const token = (estimateToken += 1);
  let bytes: number | null;
  try {
    bytes = await estimateExportSize(buildJob(media.path, defaultOutputPath(media.path)), media);
  } catch {
    bytes = null;
  }
  if (token !== estimateToken) return;

  if (bytes === null || !Number.isFinite(bytes) || bytes <= 0) {
    estimateLabel.hidden = true;
    return;
  }
  estimateLabel.textContent = approximateSize(bytes);
  estimateLabel.hidden = false;
}

function approximateSize(bytes: number): string {
  const mb = Math.max(bytes / 1_000_000, 0.05);
  return mb < 10 ? `about ${mb.toFixed(1)} MB` : `about ${Math.round(mb)} MB`;
}

/* --- Export --- */

export function beginExport(): void {
  if (!edit.media || ui.exporting || !ui.ffmpegAvailable) return;

  if (losslessEligible(edit)) {
    losslessBox.checked = edit.lossless;
    popover.hidden = false;
    losslessBox.focus();
    return;
  }

  void runExport();
}

function closePopover(): void {
  popover.hidden = true;
}

export function closeExportPopover(): boolean {
  if (popover.hidden) return false;
  closePopover();
  return true;
}

function distortionJob(): LensJob | null {
  if (!edit.effects.on.distortion) return null;
  return lensJob(edit.effects.settings.distortion, frameWidth(edit), frameHeight(edit));
}

function buildJob(input: string, output: string): ExportJob {
  return {
    input,
    output,
    inPoint: edit.inPoint,
    outPoint: edit.outPoint,
    speed: edit.speed,
    ramp: edit.ramp,
    orientation: edit.orientation,
    crop: edit.effects.on.distortion ? null : edit.crop,
    lens: edit.audioOnly ? null : distortionJob(),
    mute: edit.mute,
    reverse: edit.reverse,
    normalize: edit.normalize,
    volume: edit.volume,
    audioTracks: edit.audioTracks.length > 1 ? edit.audioTracks : [],
    format: edit.format,
    quality: edit.quality,
    targetMb: edit.quality === 'fit' ? edit.targetMb : null,
    outputHeight: edit.audioOnly ? null : edit.outputHeight,
    videoKbps: edit.audioOnly || edit.quality === 'fit' ? null : edit.videoKbps,
    lossless: edit.lossless && losslessEligible(edit),
    effects: toEffectsJob(edit.effects, edit.audioOnly),
    clips: isPlain(edit.clips) ? [] : toPieces(edit.clips),
  };
}

/** Where the last export was headed, so a failure can offer the same path again without
 *  making the user walk the save dialog a second time. Cleared once one succeeds. */
let lastAttempt: string | null = null;

// Seeded from the clock so an id from before a webview reload never matches a new export.
let lastJobId = Date.now();
let currentJobId: number | null = null;

async function runExport(retryTarget?: string): Promise<void> {
  const media = edit.media;
  if (!media || ui.exporting) return;

  if (!(await ffmpegReady())) return;

  // A retry already has its path, and asking for it again is the dialog the user just saw.
  const target = retryTarget ?? (await pickExportTarget(defaultOutputPath(media.path)));
  if (!target) return;
  lastAttempt = target;

  const jobId = ++lastJobId;
  currentJobId = jobId;
  patchUi({ exporting: true, exportPercent: 0 });
  try {
    await startExport(buildJob(media.path, target), jobId);
  } catch (error) {
    // The user cancelled this one already and may have started another since.
    if (currentJobId !== jobId) return;
    currentJobId = null;
    patchUi({ exporting: false, exportPercent: 0 });
    recordError(describe(error));
    showToast(describe(error), [], true);
  }
}

// Asked again per export: the startup verdict has been seen to go stale both ways.
async function ffmpegReady(): Promise<boolean> {
  let available = false;
  try {
    available = (await ffmpegStatus()).available;
  } catch {
    available = false;
  }

  patchUi({ ffmpegAvailable: available });
  if (available) {
    hideBanner('ffmpeg');
    return true;
  }

  showFfmpegBanner();
  return false;
}

// A cancel emits neither export-done nor export-error, so nothing else clears ui.exporting.
function cancelRunningExport(): void {
  if (!ui.exporting || currentJobId === null) return;
  const jobId = currentJobId;
  currentJobId = null;
  patchUi({ exporting: false, exportPercent: 0 });
  void cancelExport(jobId).catch(reportFailure);
}

function onExportFinished(outputPath: string): void {
  patchUi({ exporting: false, exportPercent: 0 });
  lastAttempt = null;
  showToast(`Exported ${baseName(outputPath)}`, [
    { label: 'Reveal', run: () => void revealInExplorer(outputPath).catch(reportFailure) },
    { label: 'Copy file', run: () => void copyFileToClipboard(outputPath).catch(reportFailure) },
    { label: 'Open another…', run: () => deps.openFile() },
  ]);
}

function reportFailure(error: unknown): void {
  showToast(describe(error), [], true);
}

function defaultOutputPath(input: string): string {
  const cut = Math.max(input.lastIndexOf('\\'), input.lastIndexOf('/'));
  const directory = cut >= 0 ? input.slice(0, cut + 1) : '';
  const file = cut >= 0 ? input.slice(cut + 1) : input;
  const dot = file.lastIndexOf('.');
  const stem = dot > 0 ? file.slice(0, dot) : file;
  return `${directory}${stem}_clip.${edit.format}`;
}

function baseName(path: string): string {
  const cut = Math.max(path.lastIndexOf('\\'), path.lastIndexOf('/'));
  return cut >= 0 ? path.slice(cut + 1) : path;
}

/* --- Banners and toast --- */

export function showBanner(key: string, options: BannerOptions): void {
  hideBanner(key);

  const banner = document.createElement('div');
  banner.className = 'banner';
  banner.dataset.key = key;

  const message = document.createElement('span');
  message.className = 'banner-msg';
  message.textContent = options.message;
  banner.appendChild(message);

  if (options.actionLabel && options.onAction) {
    const action = document.createElement('button');
    action.type = 'button';
    action.className = 'btn';
    action.textContent = options.actionLabel;
    action.addEventListener('click', () => {
      action.disabled = true;
      void Promise.resolve(options.onAction?.()).finally(() => {
        action.disabled = false;
      });
    });
    banner.appendChild(action);
  }

  if (options.dismissible) {
    const close = document.createElement('button');
    close.type = 'button';
    close.className = 'icon-btn small';
    close.setAttribute('aria-label', 'Dismiss');
    close.textContent = 'x';
    close.addEventListener('click', () => hideBanner(key));
    banner.appendChild(close);
  }

  banners.appendChild(banner);
}

export function hideBanner(key: string): void {
  const existing = banners.querySelector(`[data-key="${key}"]`);
  if (existing) existing.remove();
}

function bannerShowing(key: string): boolean {
  return banners.querySelector(`[data-key="${key}"]`) !== null;
}

/** Rewrites a raised banner's text without rebuilding it, which would reset its button. */
function setBannerMessage(key: string, message: string): void {
  const msg = banners.querySelector(`[data-key="${key}"] .banner-msg`);
  if (msg) msg.textContent = message;
}

export function showFfmpegBanner(onInstalled: () => void = () => {}): void {
  // Re-raising rebuilds the button, losing the disabled flag that blocks a second install.
  if (bannerShowing('ffmpeg')) return;

  showBanner('ffmpeg', {
    message: 'FFmpeg is required for exporting.',
    actionLabel: 'Download FFmpeg (106 MB)',
    onAction: async () => {
      let unlisten: (() => void) | null = null;
      try {
        unlisten = await onFfmpegProgress((fraction) => {
          setBannerMessage(
            'ffmpeg',
            fraction >= 1
              ? 'Unpacking FFmpeg…'
              : `Downloading FFmpeg… ${Math.round(fraction * 100)}%`,
          );
        });
        setBannerMessage('ffmpeg', 'Downloading FFmpeg…');
        await installFfmpeg();
        // Confirmed, not assumed: the new copy has to satisfy the same resolver an export uses.
        if (!(await ffmpegStatus()).available) {
          throw new Error('FFmpeg was installed but still cannot be run.');
        }
        hideBanner('ffmpeg');
        patchUi({ ffmpegAvailable: true });
        showToast('FFmpeg is ready.');
        onInstalled();
      } catch (error) {
        setBannerMessage(
          'ffmpeg',
          'FFmpeg could not be installed. You can also install it yourself and restart FlipperClipper.',
        );
        showToast(describe(error), [], true);
      } finally {
        unlisten?.();
      }
    },
  });
}

export function showToast(message: string, actions: ToastAction[] = [], persist = false): void {
  window.clearTimeout(toastTimer);

  toastMsg.textContent = message;
  toast.classList.toggle('error', persist);

  const buttons = actions.map((action) => {
    const button = document.createElement('button');
    button.type = 'button';
    button.className = 'btn';
    button.textContent = action.label;
    button.addEventListener('click', action.run);
    return button;
  });
  toastActions.replaceChildren(...buttons);

  toast.hidden = false;
  if (!persist) toastTimer = window.setTimeout(dismissToast, TOAST_MS);
}

export function dismissToast(): boolean {
  if (toast.hidden) return false;
  window.clearTimeout(toastTimer);
  toast.hidden = true;
  return true;
}

export function describe(error: unknown): string {
  if (typeof error === 'string') return error;
  if (error instanceof Error) return error.message;
  return String(error);
}

/** A cleared box reads as '', and Number('') is 0, which would clamp to the smallest value. */
function typedNumber(input: HTMLInputElement): number | null {
  const text = input.value.trim();
  const value = Number(text);
  return text === '' || !Number.isFinite(value) ? null : value;
}

function clamp(value: number, low: number, high: number): number {
  if (high < low) return low;
  return Math.min(Math.max(value, low), high);
}

function clamp01(value: number): number {
  return clamp(value, 0, 1);
}
