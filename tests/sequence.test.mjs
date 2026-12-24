import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import test from 'node:test';
import vm from 'node:vm';
import ts from 'typescript';

async function load(name, context, links = {}) {
  const source = await readFile(new URL(`../src/${name}.ts`, import.meta.url), 'utf8');
  const code = ts.transpileModule(source, {
    compilerOptions: { module: ts.ModuleKind.ESNext, target: ts.ScriptTarget.ES2020 },
  }).outputText;
  const module = new vm.SourceTextModule(code, { context });
  await module.link((specifier) => {
    const linked = links[specifier];
    if (!linked) throw new Error(`Unexpected import ${specifier}`);
    return linked;
  });
  await module.evaluate();
  return module;
}

async function sequence() {
  const context = vm.createContext({});
  const ramp = await load('ramp', context, {});
  const types = await load('types', context, { './ramp': ramp });
  const redact = await load('redact', context, {});
  const seq = await load('sequence', context, { './types': types, './ramp': ramp, './redact': redact });
  return seq.namespace;
}

const plain = (value) => JSON.parse(JSON.stringify(value));

function media(path, duration, tracks = 1) {
  return {
    path,
    duration,
    width: 1920,
    height: 1080,
    fps: 60,
    rotation: 0,
    sampleAspect: 1,
    hasAudio: tracks > 0,
    videoCodec: 'h264',
    audioCodec: tracks > 0 ? 'aac' : null,
    audioTracks: Array.from({ length: tracks }, (_, index) => ({ index, title: null, codec: 'aac', channels: 2 })),
    sizeBytes: duration * 1000,
  };
}

const A = media('C:\\clips\\a.mp4', 10);
const B = media('C:\\clips\\b.mp4', 6, 6);
const whole = (m, id) => ({ id, media: m, start: 0, end: m.duration });

function effects(keys = [], redactKeys = []) {
  return {
    on: { blur: false, redact: redactKeys.length > 0 },
    settings: {
      blur: { sigma: 8, keys },
      fade: { inSeconds: 0, outSeconds: 0 },
      redact: { items: [{ id: 1, on: true, keys: redactKeys }] },
    },
  };
}

test('one file played whole, split or not, is plain', async () => {
  const s = await sequence();
  assert.equal(s.isPlain([whole(A, 1)]), true);
  const split = s.splitAt([whole(A, 1)], 4);
  assert.equal(split.length, 2);
  assert.equal(s.isPlain(split), true);
  assert.equal(s.isPlain(s.moveClip(split, 0, 1)), false);
  assert.equal(s.isPlain([whole(A, 1), whole(B, 2)]), false);
  assert.equal(s.isPlain([{ ...whole(A, 1), end: 8 }]), false);
});

test('timeline times map to a clip and a moment in its file', async () => {
  const s = await sequence();
  // b[2,6] then a[0,10]: 4 s then 10 s.
  const clips = [{ id: 1, media: B, start: 2, end: 6 }, whole(A, 2)];
  assert.deepEqual(plain(s.locate(clips, 1)), { index: 0, local: 3 });
  assert.deepEqual(plain(s.locate(clips, 4)), { index: 1, local: 0 }, 'an edge belongs to the later clip');
  assert.deepEqual(plain(s.locate(clips, 4, true)), { index: 0, local: 6 }, 'an end belongs to the earlier one');
  assert.deepEqual(plain(s.locate(clips, 99)), { index: 1, local: 10 });
  assert.equal(s.timelineTime(clips, 1, 5), 9);
  assert.equal(s.totalDuration(clips), 14);
});

test('a split too close to an edge is refused', async () => {
  const s = await sequence();
  assert.equal(s.splitAt([whole(A, 1)], 0.05), null);
  assert.equal(s.splitAt([whole(A, 1)], 9.99), null);
  const split = s.splitAt([whole(A, 1)], 3);
  assert.deepEqual(plain(split.map((c) => [c.start, c.end])), [[0, 3], [3, 10]]);
  assert.notEqual(split[0].id, split[1].id);
});

test('the timeline is described by its first clip and its richest audio', async () => {
  const s = await sequence();
  const media = s.timelineMedia([whole(A, 1), { id: 2, media: B, start: 0, end: 3 }]);
  assert.equal(media.duration, 13);
  assert.equal(media.width, 1920);
  assert.equal(media.audioTracks.length, 6);
  assert.equal(media.path, A.path);
  assert.equal(s.timelineMedia([whole(A, 1)]), A, 'one file keeps its own media object');
});

test('a trim inside one clip moves with that clip', async () => {
  const s = await sequence();
  const before = [whole(A, 1), whole(B, 2)];
  const moved = s.remapEdit(
    { clips: before, inPoint: 11, outPoint: 15, ramp: [], effects: effects() },
    s.moveClip(before, 1, 0),
  );
  // b now starts at 0, so 1-5 s into it is 1-5 on the timeline.
  assert.equal(moved.inPoint, 1);
  assert.equal(moved.outPoint, 5);
});

test('a reorder that crosses the trim falls back to the whole timeline', async () => {
  const s = await sequence();
  const before = [whole(A, 1), whole(B, 2)];
  const after = s.moveClip(before, 1, 0);
  const moved = s.remapEdit(
    { clips: before, inPoint: 2, outPoint: 12, ramp: [], effects: effects() },
    after,
  );
  assert.equal(moved.inPoint, 0);
  assert.equal(moved.outPoint, 16);
});

test('keyframes follow their clip and are dropped with a removed one', async () => {
  const s = await sequence();
  const before = [whole(A, 1), whole(B, 2)];
  const reordered = s.moveClip(before, 1, 0);
  const moved = s.remapEdit(
    {
      clips: before,
      inPoint: 0,
      outPoint: 16,
      ramp: [{ t: 11, speed: 2 }],
      effects: effects([{ t: 1, v: 3, on: true }, { t: 13, v: 5, on: true }], [{ t: 12, x: 0, y: 0, w: 1, h: 1, on: true }]),
    },
    reordered,
  );
  assert.equal(moved.inPoint, 0);
  assert.equal(moved.outPoint, 16, 'an untrimmed timeline stays untrimmed');
  assert.deepEqual(plain(moved.ramp), [{ t: 1, speed: 2 }]);
  assert.deepEqual(plain(moved.effects.settings.blur.keys.map((k) => k.t)), [3, 7]);
  assert.deepEqual(plain(moved.effects.settings.redact.items[0].keys.map((k) => k.t)), [2]);

  const removed = s.removeClip(before, 1);
  const after = s.remapEdit(
    {
      clips: before,
      inPoint: 0,
      outPoint: 16,
      ramp: [],
      effects: effects([{ t: 1, v: 3, on: true }, { t: 13, v: 5, on: true }], [{ t: 12, x: 0, y: 0, w: 1, h: 1, on: true }]),
    },
    removed,
  );
  assert.equal(after.outPoint, 10);
  assert.deepEqual(plain(after.effects.settings.blur.keys.map((k) => k.t)), [1]);
  assert.equal(after.effects.settings.redact.items[0].on, false, 'a redaction whose footage is gone goes off');
});

test('effects with no keyframes are left as the same object', async () => {
  const s = await sequence();
  const before = [whole(A, 1), whole(B, 2)];
  const fx = effects();
  const moved = s.remapEdit({ clips: before, inPoint: 0, outPoint: 16, ramp: [], effects: fx }, s.moveClip(before, 0, 1));
  assert.equal(moved.effects, fx);
});

test('the last clip cannot be removed and the timeline has a ceiling', async () => {
  const s = await sequence();
  assert.equal(s.removeClip([whole(A, 1)], 0), null);
  const many = s.appendClips([], Array.from({ length: s.MAX_CLIPS + 5 }, () => A));
  assert.equal(many.length, s.MAX_CLIPS);
  assert.equal(new Set(many.map((c) => c.id)).size, s.MAX_CLIPS);
  assert.equal(s.splitAt(many, 5), null);
});

test('files are added in natural name order', async () => {
  const s = await sequence();
  const names = ['C:\\v\\Replay 10.mp4', 'C:\\v\\Replay 2.mp4', 'C:\\v\\replay 1.mp4'];
  assert.deepEqual([...names].sort(s.byFileName), ['C:\\v\\replay 1.mp4', 'C:\\v\\Replay 2.mp4', 'C:\\v\\Replay 10.mp4']);
});

test('the timeline key names the clips, or the file when there is one', async () => {
  const s = await sequence();
  assert.equal(s.timelineKey([whole(A, 1)]), A.path);
  const key = s.timelineKey([whole(A, 1), whole(B, 2)]);
  assert.notEqual(key, A.path);
  assert.notEqual(key, s.timelineKey([whole(B, 2), whole(A, 1)]));
});

test('a file on the timeline twice keeps each copy apart', async () => {
  const s = await sequence();
  const twice = [whole(A, 1), whole(A, 2)];
  assert.equal(s.remapTime(twice, twice, 12), 12);
  // Splitting the second copy at 15 leaves a keyframe at 17 where it was.
  const split = s.splitAt(twice, 15);
  assert.equal(s.remapTime(twice, split, 17), 17);
  assert.equal(s.remapTime(twice, split, 12), 12);
  assert.equal(s.remapTime(twice, split, 5), 5);
  // Moving the second copy first carries its keyframes along.
  assert.equal(s.remapTime(twice, s.moveClip(twice, 1, 0), 12), 2);
});

test('a second copy keeps its own place at its edges and goes with its removal', async () => {
  const s = await sequence();
  const twice = [whole(A, 1), { id: 2, media: A, start: 0, end: 5 }];
  // 15 is the end of the short copy; moved first, that end is at 5.
  assert.equal(s.remapTime(twice, s.moveClip(twice, 1, 0), 15, true), 5);
  assert.equal(s.remapTime(twice, s.removeClip(twice, 1), 12), null);
  // Undoing a split hands the tail's moments back to the clip it came from.
  const split = s.splitAt([whole(A, 1)], 4);
  assert.equal(s.remapTime(split, [whole(A, 1)], 7), 7);
});

test('removing a split tail drops its first moment instead of handing it to the head', async () => {
  const s = await sequence();
  const split = s.splitAt([whole(A, 1)], 4);
  assert.equal(s.remapTime(split, s.removeClip(split, 1), 4), null);
  assert.equal(s.remapTime(split, [whole(A, 1)], 4), 4, 'undoing the split keeps it');
});

test('the timeline keeps the largest frame whatever clip comes first', async () => {
  const s = await sequence();
  const small = { ...media('C:\\clips\\small.mp4', 5), width: 1280, height: 720, fps: 30 };
  const clips = [{ id: 1, media: small, start: 0, end: 5 }, whole(A, 2)];
  const timeline = s.timelineMedia(clips);
  assert.equal(timeline.width, 1920);
  assert.equal(timeline.fps, 60);
  assert.equal(s.timelineMedia(s.moveClip(clips, 1, 0)).width, 1920);
});

test('two frames of the same area pick the same one in either order', async () => {
  const s = await sequence();
  const tall = { ...media('C:\\clips\\tall.mp4', 5), width: 1080, height: 1920, fps: 30 };
  const clips = [{ id: 1, media: tall, start: 0, end: 5 }, whole(A, 2)];
  const one = s.timelineMedia(clips);
  const other = s.timelineMedia(s.moveClip(clips, 1, 0));
  assert.deepEqual([one.width, one.height, one.fps], [1920, 1080, 60]);
  assert.deepEqual([other.width, other.height, other.fps], [1920, 1080, 60]);
});

test('removing the clip a trim edge is in keeps the rest of the trim', async () => {
  const s = await sequence();
  const C = media('C:\\clips\\c.mp4', 8);
  const before = [whole(A, 1), whole(B, 2), whole(C, 3)];
  const removed = (inPoint, outPoint) => {
    const { inPoint: a, outPoint: b } = s.remapEdit({ clips: before, inPoint, outPoint, ramp: [], effects: effects() }, s.removeClip(before, 1));
    return [a, b];
  };
  // a is 0-10, b 10-16 and c 16-24. Without b, c starts at 10.
  assert.deepEqual(removed(12, 20), [10, 14], 'what was trimmed off a stays off');
  assert.deepEqual(removed(3, 14), [3, 10], 'what was trimmed off c stays off');
  assert.deepEqual(removed(11, 15), [0, 18], 'a trim wholly inside b has nothing left to keep');
});

test('speed points a removed clip brings together stay far enough apart to export', async () => {
  const s = await sequence();
  const before = [whole(A, 1), whole(B, 2), whole(media('C:\\clips\\c.mp4', 8), 3)];
  const ramp = [{ t: 9.9999, speed: 2 }, { t: 16.0001, speed: 3 }, { t: 20, speed: 1 }];
  const moved = s.remapEdit({ clips: before, inPoint: 0, outPoint: 24, ramp, effects: effects() }, s.removeClip(before, 1));
  assert.deepEqual(plain(moved.ramp.map((p) => p.speed)), [2, 1]);
});

function framed(region, crop = null, keys = [], on = {}) {
  const fx = effects();
  fx.on = { ...fx.on, distortion: false, ...on };
  fx.settings.redact.items = [{ id: 1, on: true, region, keys }];
  fx.settings.distortion = { cx: 960, cy: 540, r: 500 };
  return { crop, effects: fx };
}
const near = (a, b) => assert.ok(Math.abs(a - b) < 1e-9, `${a} is not ${b}`);

test('a larger frame of the same shape scales the crop and leaves the redactions on it', async () => {
  const s = await sequence();
  const region = { x: 0.25, y: 0.5, w: 0.25, h: 0.25 };
  const before = framed(region, { x: 640, y: 0, w: 640, h: 720 });
  const after = s.remapFrame(before, { width: 1280, height: 720 }, { width: 1920, height: 1080 });
  assert.deepEqual(plain(after.crop), { x: 960, y: 0, w: 960, h: 1080 });
  for (const key of ['x', 'y', 'w', 'h']) near(after.effects.settings.redact.items[0].region[key], region[key]);
  near(after.effects.settings.distortion.r, 750);
  // And back again when the larger clip goes.
  const back = s.remapFrame(after, { width: 1920, height: 1080 }, { width: 1280, height: 720 });
  assert.deepEqual(plain(back.crop), before.crop);
});

test('a frame of another shape keeps every redaction and its keyframes over the same picture', async () => {
  const s = await sequence();
  const tall = { width: 1080, height: 1920 };
  const wide = { width: 1920, height: 1080 };
  const region = { x: 0.5, y: 0.25, w: 0.2, h: 0.1 };
  const after = s.remapFrame(framed(region, null, [{ t: 1, on: true, ...region }]), tall, wide);
  // The tall picture is 607.5 wide in the wide frame, from 656.25.
  const item = after.effects.settings.redact.items[0];
  for (const r of [item.region, item.keys[0]]) {
    near(r.x, (656.25 + 0.5 * 607.5) / 1920);
    near(r.w, (0.2 * 607.5) / 1920);
    near(r.y, 0.25);
    near(r.h, 0.1);
  }
  assert.equal(item.keys[0].t, 1);
  const back = s.remapFrame(after, wide, tall).effects.settings.redact.items[0].region;
  for (const key of ['x', 'y', 'w', 'h']) near(back[key], region[key]);
});

test('under Distortion the redactions stay put, and a crop left outside the new frame goes', async () => {
  const s = await sequence();
  const region = { x: 0.5, y: 0.25, w: 0.2, h: 0.1 };
  const warped = s.remapFrame(framed(region, null, [], { distortion: true }), { width: 1080, height: 1920 }, { width: 1920, height: 1080 });
  assert.deepEqual(plain(warped.effects.settings.redact.items[0].region), region);
  const gone = s.remapFrame(framed(region, { x: 0, y: 0, w: 300, h: 1080 }), { width: 1920, height: 1080 }, { width: 720, height: 1280 });
  assert.equal(gone.crop, null, 'it held only the bar beside the tall clip');
});

test('a clip with stretched pixels takes the frame it plays at', async () => {
  const s = await sequence();
  const dvd = { ...media('C:\\clips\\dvd.vob', 5), width: 720, height: 576, sampleAspect: 64 / 45 };
  const half = [{ id: 1, media: dvd, start: 0, end: 2 }, { id: 2, media: dvd, start: 3, end: 5 }];
  const timeline = s.timelineMedia(half);
  assert.deepEqual([timeline.width, timeline.height, timeline.sampleAspect], [1024, 576, 1]);
});
