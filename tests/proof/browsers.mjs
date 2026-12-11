// The empty-edit proof in browsers (CI only, `.github/workflows/ci.yml`, job `proof-browsers`).
// Progressive playback (`<video src>`) of each copy in Chrome stable and Firefox: the time of the
// first video frame (`requestVideoFrameCallback` mediaTime) and of the first sound (an
// AudioWorklet behind a MediaElementAudioSourceNode, mapped to media time with currentTime pairs).
// The sound-minus-video distance, less the same distance of a copy in sync (calibration), must be
// within 40 ms of the expected lead for the `_edit` copies. `_today` copies and MSE (one
// SourceBuffer, `buffered` start) are information only.
//
// Usage: node browsers.mjs DIR
import { chromium, firefox } from 'playwright';
import http from 'node:http';
import fs from 'node:fs';
import path from 'node:path';

const dir = path.resolve(process.argv[2]);

const page = `<!doctype html><meta charset=utf-8><body><script>
async function progressive(src) {
  const v = document.createElement('video');
  v.preload = 'auto';
  v.src = src;
  document.body.append(v);
  const ctx = new AudioContext();
  await ctx.audioWorklet.addModule('/worklet.js');
  const node = new AudioWorkletNode(ctx, 'onset');
  ctx.createMediaElementSource(v).connect(node);
  node.connect(ctx.destination);
  let onset = null;
  node.port.onmessage = (e) => { if (onset === null) onset = e.data; };
  let frame = null;
  v.requestVideoFrameCallback((_, md) => { frame = md.mediaTime; });
  await Promise.race([
    new Promise((r) => { v.oncanplaythrough = r; v.onerror = r; }),
    new Promise((r) => setTimeout(r, 5000)),
  ]);
  await ctx.resume();
  await v.play();
  const pairs = [];
  const t0 = performance.now();
  while (!v.ended && performance.now() - t0 < 4000) {
    pairs.push([ctx.currentTime, v.currentTime]);
    await new Promise((r) => setTimeout(r, 5));
  }
  v.pause();
  await ctx.close();
  let sound = null;
  if (onset !== null) {
    // The pair whose context time is nearest the onset, while the media time moves.
    let best = null;
    for (const [c, m] of pairs) {
      if (m > 0 && (best === null || Math.abs(c - onset) < Math.abs(best[0] - onset))) best = [c, m];
    }
    if (best) sound = best[1] + (onset - best[0]);
  }
  return { frame, sound, error: v.error ? v.error.code : null };
}
async function mse(src, type) {
  if (!window.MediaSource || !MediaSource.isTypeSupported(type)) return { error: 'type not supported' };
  const bytes = await (await fetch(src)).arrayBuffer();
  const ms = new MediaSource();
  const v = document.createElement('video');
  v.src = URL.createObjectURL(ms);
  await new Promise((r) => ms.addEventListener('sourceopen', r, { once: true }));
  const sb = ms.addSourceBuffer(type);
  const done = new Promise((r) => { sb.onupdateend = r; sb.onerror = r; });
  sb.appendBuffer(bytes);
  await done;
  const b = sb.buffered;
  return { ranges: Array.from({ length: b.length }, (_, i) => [b.start(i), b.end(i)]) };
}
</script>`;

const worklet = `registerProcessor('onset', class extends AudioWorkletProcessor {
  constructor() { super(); this.done = false; }
  process(inputs) {
    const chans = inputs[0];
    if (!this.done && chans.length) {
      for (let i = 0; i < chans[0].length; i++) {
        if (chans.some((c) => Math.abs(c[i]) > 0.02)) {
          this.port.postMessage(currentTime + i / sampleRate);
          this.done = true;
          break;
        }
      }
    }
    return true;
  }
});`;

const server = http.createServer((req, res) => {
  const name = decodeURIComponent(new URL(req.url, 'http://x').pathname);
  if (name === '/page.html') return res.end(page);
  if (name === '/worklet.js') {
    res.setHeader('Content-Type', 'text/javascript');
    return res.end(worklet);
  }
  const file = path.join(dir, path.basename(name));
  if (!fs.existsSync(file)) {
    res.statusCode = 404;
    return res.end();
  }
  const size = fs.statSync(file).size;
  res.setHeader('Content-Type', 'video/mp4');
  res.setHeader('Accept-Ranges', 'bytes');
  const m = /bytes=(\d+)-(\d*)/.exec(req.headers.range || '');
  if (m) {
    const start = Number(m[1]);
    const end = m[2] ? Math.min(Number(m[2]), size - 1) : size - 1;
    res.statusCode = 206;
    res.setHeader('Content-Range', `bytes ${start}-${end}/${size}`);
    res.setHeader('Content-Length', end - start + 1);
    return fs.createReadStream(file, { start, end }).pipe(res);
  }
  res.setHeader('Content-Length', size);
  fs.createReadStream(file).pipe(res);
});
await new Promise((r) => server.listen(8123, '127.0.0.1', r));

// Case, file, expected sound minus first video frame (s). A: audio late by 500 ms, its edit from
// media time 0, so the priming (1024 samples) plays first; B: video late by 500 ms, audio priming
// trimmed; C: audio late by 500 ms, priming trimmed.
const cases = [
  ['A', 0.5 + 1024 / 48000],
  ['B', -0.5],
  ['C', 0.5],
];
const type = 'video/mp4; codecs="av01.0.00M.08, mp4a.40.2"';
const browsers = [
  ['chrome', () => chromium.launch({
    channel: 'chrome',
    ignoreDefaultArgs: ['--mute-audio'],
    args: ['--autoplay-policy=no-user-gesture-required'],
  })],
  ['firefox', () => firefox.launch({
    firefoxUserPrefs: {
      'media.autoplay.default': 0,
      'media.autoplay.blocking_policy': 0,
      'media.autoplay.block-webaudio': false,
    },
  })],
];

let failed = false;
for (const [name, launch] of browsers) {
  const browser = await launch();
  const p = await browser.newPage();
  await p.goto('http://127.0.0.1:8123/page.html');
  console.log(`${name} ${browser.version()}`);
  const run = (f) => p.evaluate((src) => progressive(src), `/${f}`);
  // Calibration: a copy whose sound and first frame both start at 0.
  const cal = await run('aac_v1.av1.mp4');
  const offset = cal.sound !== null && cal.frame !== null ? cal.sound - cal.frame : null;
  console.log(`  calibration aac_v1.av1.mp4: ${JSON.stringify(cal)}, offset ${offset}`);
  for (const [c, want] of cases) {
    for (const kind of c === 'C' ? ['edit'] : ['today', 'edit']) {
      const f = `${c}_${kind}.mp4`;
      const r = await run(f);
      const got = r.sound !== null && r.frame !== null && offset !== null
        ? r.sound - r.frame - offset : null;
      const ok = got !== null && Math.abs(got - want) <= 0.04;
      const tag = kind === 'edit' ? (ok ? 'ok' : 'FAIL') : 'report';
      if (kind === 'edit' && !ok) failed = true;
      console.log(`${tag} ${name} progressive ${f}: sound - video ${got === null ? 'none' : got.toFixed(4)} s, want ${want.toFixed(4)} (${JSON.stringify(r)})`);
    }
    for (const kind of c === 'C' ? ['edit'] : ['today', 'edit']) {
      const f = `${c}_${kind}.mp4`;
      const r = await p.evaluate(([src, t]) => mse(src, t), [`/${f}`, type]);
      console.log(`report ${name} mse ${f}: ${JSON.stringify(r)}`);
    }
  }
  await browser.close();
}
server.close();
process.exit(failed ? 1 : 0);
