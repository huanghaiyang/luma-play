#!/usr/bin/env node
// REST + WebSocket end-to-end test for a running LumaPlay host.
// Run the host with LUMAPLAY_DRY_RUN_INPUT=1 so input injection is counted only.
//
// Usage:
//   node scripts/e2e-api.mjs --url http://127.0.0.1:18765 --key CODE \
//        [--data-dir target/e2e-data-api] [--fixture-dir target/e2e-fixtures]
//
// The launch/auto-capture test compiles a tiny WinForms window with the .NET
// Framework csc.exe (present on stock Windows 10/11). If unavailable it is skipped.

import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import process from 'node:process';

function parseArgs(argv) {
  const out = { fixtureDir: 'target/e2e-fixtures' };
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (!a.startsWith('--')) continue;
    const key = a.slice(2);
    const next = argv[i + 1];
    if (next !== undefined && !next.startsWith('--')) { out[key] = next; i++; }
  }
  return out;
}
const args = parseArgs(process.argv.slice(2));
const base = (args.url || '').replace(/\/+$/, '');
const key = args.key || '';
if (!base || !key) {
  console.error('usage: node scripts/e2e-api.mjs --url http://127.0.0.1:18765 --key CODE');
  process.exit(2);
}
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const results = [];
function check(name, ok, detail = '') {
  results.push({ name, ok: !!ok });
  console.log(`${ok ? 'PASS' : 'FAIL'}  ${name}${detail ? '  — ' + detail : ''}`);
}

async function api(method, route, { body, auth = true } = {}) {
  const headers = {};
  if (auth) headers['x-luma-key'] = key;
  if (body !== undefined) headers['content-type'] = 'application/json';
  const res = await fetch(base + route, { method, headers, body: body === undefined ? undefined : JSON.stringify(body) });
  let json = null;
  try { json = await res.json(); } catch (_) { /* ignore */ }
  return { status: res.status, json, headers: res.headers };
}
async function waitUntil(fn, timeoutMs, label) {
  const start = Date.now();
  let last;
  while (Date.now() - start < timeoutMs) {
    try { last = await fn(); if (last) return last; } catch (e) { last = e.message; }
    await sleep(150);
  }
  throw new Error(`timeout waiting for ${label} (last=${JSON.stringify(last)})`);
}

function buildFixture(fixtureDir) {
  fs.mkdirSync(fixtureDir, { recursive: true });
  const exe = path.join(fixtureDir, 'LumaPlayTestGame.exe');
  const cs = path.join(fixtureDir, 'LumaPlayTestGame.cs');
  fs.writeFileSync(cs, `using System;
using System.Drawing;
using System.Windows.Forms;
class Program {
  [STAThread]
  static void Main(string[] args) {
    Application.EnableVisualStyles();
    Form form = new Form();
    form.Text = "LumaPlay Test Game";
    form.Width = 920;
    form.Height = 640;
    form.StartPosition = FormStartPosition.CenterScreen;
    form.BackColor = Color.FromArgb(18, 22, 40);
    Label label = new Label();
    label.Text = "LumaPlay E2E\\nTest Game Window";
    label.ForeColor = Color.FromArgb(240, 242, 255);
    label.Dock = DockStyle.Fill;
    label.TextAlign = ContentAlignment.MiddleCenter;
    label.Font = new Font("Segoe UI", 30, FontStyle.Bold);
    form.Controls.Add(label);
    Application.Run(form);
  }
}
`);
  const csc = 'C:\\Windows\\Microsoft.NET\\Framework64\\v4.0.30319\\csc.exe';
  if (!fs.existsSync(csc)) return null;
  const r = spawnSync(csc, ['/nologo', '/target:winexe', `/out:${exe}`, '/r:System.Windows.Forms.dll', '/r:System.Drawing.dll', cs], { encoding: 'utf8' });
  if (r.status !== 0 || !fs.existsSync(exe)) {
    console.log('csc failed:', r.stdout, r.stderr);
    return null;
  }
  return path.resolve(exe);
}

async function main() {
  // ---- static assets & auth ----
  {
    const res = await fetch(base + '/');
    const html = await res.text();
    check('index.html served', res.status === 200 && /LumaPlay/.test(html) && /stream-canvas/.test(html), `${html.length} bytes`);
    const js = await fetch(base + '/assets/app.js');
    const jsText = await js.text();
    check('app.js served with no-store', js.status === 200 && /no-store/.test(js.headers.get('cache-control') || '') && /LUMAPLAY|LumaPlay/.test(jsText), `${jsText.length} bytes`);
    const css = await fetch(base + '/assets/style.css');
    const cssText = await css.text();
    check('style.css served', css.status === 200 && cssText.length > 1000 && /--/.test(cssText), `${cssText.length} bytes`);
    const fav = await fetch(base + '/favicon.svg');
    check('favicon.svg served', fav.status === 200 && /svg/.test(await fav.text()));
  }
  {
    const info = await api('GET', '/api/connect');
    check('GET /api/connect with key', info.status === 200 && info.json?.ok === true && info.json.host && info.json.config && info.json.gamepad, `host=${info.json?.host} version=${info.json?.version}`);
    const bad = await api('GET', '/api/status', { auth: false });
    check('missing key rejected with 401 JSON', bad.status === 401 && bad.json?.ok === false && !!bad.json?.error, JSON.stringify(bad.json));
    const wrong = await fetch(base + '/api/connect?key=ZZZZZZ');
    const wj = await wrong.json().catch(() => null);
    check('wrong key rejected with 401 JSON', wrong.status === 401 && wj?.ok === false);
  }

  const status0 = (await api('GET', '/api/status')).json;
  check('status includes input_metrics', status0?.input_metrics && typeof status0.input_metrics.keys_injected === 'number', JSON.stringify(status0?.input_metrics));
  check('status includes audio info', !!status0?.audio && typeof status0.audio.available === 'boolean' && status0.audio.format === 's16le', JSON.stringify(status0?.audio));
  let captureReady = status0;
  try {
    captureReady = await waitUntil(async () => {
      const st = (await api('GET', '/api/status')).json;
      return st?.capture?.state === 'running' ? st : null;
    }, 6000, 'capture running');
  } catch (_) {
    captureReady = (await api('GET', '/api/status')).json;
  }
  check('capture is initially running', captureReady?.capture?.state === 'running', `state=${captureReady?.capture?.state} target=${captureReady?.capture?.target_label}`);

  // ---- WebSocket protocol ----
  {
    const wsurl = base.replace(/^http/, 'ws') + `/api/ws?key=${encodeURIComponent(key)}`;
    const ws = new WebSocket(wsurl);
    ws.binaryType = 'arraybuffer';
    const seen = new Set();
    let hello = null, init = null, frame = null, pong = null, closeInfo = null, audioCfg = null, audioPackets = 0;
    ws.onmessage = (ev) => {
      if (typeof ev.data === 'string') {
        const m = JSON.parse(ev.data);
        seen.add(m.type);
        if (m.type === 'hello') hello = m;
        if (m.type === 'pong') pong = m;
        if (m.type === 'audio_config') audioCfg = m;
      } else {
        const buf = Buffer.from(ev.data);
        if (buf.length >= 4 && buf.subarray(0, 4).toString('ascii') === 'LMA1') {
          audioPackets++;
          return;
        }
        if (buf.length < 16) return;
        const magic = buf.subarray(0, 4).toString('ascii');
        if (magic === 'LMI1' && !init) {
          const payload = buf.subarray(16);
          init = {
            magic,
            streamId: buf.readUInt32LE(4),
            w: buf.readUInt16LE(8),
            h: buf.readUInt16LE(10),
            fps: buf.readUInt16LE(12),
            bitrateKbps: buf.readUInt16LE(14),
            payloadBytes: payload.length,
            hasFtyp: payload.subarray(4, 8).toString('ascii') === 'ftyp',
            hasMoov: payload.includes(Buffer.from('moov')),
            hasAvcC: payload.includes(Buffer.from('avcC')),
            total: buf.length,
          };
        } else if (magic === 'LMF1' && !frame) {
          const payload = buf.subarray(24);
          frame = {
            magic,
            streamId: buf.readUInt32LE(4),
            seq: buf.readUInt32LE(8),
            tsMs: buf.readBigUInt64LE(12).toString(),
            flags: buf.readUInt32LE(20),
            keyframe: (buf.readUInt32LE(20) & 1) === 1,
            payloadBytes: payload.length,
            hasMoof: payload.subarray(4, 8).toString('ascii') === 'moof',
            hasMdat: payload.includes(Buffer.from('mdat')),
            total: buf.length,
          };
        }
      }
    };
    ws.onclose = (ev) => { closeInfo = { code: ev.code, reason: ev.reason }; };
    await waitUntil(() => hello && init && frame, 8000, 'hello + H.264 init + frame');
    ws.send(JSON.stringify({ type: 'ping', t: roundTripMarker() }));
    await waitUntil(() => pong, 3000, 'pong').catch(() => {});
    check('WS hello received', !!hello && hello.type === 'hello' && !!hello.config, `host=${hello?.host}`);
    check('WS sends LMI1 H.264 init segment', !!init && init.w === 1920 && init.h === 1080 && init.fps >= 15 && init.bitrateKbps > 0 && init.hasFtyp && init.hasMoov && init.hasAvcC && init.total === 16 + init.payloadBytes, JSON.stringify(init));
    check('WS sends LMF1 H.264 keyframe fragment', !!frame && frame.streamId === (init && init.streamId) && frame.seq >= 1 && frame.keyframe && frame.hasMoof && frame.hasMdat && frame.total === 24 + frame.payloadBytes, JSON.stringify(frame));
    check('WS answers ping with pong', !!pong, JSON.stringify(pong));
    if (hello?.audio?.available) {
      check('WS sends audio_config before LMA1 PCM', !!audioCfg && audioCfg.sample_rate > 8000 && audioCfg.channels === 2 && audioCfg.format === 's16le', JSON.stringify(audioCfg));
    } else {
      check('WS audio marked unavailable without endpoint', hello?.audio && hello.audio.available === false, JSON.stringify(hello?.audio));
    }

    // Kick all clients: expect notice + close 4001.
    const kick = await api('POST', '/api/clients/disconnect');
    check('POST /api/clients/disconnect', kick.status === 200 && kick.json?.ok === true);
    await waitUntil(() => closeInfo, 4000, 'server close after kick').catch(() => {});
    check('kicked client closes with 4001', closeInfo?.code === 4001, JSON.stringify(closeInfo));
  }

  // ---- dedicated binary input channel (/api/input) ----
  {
    const before = (await api('GET', '/api/status')).json?.input_metrics || {};
    const inUrl = base.replace(/^http/, 'ws') + `/api/input?key=${encodeURIComponent(key)}`;
    const inWs = new WebSocket(inUrl);
    inWs.binaryType = 'arraybuffer';
    let opened = false;
    let wsError = null;
    inWs.onopen = () => { opened = true; };
    inWs.onerror = () => { wsError = 'websocket error'; };
    await waitUntil(() => opened || wsError, 3000, 'input socket open').catch(() => {});
    check('dedicated /api/input WebSocket connects', opened, wsError || '');
    if (opened) {
      const keyRec = (code, down) => Buffer.concat([Buffer.from([1, down ? 1 : 0, code.length]), Buffer.from(code, 'ascii')]);
      const rel = Buffer.alloc(9);
      rel[0] = 2;
      rel.writeFloatLE(5.5, 1);
      rel.writeFloatLE(-2.0, 5);
      const abs = Buffer.alloc(5);
      abs[0] = 3;
      abs.writeUInt16LE(Math.round(0.5 * 65535), 1);
      abs.writeUInt16LE(Math.round(0.25 * 65535), 3);
      const btn = (b, down) => Buffer.from([4, b, down ? 1 : 0]);
      const wheel = Buffer.alloc(5);
      wheel[0] = 5;
      wheel.writeInt16LE(0, 1);
      wheel.writeInt16LE(-120, 3);
      // One LUI1 frame: KeyW down + up, mouse rel, mouse abs, left down/up, wheel.
      const frame = Buffer.concat([
        Buffer.from('LUI1', 'ascii'),
        keyRec('KeyW', true), keyRec('KeyW', false), rel, abs, btn(0, true), btn(0, false), wheel,
      ]);
      inWs.send(frame);
      // A malformed packet must be ignored without crashing the host.
      inWs.send(Buffer.concat([Buffer.from('LUI1', 'ascii'), Buffer.from([0x7f, 1, 2, 3])]));
      let after = null;
      try {
        after = await waitUntil(async () => {
          const st = (await api('GET', '/api/status')).json;
          const m = st?.input_metrics || {};
          return (m.binary_packets || 0) >= (before.binary_packets || 0) + 1 ? m : null;
        }, 4000, 'binary input packet processed');
      } catch (_) { after = (await api('GET', '/api/status')).json?.input_metrics || {}; }
      const binaryDelta = (after.binary_packets || 0) - (before.binary_packets || 0);
      const eventsDelta = (after.input_events || 0) - (before.input_events || 0);
      const keyDelta = (after.keys_injected || 0) - (before.keys_injected || 0);
      const mouseDelta = (after.mouse_injected || 0) - (before.mouse_injected || 0);
      const batchDelta = (after.sendinput_batches || 0) - (before.sendinput_batches || 0);
      check('binary LUI1 packet recorded on host', binaryDelta >= 1, `binary +${binaryDelta} events +${eventsDelta}`);
      check('binary packet injects key + mouse events', eventsDelta >= 7 && keyDelta >= 2 && mouseDelta >= 5, `keys +${keyDelta} mouse +${mouseDelta}`);
      // 2 keys + 2 buttons + wheel + 1 mouse_rel + 1 mouse_abs = 7 Win32 inputs in one SendInput batch.
      check('binary batch uses one SendInput call', batchDelta >= 1 && batchDelta < mouseDelta + keyDelta, `batches +${batchDelta} inputs +${keyDelta + mouseDelta}`);
      inWs.close();
    }
  }

  // ---- live config ----
  const cfg0 = status0.config;
  {
    const set = await api('POST', '/api/config', { body: { fps: 30, max_width: 1280, quality: 65 } });
    check('POST /api/config updates live encoder', set.status === 200 && set.json?.config?.fps === 30 && set.json.config.max_width === 1280 && set.json.config.quality === 65, JSON.stringify(set.json?.config));
    const st = (await api('GET', '/api/status')).json;
    check('status reflects live config', st.config.fps === 30 && st.config.max_width === 1280 && st.config.quality === 65);
    const reset = await api('POST', '/api/config', { body: cfg0 });
    check('live config restored', reset.status === 200 && reset.json?.config?.fps === cfg0.fps && reset.json.config.max_width === cfg0.max_width);
  }

  // ---- capture pause / resume ----
  {
    const off = await api('POST', '/api/capture', { body: { enabled: false } });
    check('POST /api/capture disable', off.status === 200 && off.json?.ok === true && off.json?.status?.capture?.state === 'stopped', `state=${off.json?.status?.capture?.state}`);
    const on = await api('POST', '/api/capture', { body: { enabled: true } });
    check('POST /api/capture enable', on.status === 200 && on.json?.ok === true);
    const resumed = await waitUntil(async () => {
      const st = (await api('GET', '/api/status')).json;
      return st.capture.state === 'running' ? st : null;
    }, 5000, 'capture running again');
    check('capture resumes running', resumed.capture.state === 'running', `state=${resumed.capture.state} target=${resumed.capture.target_label}`);
  }

  // ---- games CRUD ----
  let created = null;
  let fixture = null;
  {
    const list = await api('GET', '/api/games');
    check('GET /api/games returns list', list.status === 200 && Array.isArray(list.json?.games));
    fixture = buildFixture(path.resolve(args.fixtureDir || 'target/e2e-fixtures'));
    if (!fixture) {
      console.log('SKIP  launch tests (csc.exe unavailable)');
      return;
    }
    // clean leftover from a previous failed run
    const prev = list.json.games.find((g) => g.path === fixture);
    if (prev) await api('DELETE', `/api/games/${encodeURIComponent(prev.id)}`);

    const add = await api('POST', '/api/games', { body: { path: fixture, name: '测试游戏 · E2E' } });
    created = add.json?.game;
    check('POST /api/games adds game', add.status === 200 && add.json?.ok === true && add.json?.added === true && created?.name === '测试游戏 · E2E' && created?.id, `id=${created?.id}`);
    check('icon cover extracted for exe', !!created?.cover && created.cover.startsWith('icon_'), `cover=${created?.cover}`);
    if (args['data-dir'] && created?.cover) {
      const coverFile = path.join(path.resolve(args['data-dir']), 'covers', created.cover);
      check('icon cover file written to data dir', fs.existsSync(coverFile) && fs.statSync(coverFile).size > 100, `${coverFile} (${fs.existsSync(coverFile) ? fs.statSync(coverFile).size : 0} bytes)`);
    }

    const dup = await api('POST', '/api/games', { body: { path: fixture } });
    check('duplicate add returns existing entry', dup.status === 200 && dup.json?.added === false && dup.json?.game?.id === created.id);

    const patch = await api('PATCH', `/api/games/${encodeURIComponent(created.id)}`, { body: { name: '测试游戏 · 改名', args: '--demo', auto_capture: true } });
    check('PATCH /api/games updates fields', patch.status === 200 && patch.json?.game?.name === '测试游戏 · 改名' && patch.json?.game?.args === '--demo', JSON.stringify({ name: patch.json?.game?.name, args: patch.json?.game?.args }));

    const badPath = await api('PATCH', `/api/games/${encodeURIComponent(created.id)}`, { body: { path: 'Z:\\definitely\\missing\\game.exe' } });
    check('PATCH keeps existing path when new path is missing', badPath.status === 200 && badPath.json?.game?.path === fixture);

    const st1 = (await api('GET', '/api/status')).json;
    check('auto_capture fallback target is monitor', st1.capture.target_label && st1.target?.kind === 'monitor', `${st1.target?.kind} ${st1.capture.target_label}`);

    // Launch → running state + tracker switches capture to the game window.
    const launch = await api('POST', `/api/games/${encodeURIComponent(created.id)}/launch`);
    check('POST launch returns ok', launch.status === 200 && launch.json?.ok === true, JSON.stringify(launch.json));
    const running = await waitUntil(async () => {
      const st = (await api('GET', '/api/status')).json;
      return st.running ? st : null;
    }, 4000, 'running state');
    check('status.running populated', running.running?.game_id === created.id && running.running?.name === '测试游戏 · 改名', JSON.stringify(running.running));

    const gamesAfterLaunch = (await api('GET', '/api/games')).json.games;
    const played = gamesAfterLaunch.find((g) => g.id === created.id);
    check('launch increments play_count and last_played', played?.play_count === 1 && !!played?.last_played);

    const second = await api('POST', `/api/games/${encodeURIComponent(created.id)}/launch`);
    check('second launch while running is rejected', second.status === 400 && second.json?.ok === false, JSON.stringify(second.json));

    let switched = null;
    try {
      switched = await waitUntil(async () => {
        const st = (await api('GET', '/api/status')).json;
        return st.target?.kind === 'window' ? st : null;
      }, 9000, 'auto capture switch to game window');
    } catch (e) { console.log('  (auto capture switch note):', e.message); }
    check('auto capture switches to launched game window', !!switched && /LumaPlay Test Game/i.test(switched.capture.target_label || ''), switched ? `target=${switched.capture.target_label}` : 'not switched');

    const stop = await api('POST', `/api/games/${encodeURIComponent(created.id)}/stop`);
    check('POST stop returns ok', stop.status === 200 && stop.json?.ok === true);
    const stopped = await waitUntil(async () => {
      const st = (await api('GET', '/api/status')).json;
      return st.running === null ? st : null;
    }, 5000, 'running cleared');
    check('running cleared after stop', stopped.running === null);
    const backToMonitor = await waitUntil(async () => {
      const st = (await api('GET', '/api/status')).json;
      return st.target?.kind === 'monitor' ? st : null;
    }, 6000, 'capture back to monitor').catch(() => null);
    check('capture returns to primary monitor after game exit', !!backToMonitor, backToMonitor ? backToMonitor.capture.target_label : 'still on window');
  }

  // ---- delete ----
  if (created) {
    const del = await api('DELETE', `/api/games/${encodeURIComponent(created.id)}`);
    check('DELETE /api/games removes entry', del.status === 200 && del.json?.ok === true);
    const games = (await api('GET', '/api/games')).json.games;
    check('removed game no longer listed', !games.some((g) => g.id === created.id));
    if (args['data-dir'] && created.cover) {
      const coverFile = path.join(path.resolve(args['data-dir']), 'covers', created.cover);
      check('cover file removed on delete', !fs.existsSync(coverFile), coverFile);
    }
    const delMissing = await api('DELETE', `/api/games/${encodeURIComponent(created.id)}`);
    check('deleting unknown game returns 400', delMissing.status === 400 && delMissing.json?.ok === false);
  }
}

function roundTripMarker() { return Date.now() & 0x7fffffff; }

let code = 1;
try {
  await main();
  code = results.every((r) => r.ok) ? 0 : 1;
} catch (e) {
  console.error('E2E fatal:', e.stack || e.message || e);
  code = 2;
} finally {
  console.log(`SUMMARY pass=${results.filter((r) => r.ok).length} fail=${results.filter((r) => !r.ok).length}`);
  process.exit(code);
}