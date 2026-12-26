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
import crypto from 'node:crypto';
import dgram from 'node:dgram';
import fs from 'node:fs';
import net from 'node:net';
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

// Returns the number of threads in `pid` whose WaitReason is not "Suspended" (as text).
// Used to prove pause-on-disconnect really freezes the game process in Windows.
function gameNonSuspendedThreads(pid) {
  const cmd = `$p = Get-Process -Id ${Number(pid)} -ErrorAction Stop; @($p.Threads | Where-Object { $_.WaitReason -ne 'Suspended' }).Count`;
  const ps = 'C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe';
  const exe = fs.existsSync(ps) ? ps : 'powershell.exe';
  const r = spawnSync(exe, ['-NoProfile', '-NonInteractive', '-Command', cmd], { encoding: 'utf8', timeout: 8000 });
  return (r.stdout || '').trim();
}

// Opens a raw TCP WebSocket handshake and returns the socket without any JS WebSocket
// close handshake, so tests can simulate an abrupt drop (Wi-Fi loss / sleep / crash).
function rawWsHold(host, port, urlPath) {
  return new Promise((resolve, reject) => {
    const sock = net.connect(port, host, () => {
      const wsKey = crypto.randomBytes(16).toString('base64');
      sock.write(
        `GET ${urlPath} HTTP/1.1\r\nHost: ${host}:${port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n` +
        `Sec-WebSocket-Key: ${wsKey}\r\nSec-WebSocket-Version: 13\r\n\r\n`,
      );
    });
    let buf = '';
    const onData = (d) => {
      buf += d.toString('latin1');
      if (buf.includes('\r\n\r\n')) {
        sock.off('data', onData);
        if (!/^HTTP\/1\.1 101/.test(buf)) reject(new Error(`upgrade failed: ${buf.split('\r\n')[0]}`));
        else resolve(sock);
      }
    };
    sock.on('data', onData);
    sock.on('error', reject);
    setTimeout(() => reject(new Error('raw ws handshake timeout')), 4000);
  });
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
    // Brute-force protection still blocks after 12 failures, but a valid pairing code from
    // the same IP must never be collateral-damaged by stale tabs retrying an old code.
    for (let i = 0; i < 11; i++) await fetch(base + `/api/connect?key=BAD${i}X`);
    const limited = await fetch(base + '/api/connect?key=BADFINAL');
    const goodDuringLimit = await fetch(base + `/api/connect?key=${encodeURIComponent(key)}`);
    check('valid key still accepted while same IP is rate-limited', limited.status === 429 && goodDuringLimit.status === 200, `limited=${limited.status} good=${goodDuringLimit.status}`);
  }

  const status0 = (await api('GET', '/api/status')).json;
  check('status includes input_metrics', status0?.input_metrics && typeof status0.input_metrics.keys_injected === 'number', JSON.stringify(status0?.input_metrics));
  check('status includes audio info', !!status0?.audio && typeof status0.audio.available === 'boolean' && status0.audio.format === 's16le', JSON.stringify(status0?.audio));
  check('status includes pause state', !!status0?.pause && status0.pause.paused === false && Array.isArray(status0.pause.pids), JSON.stringify(status0?.pause));
  {
    const noGame = await api('POST', '/api/games/current/pause');
    check('pause without a running game is rejected', noGame.status === 400 && noGame.json?.ok === false, JSON.stringify(noGame.json));
  }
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
    let opusCfg = null, opusPackets = 0, opusBytes = 0;
    ws.onmessage = (ev) => {
      if (typeof ev.data === 'string') {
        const m = JSON.parse(ev.data);
        seen.add(m.type);
        if (m.type === 'hello') hello = m;
        if (m.type === 'pong') pong = m;
        if (m.type === 'audio_config') {
          audioCfg = m;
          if (m.codec === 'opus') opusCfg = m;
        }
      } else {
        const buf = Buffer.from(ev.data);
        if (buf.length >= 4 && buf.subarray(0, 4).toString('ascii') === 'LMA1') {
          audioPackets++;
          return;
        }
        if (buf.length > 4 && buf.subarray(0, 4).toString('ascii') === 'LMA2') {
          opusPackets++;
          opusBytes += buf.length - 4;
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
      check('initial audio_config advertises Opus availability', typeof audioCfg?.opus_available === 'boolean' && audioCfg.opus_frame_ms === 10 && audioCfg.opus_bitrate_kbps === 96, JSON.stringify({ opus_available: audioCfg?.opus_available }));
      if (audioCfg?.opus_available) {
        const pcmBefore = audioPackets;
        ws.send(JSON.stringify({ type: 'audio_codec', codec: 'opus' }));
        await waitUntil(() => !!opusCfg, 3000, 'opus audio_config').catch(() => {});
        check('WS negotiates per-client Opus config (codec=opus)', opusCfg?.codec === 'opus' && opusCfg?.format === 'opus' && opusCfg?.sample_rate === 48000 && opusCfg?.channels === 2, JSON.stringify(opusCfg));
        if (pcmBefore > 0) {
          await waitUntil(() => opusPackets >= 2, 2500, 'LMA2 opus packets').catch(() => {});
          await sleep(280);
          const pcmAfterSwitch = audioPackets;
          check('WS streams compact LMA2 Opus packets after switch', opusPackets >= 2 && opusBytes / opusPackets < 800 && opusBytes / opusPackets > 10, `lma2=${opusPackets} avg=${opusPackets ? (opusBytes / opusPackets).toFixed(0) : 0}B`);
          check('LMA1 PCM stops once client is on Opus', pcmAfterSwitch === pcmBefore, `pcm ${pcmBefore} -> ${pcmAfterSwitch}`);
        }
        ws.send(JSON.stringify({ type: 'audio_codec', codec: 'pcm' }));
        await waitUntil(() => audioCfg && audioCfg.codec === 'pcm' && audioCfg.format === 's16le' && audioCfg.opus_available === true && audioCfg !== opusCfg, 3000, 'pcm config after opus').catch(() => {});
        check('WS switches back to PCM (LMA1) on request', audioCfg?.codec === 'pcm' && audioCfg?.format === 's16le' && audioCfg?.opus_available === true, JSON.stringify({ codec: audioCfg?.codec, format: audioCfg?.format }));
      }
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

  // ---- multi-player gamepad slots (P1–P4) ----
  {
    const wsBase = base.replace(/^http/, 'ws');
    const openMain = async (tab) => {
      const ws = new WebSocket(`${wsBase}/api/ws?key=${encodeURIComponent(key)}&tab=${encodeURIComponent(tab)}`);
      ws.binaryType = 'arraybuffer';
      const inbox = [];
      let hello = null;
      ws.onmessage = (ev) => {
        if (typeof ev.data !== 'string') return;
        try {
          const m = JSON.parse(ev.data);
          inbox.push(m);
          if (m.type === 'hello') hello = m;
        } catch (_) { /* ignore */ }
      };
      await waitUntil(() => hello && hello.client_id != null, 5000, `gamepad session ${tab} hello`);
      return { ws, inbox, hello, clientId: hello.client_id, tab };
    };
    const openInput = async (session) => {
      const inWs = new WebSocket(`${wsBase}/api/input?key=${encodeURIComponent(key)}&client=${encodeURIComponent(session.clientId)}&tab=${encodeURIComponent(session.tab)}`);
      inWs.binaryType = 'arraybuffer';
      await new Promise((resolve, reject) => {
        const timer = setTimeout(() => reject(new Error('input socket open timeout')), 3000);
        inWs.onopen = () => { clearTimeout(timer); resolve(); };
        inWs.onerror = () => { clearTimeout(timer); reject(new Error('input socket error')); };
      });
      session.inWs = inWs;
      return session;
    };
    const session = async (tab) => {
      const s = await openMain(tab);
      await openInput(s);
      return s;
    };
    const claim = async (s, pad, slot, label) => {
      const start = s.inbox.length;
      s.ws.send(JSON.stringify({ type: 'gamepad_claim', pad, slot, label: label || `E2E PAD ${s.tab}` }));
      return await waitUntil(() => s.inbox.slice(start).find((m) => m.type === 'gamepad_slot' && m.pad === pad), 3000, `gamepad_slot reply ${s.tab}`);
    };
    const release = async (s, pad) => {
      const start = s.inbox.length;
      s.ws.send(JSON.stringify({ type: 'gamepad_release', pad }));
      return await waitUntil(() => s.inbox.slice(start).find((m) => m.type === 'gamepad_released' && m.pad === pad), 3000, `gamepad_released reply ${s.tab}`);
    };
    const slottedRecord = (slot, connected, axes, buttons, triggers) => {
      const head = Buffer.from([0x0a, slot, connected ? 1 : 0]);
      if (!connected) return head;
      // 4 axes (8) + 2 triggers (4) + 17 buttons (17) = 29 bytes, plus 3-byte tag/slot/flags header.
      const body = Buffer.alloc(29);
      for (let i = 0; i < 4; i++) body.writeInt16LE(Math.round(Math.max(-1, Math.min(1, axes[i] || 0)) * 32767), i * 2);
      for (let i = 0; i < 2; i++) body.writeUInt16LE(Math.round(Math.max(0, Math.min(1, triggers[i] || 0)) * 65535), 8 + i * 2);
      for (let i = 0; i < 17; i++) body[12 + i] = Math.round(Math.max(0, Math.min(1, buttons[i] || 0)) * 255);
      return Buffer.concat([head, body]);
    };
    const sendSlotted = (s, ...records) => s.inWs.send(Buffer.concat([Buffer.from('LUI1', 'ascii'), ...records]));
    const allSessions = [];
    try {
      const A = await session('e2e-gp-A'); allSessions.push(A);
      const B = await session('e2e-gp-B'); allSessions.push(B);
      const ca = await claim(A, 0, null, 'E2E Xbox A');
      const cb = await claim(B, 0, null, 'E2E DualSense B');
      check('two browser sessions auto-claim distinct gamepad slots P1/P2', ca.ok && cb.ok && ca.slot === 1 && cb.slot === 2, `A=${JSON.stringify(ca)} B=${JSON.stringify(cb)}`);

      const conflict = await claim(A, 0, 2, 'E2E Xbox A');
      check('requesting an occupied slot is rejected and keeps the current slot', conflict.ok === false && conflict.slot === 1 && /P2/.test(conflict.error || ''), JSON.stringify(conflict));

      const extraA = await claim(A, 1, null, 'E2E Xbox A #2');
      check('a second controller in the same browser gets the next free slot P3', extraA.ok === true && extraA.slot === 3, JSON.stringify(extraA));
      const relA = await release(A, 1);
      check('explicit gamepad_release frees the slot for other players', relA.ok === true && relA.slot === 3, JSON.stringify(relA));

      const C = await session('e2e-gp-C'); allSessions.push(C);
      const cc = await claim(C, 0, null, 'E2E Pad C');
      const D = await session('e2e-gp-D'); allSessions.push(D);
      const cd = await claim(D, 0, null, 'E2E Pad D');
      check('remaining slots fill to P3 and P4', cc.ok && cc.slot === 3 && cd.ok && cd.slot === 4, `C=${cc.slot} D=${cd.slot}`);
      const E = await session('e2e-gp-E'); allSessions.push(E);
      const ce = await claim(E, 0, null, 'E2E Pad E');
      check('5th controller claim is rejected when P1–P4 are full', ce.ok === false && /4|全部占用/.test(ce.error || ''), JSON.stringify(ce));

      const zeroButtons = new Array(17).fill(0);
      const pressA = new Array(17).fill(0);
      pressA[0] = 1;
      const st0 = (await api('GET', '/api/status')).json;
      const pad0 = st0.input_metrics?.gamepad_packets || 0;
      sendSlotted(B, slottedRecord(2, true, [0, -1, 0, 0], pressA, [0, 0]));
      await sleep(180);
      let st = (await api('GET', '/api/status')).json;
      const slots = st.gamepad_slots || [];
      check('slotted LUI1 packet drives P2 on the host and increments per-slot packets', (st.input_metrics?.gamepad_packets || 0) === pad0 + 1 && (slots[1]?.packets || 0) >= 1, `packets=${st.input_metrics?.gamepad_packets} slot2=${JSON.stringify(slots[1])}`);
      check('status lists slot owners, labels and active flags', slots.length === 4 && slots[0].occupied && slots[0].client_id === A.clientId && slots[1].client_id === B.clientId && /E2E DualSense B/.test(slots[1].label || '') && slots[1].active === true && slots[2].client_id === C.clientId && slots[3].client_id === D.clientId, JSON.stringify(slots.map((s) => ({ slot: s.slot, cli: s.client_id, label: s.label, active: s.active }))));

      const beforeSpoof = st.input_metrics?.gamepad_packets || 0;
      sendSlotted(B, slottedRecord(1, true, [0, 0, 0, 0], zeroButtons, [0, 0]));
      await sleep(200);
      st = (await api('GET', '/api/status')).json;
      check('client cannot spoof another player\'s gamepad slot', (st.input_metrics?.gamepad_packets || 0) === beforeSpoof, `packets=${st.input_metrics?.gamepad_packets} before=${beforeSpoof}`);

      // Disconnect B: only P2 is released; A/C/D keep P1/P3/P4 and E can now claim P2.
      B.ws.close();
      B.inWs.close();
      await waitUntil(async () => {
        const s = (await api('GET', '/api/status')).json?.gamepad_slots || [];
        return s[1] && s[1].occupied === false && s[0].occupied === true && s[2].occupied === true && s[3].occupied === true;
      }, 5000, 'B slot release without disturbing other players');
      const ce2 = await claim(E, 0, null, 'E2E Pad E');
      check('disconnect frees only that browser\'s slot and the waiting player claims P2', ce2.ok === true && ce2.slot === 2, JSON.stringify(ce2));
    } finally {
      for (const s of allSessions) {
        try { s.ws.close(); } catch (_) { /* ignore */ }
        try { s.inWs.close(); } catch (_) { /* ignore */ }
      }
      await sleep(250);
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

    // Per-game profile including ABR toggle, then reset to defaults for the launch test.
    const profPatch = await api('PATCH', `/api/games/${encodeURIComponent(created.id)}`, { body: { profile: { fps: 60, max_width: 1280, quality: 72, auto_bitrate: false } } });
    const pp = profPatch.json?.game?.profile;
    check('PATCH /api/games profile stores fps/width/quality/auto_bitrate', profPatch.status === 200 && pp?.fps === 60 && pp?.max_width === 1280 && pp?.quality === 72 && pp?.auto_bitrate === false, JSON.stringify(pp));
    const profClear = await api('PATCH', `/api/games/${encodeURIComponent(created.id)}`, { body: { profile: null } });
    check('PATCH /api/games profile:null clears per-game profile', profClear.status === 200 && profClear.json?.game?.profile === null);

    // Custom cover upload (raw image bytes) → 960×600 JPEG, then restore default.
    {
      const png = fs.readFileSync(path.join('web', 'icon-512.png'));
      const up = await fetch(base + `/api/games/${encodeURIComponent(created.id)}/cover`, {
        method: 'POST', headers: { 'x-luma-key': key, 'content-type': 'image/png' }, body: png,
      });
      const upJson = await up.json().catch(() => null);
      const newCover = upJson?.game?.cover;
      check('POST /api/games/{id}/cover uploads custom cover', up.status === 200 && upJson?.ok === true && typeof newCover === 'string' && newCover.startsWith('cover_') && newCover.endsWith('.jpg'), String(newCover));
      if (args['data-dir'] && newCover) {
        const p = path.join(path.resolve(args['data-dir']), 'covers', newCover);
        const ok = fs.existsSync(p) && fs.statSync(p).size > 1000;
        check('uploaded cover saved as JPEG in data-dir/covers', ok, `${p} (${fs.existsSync(p) ? fs.statSync(p).size : 0} bytes)`);
      }
      const got = await fetch(base + `/api/games/${encodeURIComponent(created.id)}/cover?key=${encodeURIComponent(key)}`);
      const gotBuf = Buffer.from(await got.arrayBuffer());
      check('GET cover returns uploaded JPEG', got.status === 200 && /image\/jpeg/.test(got.headers.get('content-type') || '') && gotBuf[0] === 0xff && gotBuf[1] === 0xd8, `${got.status} ${got.headers.get('content-type')} ${gotBuf.length} bytes`);
      const badUp = await fetch(base + `/api/games/${encodeURIComponent(created.id)}/cover`, {
        method: 'POST', headers: { 'x-luma-key': key, 'content-type': 'image/png' }, body: Buffer.from('not an image'),
      });
      check('POST cover rejects invalid image bytes', badUp.status === 400);
      const wrongMethodAuth = await fetch(base + `/api/games/${encodeURIComponent(created.id)}/cover`, {
        method: 'POST', headers: { 'content-type': 'image/png' }, body: png,
      });
      check('POST cover requires auth key', wrongMethodAuth.status === 401 || wrongMethodAuth.status === 403, `status=${wrongMethodAuth.status}`);
      const delCover = await api('DELETE', `/api/games/${encodeURIComponent(created.id)}/cover`);
      check('DELETE /api/games/{id}/cover restores default', delCover.status === 200 && delCover.json?.ok === true && !delCover.json?.game?.cover, `cover=${delCover.json?.game?.cover}`);
      if (args['data-dir'] && newCover) {
        const p = path.join(path.resolve(args['data-dir']), 'covers', newCover);
        check('custom cover file removed after restore', !fs.existsSync(p), p);
      }
    }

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

    // ---- pause on client disconnect / auto-resume / manual pause-resume ----
    {
      await waitUntil(async () => (await api('GET', '/api/status')).json?.clients === 0, 5000, 'no clients before pause test').catch(() => {});
      const wsUrl = base.replace(/^http/, 'ws') + `/api/ws?key=${encodeURIComponent(key)}`;
      const connectWs = async (suffix = '') => {
        const ws = new WebSocket(wsUrl + suffix);
        let hello = null;
        ws.onmessage = (ev) => {
          if (typeof ev.data !== 'string') return;
          try { const m = JSON.parse(ev.data); if (m.type === 'hello') hello = m; } catch (_) { /* ignore */ }
        };
        await waitUntil(() => hello, 6000, 'pause test ws hello');
        return { ws, hello };
      };

      const c1 = await connectWs();
      c1.ws.close();
      const paused1 = await waitUntil(async () => {
        const st = (await api('GET', '/api/status')).json;
        return st?.pause?.paused && st.pause.reason === 'client_disconnect' && st.pause.game_id === created.id ? st : null;
      }, 5000, 'auto pause on client disconnect');
      check('last controller disconnect pauses running game', paused1.pause.paused === true && paused1.pause.reason === 'client_disconnect' && paused1.pause.game_id === created.id && Array.isArray(paused1.pause.pids) && paused1.pause.pids.length >= 1, JSON.stringify(paused1.pause));
      const nonSuspended = gameNonSuspendedThreads(paused1.pause.pids[0]);
      check('paused game process is suspended in Windows', nonSuspended === '0', `nonSuspendedThreads=${nonSuspended || 'n/a'} pid=${paused1.pause.pids[0]}`);

      const c2 = await connectWs();
      const resumed1 = await waitUntil(async () => {
        const st = (await api('GET', '/api/status')).json;
        return st?.pause?.paused === false ? st : null;
      }, 5000, 'auto resume on controller reconnect');
      check('controller reconnect auto-resumes the game', resumed1.pause.paused === false && c2.hello?.pause?.paused === false, JSON.stringify(c2.hello?.pause));
      c2.ws.close();
      await waitUntil(async () => {
        const st = (await api('GET', '/api/status')).json;
        return st?.pause?.paused && st.pause.reason === 'client_disconnect' ? st : null;
      }, 5000, 'second auto pause after reconnect close');

      const resume = await api('POST', '/api/games/current/resume');
      check('POST /api/games/current/resume unfreezes the game', resume.status === 200 && resume.json?.ok === true && resume.json?.pause?.paused === false, JSON.stringify(resume.json?.pause));

      const manualPause = await api('POST', '/api/games/current/pause');
      check('POST /api/games/current/pause pauses manually', manualPause.status === 200 && manualPause.json?.ok === true && manualPause.json?.pause?.paused === true && manualPause.json?.pause?.reason === 'manual', JSON.stringify(manualPause.json?.pause));

      const spec = await connectWs('&spectate=1');
      await sleep(250);
      const stillPaused = (await api('GET', '/api/status')).json;
      check('spectator reconnect keeps a manual pause', stillPaused?.pause?.paused === true && stillPaused.pause.reason === 'manual', JSON.stringify(stillPaused?.pause));
      spec.ws.close();

      const resume2 = await api('POST', '/api/games/current/resume');
      check('resume clears manual pause', resume2.status === 200 && resume2.json?.ok === true && resume2.json?.pause?.paused === false, JSON.stringify(resume2.json?.pause));
    }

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

  // ---- PWA assets ----
  {
    const man = await fetch(base + '/manifest.webmanifest');
    const mj = await man.json().catch(() => null);
    check('manifest.webmanifest served', man.status === 200 && mj?.short_name === 'LumaPlay' && mj?.display === 'standalone' && Array.isArray(mj?.icons) && mj.icons.length >= 2, JSON.stringify(mj?.icons || null));
    const sw = await fetch(base + '/sw.js');
    const swText = await sw.text();
    const appJs = await (await fetch(base + '/assets/app.js')).text();
    check('sw.js served with service-worker scope', sw.status === 200 && /serviceWorker/.test(appJs) && /sw\.js/.test(appJs) && /caches\.open/.test(swText) && /url\.pathname\.startsWith\('\/api\/'\)/.test(swText) && sw.headers.get('service-worker-allowed') === '/', `${swText.length} bytes`);
    const icon = await fetch(base + '/icon-192.png');
    const ib = Buffer.from(await icon.arrayBuffer());
    check('PWA icons served', icon.status === 200 && ib.length > 1000 && ib[0] === 0x89 && ib.subarray(1, 4).toString('ascii') === 'PNG' && (await fetch(base + '/apple-touch-icon.png')).status === 200, `${ib.length} bytes`);
  }

  // ---- 120 FPS + ABR toggle & targets / host status ----
  {
    const baseline = (await api('GET', '/api/status')).json;
    const liveBase = baseline?.config || { fps: 60, max_width: 1920, quality: 85, auto_bitrate: true, encoder: 'auto' };
    const set = await api('POST', '/api/config', { body: { fps: 120, max_width: 1920, quality: 70, auto_bitrate: false } });
    const st = (await api('GET', '/api/status')).json;
    check('config accepts 120 FPS + ABR off', set.status === 200 && set.json?.config?.fps === 120 && set.json?.config?.auto_bitrate === false && st?.capture?.fps_limit === 120 && st?.capture?.auto_bitrate === false, JSON.stringify(st?.capture && { fps_limit: st.capture.fps_limit, auto_bitrate: st.capture.auto_bitrate }));
    const clamped = await api('POST', '/api/config', { body: { fps: 240 } });
    check('config clamps fps to 120', clamped.json?.config?.fps === 120, JSON.stringify(clamped.json?.config));
    const encSet = await api('POST', '/api/config', { body: { encoder: 'mft' } });
    const encSt = (await api('GET', '/api/status')).json;
    check(
      'config accepts encoder preference (mft)',
      encSet.status === 200 && encSet.json?.config?.encoder === 'mft' && encSt?.capture?.encoder_preference === 'mft' && typeof encSt?.capture?.encoder_backend === 'string' && typeof encSt?.capture?.zero_copy === 'boolean',
      JSON.stringify(encSt?.capture && { pref: encSt.capture.encoder_preference, backend: encSt.capture.encoder_backend, zero_copy: encSt.capture.zero_copy }),
    );
    const encBad = await api('POST', '/api/config', { body: { encoder: 'vulkan' } });
    check('config keeps encoder on unknown value', encBad.json?.config?.encoder === 'mft', JSON.stringify(encBad.json?.config));
    await api('POST', '/api/config', { body: { fps: liveBase.fps, max_width: liveBase.max_width, quality: liveBase.quality, auto_bitrate: liveBase.auto_bitrate, encoder: liveBase.encoder || 'auto' } });

    const targets = await api('GET', '/api/targets');
    const tj = targets.json;
    check('GET /api/targets lists monitors & windows', targets.status === 200 && tj?.ok === true && Array.isArray(tj.monitors) && tj.monitors.length >= 1 && Array.isArray(tj.windows) && !!tj.current?.kind, `monitors=${tj?.monitors?.length} windows=${tj?.windows?.length}`);

    const host = await api('GET', '/api/host/startup');
    check('GET /api/host/startup reports enabled & keep_awake', host.status === 200 && typeof host.json?.enabled === 'boolean' && typeof host.json?.keep_awake === 'boolean', JSON.stringify(host.json));
  }

  // ---- recording + instant replay ----
  // Keep one normal viewer connected: capture only produces frames while somebody is watching
  // (which is always true in practice, since recordings are triggered from the browser hub).
  let streamClient = null;
  let streamFrames = 0;
  {
    const status = await api('GET', '/api/recording');
    check('GET /api/recording returns status', status.status === 200 && status.json?.recording && Array.isArray(status.json?.items), JSON.stringify(status.json?.recording || null));
    streamClient = new WebSocket(base.replace(/^http/, 'ws') + `/api/ws?key=${encodeURIComponent(key)}`);
    streamClient.binaryType = 'arraybuffer';
    streamClient.onmessage = (ev) => {
      if (typeof ev.data === 'string') return;
      const buf = Buffer.from(ev.data);
      if (buf.length >= 4 && buf.subarray(0, 4).toString('ascii') === 'LMF1') streamFrames++;
    };
    await waitUntil(() => streamFrames > 0, 8000, 'viewer frames for recording').catch(() => {});
    check('viewer receives frames before recording', streamFrames > 0, `frames=${streamFrames}`);
    const start = await api('POST', '/api/recording/start');
    check('POST /api/recording/start begins recording', start.status === 200 && start.json?.recording?.recording === true, JSON.stringify(start.json?.recording || start.json));
    const active = await waitUntil(async () => {
      const r = (await api('GET', '/api/recording')).json?.recording;
      return r?.frames > 0 && r?.bytes > 0 ? r : null;
    }, 6000, 'recording frames').catch(() => null);
    check('recording receives H.264 frames', !!active && active.recording === true && active.bytes > 0 && active.frames > 0, JSON.stringify(active || null));
    await sleep(600);
    const stop = await api('POST', '/api/recording/stop');
    const savedName = stop.json?.recording?.last_saved;
    check('POST /api/recording/stop saves an fMP4 file', stop.status === 200 && !!savedName && savedName.endsWith('.mp4'), String(savedName));
    if (savedName) {
      const list = (await api('GET', '/api/recordings')).json;
      check('saved recording appears in /api/recordings', Array.isArray(list?.items) && list.items.some((x) => x.name === savedName));
      const file = base + `/api/recordings/${encodeURIComponent(savedName)}?key=${encodeURIComponent(key)}`;
      const res = await fetch(file);
      const buf = Buffer.from(await res.arrayBuffer());
      check('recording file is downloadable fMP4', res.status === 200 && /video\/mp4/.test(res.headers.get('content-type') || '') && buf.length > 1000 && buf.subarray(4, 8).toString('ascii') === 'ftyp' && buf.includes(Buffer.from('moov')) && buf.includes(Buffer.from('moof')), `${buf.length} bytes`);
      check('recording response advertises Accept-Ranges: bytes', res.headers.get('accept-ranges') === 'bytes', String(res.headers.get('accept-ranges')));
      // HTTP Range support for <video> seeking / progressive playback.
      {
        const r1 = await fetch(file, { headers: { Range: 'bytes=0-63' } });
        const b1 = Buffer.from(await r1.arrayBuffer());
        check('Range bytes=0-63 returns 206 with matching slice', r1.status === 206 && b1.length === 64 && b1.equals(buf.subarray(0, 64)) && r1.headers.get('content-range') === `bytes 0-63/${buf.length}` && r1.headers.get('content-length') === '64', `${r1.status} ${r1.headers.get('content-range')} len=${b1.length}`);
        const mid = Math.floor(buf.length / 2);
        const r2 = await fetch(file, { headers: { Range: `bytes=${mid}-` } });
        const b2 = Buffer.from(await r2.arrayBuffer());
        check('open-ended Range bytes=mid- returns tail', r2.status === 206 && b2.equals(buf.subarray(mid)) && r2.headers.get('content-range') === `bytes ${mid}-${buf.length - 1}/${buf.length}`, `${r2.status} ${r2.headers.get('content-range')} len=${b2.length}`);
        const r3 = await fetch(file, { headers: { Range: 'bytes=-128' } });
        const b3 = Buffer.from(await r3.arrayBuffer());
        check('suffix Range bytes=-128 returns last 128 bytes', r3.status === 206 && b3.length === 128 && b3.equals(buf.subarray(buf.length - 128)) && r3.headers.get('content-range') === `bytes ${buf.length - 128}-${buf.length - 1}/${buf.length}`, `${r3.status} ${r3.headers.get('content-range')}`);
        const r4 = await fetch(file, { headers: { Range: 'bytes=999999999-' } });
        const r4j = await r4.json().catch(() => null);
        check('unsatisfiable Range returns 416 with Content-Range', r4.status === 416 && r4.headers.get('content-range') === `bytes */${buf.length}` && r4.headers.get('accept-ranges') === 'bytes' && r4j?.ok === false, `${r4.status} ${r4.headers.get('content-range')}`);
        const r5 = await fetch(file, { headers: { Range: 'bytes=20-10' } });
        check('reversed Range returns 416', r5.status === 416, `status=${r5.status}`);
      }
      if (args['data-dir']) {
        const p = path.join(path.resolve(args['data-dir']), 'recordings', savedName);
        check('recording file written to data-dir/recordings', fs.existsSync(p), p);
      }
      const del = await api('DELETE', `/api/recordings/${encodeURIComponent(savedName)}`);
      check('DELETE /api/recordings removes file', del.status === 200 && del.json?.ok === true);
      const missing = await fetch(file);
      check('deleted recording returns 404', missing.status === 404);
    }
    let replay = null;
    for (let i = 0; i < 8 && !replay; i++) {
      const r = await api('POST', '/api/recording/replay');
      if (r.status === 200 && r.json?.name) replay = r.json;
      else await sleep(400);
    }
    check('POST /api/recording/replay saves recent 30s buffer', !!replay && replay.name.startsWith('replay_') && replay.name.endsWith('.mp4'), replay ? replay.name : 'no keyframe yet');
    if (replay) {
      const res = await fetch(base + `/api/recordings/${encodeURIComponent(replay.name)}?key=${encodeURIComponent(key)}`);
      const buf = Buffer.from(await res.arrayBuffer());
      check('replay file is playable fMP4', res.status === 200 && buf.length > 1000 && buf.subarray(4, 8).toString('ascii') === 'ftyp' && buf.includes(Buffer.from('moof')), `${buf.length} bytes`);
      await api('DELETE', `/api/recordings/${encodeURIComponent(replay.name)}`);
    }
  }

  // ---- Unicode text injection & clipboard (dry-run input counts only) ----
  {
    const before = (await api('GET', '/api/status')).json?.input_metrics || {};
    const sent = await api('POST', '/api/text', { body: { text: '你好 LumaPlay\n中文输入测试' } });
    const after = await waitUntil(async () => {
      const m = (await api('GET', '/api/status')).json?.input_metrics || {};
      return (m.input_events || 0) > (before.input_events || 0) ? m : null;
    }, 3000, 'text injection event').catch(() => null);
    check('POST /api/text injects Unicode text event', sent.status === 200 && sent.json?.ok === true && !!after && (after.keys_injected || 0) > (before.keys_injected || 0), `events ${before.input_events} -> ${after?.input_events} keys ${before.keys_injected} -> ${after?.keys_injected}`);

    const clip = await api('GET', '/api/clipboard');
    const clipOk = clip.status === 200 && typeof clip.json?.text === 'string';
    check('GET /api/clipboard endpoint responds', clipOk || (clip.status === 400 && clip.json?.ok === false), clipOk ? `${clip.json.text.length} chars` : JSON.stringify(clip.json));
    if (clipOk) {
      const marker = `LumaPlay E2E 剪贴板 ${Date.now()}`;
      const w = await api('POST', '/api/clipboard', { body: { text: marker } });
      const r = await api('GET', '/api/clipboard');
      const restored = await api('POST', '/api/clipboard', { body: { text: clip.json.text } });
      check('POST /api/clipboard round-trips Unicode text', w.status === 200 && r.json?.text === marker && restored.status === 200, `len=${marker.length}`);
    }
  }

  // ---- spectator mode + per-client registry / single disconnect ----
  {
    const before = (await api('GET', '/api/status')).json || {};
    const ws = new WebSocket(base.replace(/^http/, 'ws') + `/api/ws?key=${encodeURIComponent(key)}&spectate=1`);
    ws.binaryType = 'arraybuffer';
    let hello = null, gotInit = false, closeInfo = null, clientRow = null;
    ws.onmessage = (ev) => {
      if (typeof ev.data === 'string') {
        const m = JSON.parse(ev.data);
        if (m.type === 'hello') hello = m;
      } else {
        const buf = Buffer.from(ev.data);
        if (buf.length >= 4 && buf.subarray(0, 4).toString('ascii') === 'LMI1') gotInit = true;
      }
    };
    ws.onclose = (ev) => { closeInfo = { code: ev.code, reason: ev.reason }; };
    await waitUntil(() => hello, 4000, 'spectator hello').catch(() => {});
    const clients = (await api('GET', '/api/clients')).json;
    clientRow = (clients?.clients || []).find((c) => c.spectate === true);
    check('GET /api/clients lists connected spectator', clients?.ok === true && !!clientRow && typeof clientRow.ip === 'string' && typeof clientRow.connected_at_ms === 'number', JSON.stringify(clientRow || null));
    await waitUntil(() => gotInit, 5000, 'spectator receives stream init').catch(() => {});
    check('spectator receives video stream', gotInit === true && hello?.ok !== false);
    if (ws.readyState === WebSocket.OPEN) {
      const keyRec = Buffer.concat([Buffer.from([1, 1, 6]), Buffer.from('KeyW', 'ascii')]);
      ws.send(Buffer.concat([Buffer.from('LUI1', 'ascii'), keyRec]));
      ws.send(JSON.stringify({ type: 'input', kind: 'key', action: 'down', code: 'KeyW' }));
      ws.send(JSON.stringify({ type: 'config', fps: 15, max_width: 960, quality: 40, auto_bitrate: false }));
      await sleep(450);
    }
    const after = (await api('GET', '/api/status')).json || {};
    check('spectator cannot inject input or change config', (after.input_metrics?.input_events || 0) === (before.input_metrics?.input_events || 0) && after.config?.fps !== 15 && after.capture?.fps_limit !== 15, `events ${before.input_metrics?.input_events} -> ${after.input_metrics?.input_events}, fps ${after.config?.fps}`);
    if (clientRow) {
      const kick = await api('POST', `/api/clients/${clientRow.id}/disconnect`);
      await waitUntil(() => closeInfo, 3000, 'single client kick').catch(() => {});
      const listed = (await api('GET', '/api/clients')).json?.clients || [];
      check('POST /api/clients/{id}/disconnect kicks only that client', kick.status === 200 && closeInfo?.code === 4001 && !listed.some((c) => c.id === clientRow.id), JSON.stringify(closeInfo));
      const kickHist = await waitUntil(async () => {
        const c = (await api('GET', '/api/clients')).json;
        return (c?.history || []).find((r) => r.id === clientRow.id && r.end_reason === 'kicked') || null;
      }, 3000, 'kicked history record').catch(() => null);
      check('kicked client recorded in history with reason + close code', !!kickHist && kickHist.ws_close_code === 4001 && typeof kickHist.duration_ms === 'number' && kickHist.duration_ms >= 0, JSON.stringify(kickHist ? { id: kickHist.id, reason: kickHist.end_reason, code: kickHist.ws_close_code, dur: kickHist.duration_ms } : null));
    }
  }

  // ---- connection history, live client status, input channel linkage, reconnect churn ----
  {
    const openMain = async (tab) => {
      const ws = new WebSocket(base.replace(/^http/, 'ws') + `/api/ws?key=${encodeURIComponent(key)}&tab=${encodeURIComponent(tab)}`);
      ws.binaryType = 'arraybuffer';
      let hello = null;
      ws.onmessage = (ev) => {
        if (typeof ev.data === 'string') {
          try { const m = JSON.parse(ev.data); if (m.type === 'hello') hello = m; } catch (_) { /* ignore */ }
        }
      };
      await waitUntil(() => hello, 4000, `hello ${tab}`);
      return { ws, hello };
    };
    const tab = `e2e-hist-${Date.now()}`;
    const a = await openMain(tab);
    const idA = a.hello.client_id;
    check('hello carries server-assigned client_id', typeof idA === 'number' && idA > 0, `id=${idA}`);
    const inputUrl = base.replace(/^http/, 'ws') + `/api/input?key=${encodeURIComponent(key)}&client=${idA}&tab=${encodeURIComponent(tab)}`;
    const inA = new WebSocket(inputUrl);
    await new Promise((resolve, reject) => { inA.onopen = resolve; inA.onerror = () => reject(new Error('input open failed')); });
    await sleep(200);
    a.ws.send(JSON.stringify({ type: 'feedback', rtt: 12.5, fps: 60, targetFps: 60, bitrateMbps: 9.5, queue: 0, ageMs: 20, mode: 'webcodecs', autoBitrate: true, resync: false }));
    const keyRec = Buffer.concat([Buffer.from([1, 1, 6]), Buffer.from('KeyW', 'ascii')]);
    inA.send(Buffer.concat([Buffer.from('LUI1', 'ascii'), keyRec]));
    const live = await waitUntil(async () => {
      const c = (await api('GET', '/api/clients')).json;
      const row = (c?.clients || []).find((x) => x.id === idA);
      return row && row.input_connected && row.metrics && row.metrics.rtt_ms === 12.5 && row.input_packets >= 1 ? c : null;
    }, 3000, 'live client status with metrics + input').catch(() => null);
    const rowA = (live?.clients || []).find((x) => x.id === idA);
    check('GET /api/clients exposes live input channel + client telemetry', !!rowA && rowA.input_connected === true && rowA.metrics.rtt_ms === 12.5 && rowA.metrics.fps === 60 && rowA.metrics.bitrate_mbps === 9.5 && rowA.input_packets >= 1 && rowA.bytes_sent > 0 && typeof rowA.frames_sent === 'number', JSON.stringify(rowA ? { input: rowA.input_connected, metrics: rowA.metrics, frames: rowA.frames_sent, bytes: rowA.bytes_sent, inputPackets: rowA.input_packets } : null));
    check('GET /api/clients includes history array + summary', !!live && Array.isArray(live.history) && live.history.length >= 1 && !!live.summary && live.summary.online >= 1 && typeof live.summary.recent_abnormal === 'number', JSON.stringify(live?.summary || null));

    // A second input socket replaces the first; the stale socket closing late must not
    // mark the active channel down nor count as an input drop.
    const inB = new WebSocket(inputUrl);
    await new Promise((resolve, reject) => { inB.onopen = resolve; inB.onerror = () => reject(new Error('input B open failed')); });
    await sleep(150);
    inA.close();
    await sleep(300);
    const afterStale = (await api('GET', '/api/clients')).json;
    const rowStale = (afterStale?.clients || []).find((x) => x.id === idA);
    check('stale input socket close does not drop active channel or count a drop', !!rowStale && rowStale.input_connected === true && rowStale.input_drops === 0 && rowStale.input_connects === 2, JSON.stringify(rowStale ? { connected: rowStale.input_connected, drops: rowStale.input_drops, connects: rowStale.input_connects } : null));

    // Server heartbeat (protocol Ping + JSON keepalive every 5 s) must keep the session alive.
    await sleep(6200);
    check('connection survives > one heartbeat interval', a.ws.readyState === WebSocket.OPEN, `readyState=${a.ws.readyState}`);
    const livePing = (await api('GET', '/api/clients')).json;
    const rowPing = (livePing?.clients || []).find((x) => x.id === idA);
    check('client counters stay fresh during heartbeat wait', !!rowPing && rowPing.input_connected === true && rowPing.idle_ms < 10000 && rowPing.frames_sent > 0, JSON.stringify(rowPing ? { idle: rowPing.idle_ms, frames: rowPing.frames_sent, inputDrops: rowPing.input_drops } : null));

    inB.close();
    await sleep(150);
    a.ws.close(1000, 'e2e normal close');
    const hA = await waitUntil(async () => {
      const c = (await api('GET', '/api/clients')).json;
      return (c?.history || []).find((r) => r.id === idA && r.end_reason === 'client_close') || null;
    }, 3000, 'client_close history').catch(() => null);
    check('normal browser close recorded as client_close with counters', !!hA && hA.ws_close_code === 1000 && hA.frames_sent > 0 && hA.bytes_sent > 0 && hA.input_connects === 2 && hA.input_drops === 0 && hA.metrics && hA.metrics.rtt_ms === 12.5 && typeof hA.duration_ms === 'number', JSON.stringify(hA ? { reason: hA.end_reason, code: hA.ws_close_code, drops: hA.input_drops, connects: hA.input_connects, dur: hA.duration_ms, frames: hA.frames_sent, rtt: hA.metrics?.rtt_ms } : null));

    // Reconnect the same tab: new client id, reconnect_count >= 1; then send the browser's
    // own close report for the previous session and verify it attaches to history.
    const b = await openMain(tab);
    const idB = b.hello.client_id;
    const liveB = await waitUntil(async () => {
      const c = (await api('GET', '/api/clients')).json;
      const row = (c?.clients || []).find((x) => x.id === idB);
      return row && row.reconnect_count >= 1 ? c : null;
    }, 3000, 'reconnect count').catch(() => null);
    const rowB = (liveB?.clients || []).find((x) => x.id === idB);
    check('same tab reconnect creates new session flagged as reconnect', idB > idA && !!rowB && rowB.reconnect_count >= 1, JSON.stringify(rowB ? { id: idB, reconnects: rowB.reconnect_count } : null));
    b.ws.send(JSON.stringify({ type: 'client_report', session_id: idA, code: 1006, reason: 'e2e simulated drop', was_clean: false, at_ms: Date.now(), last_rx_age_ms: 7300, hidden: false, online: true, visibility: 'visible', effective_type: '4g' }));
    const repHist = await waitUntil(async () => {
      const c = (await api('GET', '/api/clients')).json;
      const rec = (c?.history || []).find((r) => r.id === idA);
      return rec && rec.client_report && rec.client_report.code === 1006 ? c : null;
    }, 3000, 'client_report attached to previous session').catch(() => null);
    const repRec = (repHist?.history || []).find((r) => r.id === idA);
    check('client-observed close report attaches to previous session history', !!repRec && repRec.client_report.was_clean === false && repRec.client_report.last_rx_age_ms === 7300 && repRec.client_report.effective_type === '4g', JSON.stringify(repRec?.client_report || null));

    // Raw TCP drop without a WebSocket Close frame -> abnormal classification.
    const rawTab = `raw-drop-${Date.now()}`;
    const port = Number(new URL(base).port || '80');
    const sock = await rawWsHold('127.0.0.1', port, `/api/ws?key=${encodeURIComponent(key)}&tab=${rawTab}`);
    const rawRow = await waitUntil(async () => {
      const c = (await api('GET', '/api/clients')).json;
      return (c?.clients || []).find((x) => x.tab_id === rawTab) || null;
    }, 3000, 'raw client registered');
    // Let the handshake finish so this tests a mid-session abrupt TCP drop rather than
    // a failed handshake write.
    await waitUntil(async () => {
      const c = (await api('GET', '/api/clients')).json;
      const row = (c?.clients || []).find((x) => x.id === rawRow.id);
      return row && row.frames_sent > 0 ? row : null;
    }, 3000, 'raw client streaming').catch(() => {});
    sock.destroy();
    const rawHist = await waitUntil(async () => {
      const c = (await api('GET', '/api/clients')).json;
      return (c?.history || []).find((r) => r.id === rawRow.id) || null;
    }, 4000, 'raw drop history').catch(() => null);
    check('abrupt TCP drop classified as abnormal reason', !!rawHist && ['connection_lost', 'read_error'].includes(rawHist.end_reason), JSON.stringify(rawHist ? { id: rawHist.id, reason: rawHist.end_reason, detail: rawHist.end_detail } : null));

    b.ws.close(1000, 'e2e done');
    await waitUntil(async () => {
      const c = (await api('GET', '/api/clients')).json;
      return (c?.clients || []).find((x) => x.id === idB) == null && (c?.history || []).find((r) => r.id === idB);
    }, 3000, 'second session closed').catch(() => {});

    // Rapid reconnect churn: 10 cycles in one tab must all finalize without leaking
    // online entries, and reconnect_count tracks the burst.
    const cycleIds = [];
    for (let i = 0; i < 10; i++) {
      const c = await openMain(`${tab}-churn`);
      cycleIds.push(c.hello.client_id);
      c.ws.close(1000, 'churn');
    }
    const churnDone = await waitUntil(async () => {
      const c = (await api('GET', '/api/clients')).json;
      const hist = c?.history || [];
      return cycleIds.every((id) => hist.some((r) => r.id === id)) ? c : null;
    }, 6000, 'churn histories').catch(() => null);
    const leaked = (churnDone?.clients || []).filter((x) => cycleIds.includes(x.id));
    const churnRecords = (churnDone?.history || []).filter((r) => cycleIds.includes(r.id));
    const maxReconnect = Math.max(0, ...churnRecords.map((r) => Number(r.reconnect_count) || 0));
    check('10 rapid reconnect cycles finalize without leaking online clients', !!churnDone && leaked.length === 0 && churnRecords.length === 10 && maxReconnect >= 2, `hist=${churnRecords.length} maxReconnect=${maxReconnect} leaked=${leaked.length}`);

    const clear = await api('POST', '/api/clients/history/clear');
    const afterClear = (await api('GET', '/api/clients')).json;
    check('POST /api/clients/history/clear empties history', clear.status === 200 && clear.json?.ok === true && Array.isArray(afterClear?.history) && afterClear.history.length === 0 && afterClear?.summary?.history_total === 0 && afterClear?.summary?.recent_disconnects === 0, JSON.stringify(afterClear?.summary || null));
  }

  try { streamClient?.close(); } catch {}
  await sleep(150);

  // ---- process-level audio stems: status, validation, gain/mute/reset ----
  {
    const unauth = await api('GET', '/api/audio', { auth: false });
    check('GET /api/audio requires pairing key', unauth.status === 401, `status=${unauth.status}`);
    const a = await api('GET', '/api/audio');
    const j = a.json || {};
    const ep = j.host_endpoint || {};
    const validMode = ['starting', 'process', 'endpoint'].includes(j.mode);
    check('GET /api/audio reports stem mixer state', a.status === 200 && j.ok === true && validMode && j.format === 's16le' && j.channels === 2 && (j.sample_rate === 48000 || j.sample_rate === 0) && typeof j.process_loopback === 'boolean' && typeof ep.muted === 'boolean' && typeof ep.volume === 'number' && Array.isArray(j.sources), JSON.stringify({ mode: j.mode, process: j.process_loopback, sr: j.sample_rate, ch: j.channels, host: ep, sources: (j.sources || []).length }));
    check('GET /api/audio exposes Opus encoder telemetry', j.opus_available === true && j.opus && j.opus.available === true && j.opus.bitrate_kbps === 96 && j.opus.frame_ms === 10 && typeof j.opus.packets === 'number' && typeof j.opus.bytes === 'number', JSON.stringify(j.opus || null));
    const empty = await api('POST', '/api/audio', { body: {} });
    check('POST /api/audio rejects body without target/gain', empty.status === 400 && empty.json?.ok === false && typeof empty.json?.error === 'string', JSON.stringify(empty.json));
    const unknown = await api('POST', '/api/audio', { body: { pid: 999999, gain: 0.5 } });
    check('POST /api/audio rejects unknown pid', unknown.status === 400 && unknown.json?.ok === false, JSON.stringify(unknown.json));
    const reset = await api('POST', '/api/audio', { body: { reset: true } });
    check('POST /api/audio reset returns ok state', reset.status === 200 && reset.json?.ok === true && Array.isArray(reset.json?.sources), JSON.stringify({ status: reset.status, sources: (reset.json?.sources || []).length }));
    const first = (j.sources || [])[0];
    if (first) {
      const shapeOk = typeof first.pid === 'number' && typeof first.name === 'string' && typeof first.gain === 'number' && typeof first.muted === 'boolean' && typeof first.alive === 'boolean' && typeof first.peak === 'number';
      check('audio source entry carries pid/name/gain/muted/alive/peak', shapeOk, JSON.stringify(first));
      const ctrl = await api('POST', '/api/audio', { body: { pid: first.pid, gain: 0.5, muted: true } });
      const row = (ctrl.json?.sources || []).find((s) => s.pid === first.pid);
      check('POST /api/audio sets per-process gain + mute', ctrl.status === 200 && !!row && Math.abs(row.gain - 0.5) < 1e-3 && row.muted === true, JSON.stringify(row || null));
      const back = await api('POST', '/api/audio', { body: { reset: true } });
      const row2 = (back.json?.sources || []).find((s) => s.pid === first.pid);
      check('POST /api/audio reset restores gain 1.0 + unmuted', back.status === 200 && (!row2 || (Math.abs(row2.gain - 1) < 1e-3 && row2.muted === false)), JSON.stringify(row2 || null));
    }
  }

  // ---- Wake-on-LAN: info, validation, real UDP magic packet on loopback ----
  {
    const unauth = await api('GET', '/api/wol', { auth: false });
    check('GET /api/wol requires pairing key', unauth.status === 401, `status=${unauth.status}`);
    const info = await api('GET', '/api/wol');
    const ij = info.json || {};
    check('GET /api/wol reports adapters and defaults', info.status === 200 && ij.ok === true && ij.default_port === 9 && ij.default_broadcast === '255.255.255.255' && Array.isArray(ij.adapters), JSON.stringify({ adapters: (ij.adapters || []).length, last: ij.last }));
    const adapterShape = (ij.adapters || []).every((ad) => typeof ad.mac === 'string' && /^([0-9A-F]{2}:){5}[0-9A-F]{2}$/.test(ad.mac) && Array.isArray(ad.ipv4) && Array.isArray(ad.broadcast) && Array.isArray(ad.gateway));
    check('WoL adapters carry MAC/IPv4/broadcast/gateway', adapterShape, JSON.stringify((ij.adapters || [])[0] || null));
    const badMac = await api('POST', '/api/wol', { body: { mac: 'not-a-mac' } });
    check('POST /api/wol rejects invalid MAC', badMac.status === 400 && badMac.json?.ok === false && typeof badMac.json?.error === 'string', JSON.stringify(badMac.json));
    const badBcast = await api('POST', '/api/wol', { body: { mac: 'AA:BB:CC:DD:EE:FF', broadcast: '300.1.1.1' } });
    check('POST /api/wol rejects invalid broadcast', badBcast.status === 400 && badBcast.json?.ok === false, JSON.stringify(badBcast.json));
    const badPw = await api('POST', '/api/wol', { body: { mac: 'AA:BB:CC:DD:EE:FF', password: '1234' } });
    check('POST /api/wol rejects invalid SecureOn password', badPw.status === 400 && badPw.json?.ok === false, JSON.stringify(badPw.json));

    const listener = dgram.createSocket('udp4');
    const got = new Promise((resolve) => {
      const timer = setTimeout(() => resolve(null), 2500);
      listener.on('message', (msg) => { clearTimeout(timer); resolve(msg); });
    });
    await new Promise((resolve) => listener.bind(0, '127.0.0.1', resolve));
    const udpPort = listener.address().port;
    const send = await api('POST', '/api/wol', { body: { mac: 'AA:BB:CC:DD:EE:FF', broadcast: '127.0.0.1', port: udpPort, password: 'A1B2C3D4', repeat: 1 } });
    const pkt = await got;
    try { listener.close(); } catch {}
    const expectedMac = Buffer.from('AABBCCDDEEFF', 'hex');
    let payloadOk = !!pkt && pkt.length === 106 && pkt.subarray(0, 6).every((b) => b === 0xFF);
    if (payloadOk) {
      for (let i = 0; i < 16; i++) {
        if (!pkt.subarray(6 + i * 6, 12 + i * 6).equals(expectedMac)) { payloadOk = false; break; }
      }
      if (!pkt.subarray(102).equals(Buffer.from('A1B2C3D4', 'hex'))) payloadOk = false;
    }
    check('POST /api/wol sends valid 106-byte SecureOn magic packet over UDP', send.status === 200 && send.json?.ok === true && send.json?.packets_sent === 1 && send.json?.packet_bytes === 106 && send.json?.secure_on === true && payloadOk, JSON.stringify({ pktLen: pkt?.length || 0, resp: send.json }));
    const info2 = await api('GET', '/api/wol');
    const last = info2.json?.last;
    check('GET /api/wol remembers last wake target', last && last.mac === 'AA:BB:CC:DD:EE:FF' && last.port === udpPort && last.secure_on === true && typeof last.at_ms === 'number', JSON.stringify(last || null));
  }

  // ---- pairing code rotation (last: changes the host's code) ----
  {
    const oldKey = key;
    const rot = await api('POST', '/api/pairing/rotate');
    const nk = rot.json?.key;
    check('POST /api/pairing/rotate issues a new code + URL', rot.status === 200 && !!nk && nk !== oldKey && nk.length === 6 && /key=/.test(rot.json?.url || ''), `${oldKey} -> ${nk}`);
    const oldRes = await fetch(base + `/api/connect?key=${encodeURIComponent(oldKey)}`);
    const newRes = await fetch(base + `/api/connect?key=${encodeURIComponent(nk || '')}`);
    check('old pairing code is rejected after rotation', oldRes.status === 401 && newRes.status === 200, `old=${oldRes.status} new=${newRes.status}`);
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