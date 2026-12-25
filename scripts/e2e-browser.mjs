#!/usr/bin/env node
// End-to-end browser check for LumaPlay using the Chrome DevTools Protocol.
// It drives a headless Chromium-based browser (Edge/Chrome) against a running
// LumaPlay host, verifying: page load, WebSocket streaming first frame, fake
// gamepad forwarding, desktop-mouse mode, keyboard/mouse injection counters
// (host must run with LUMAPLAY_DRY_RUN_INPUT=1), settings panel and screenshots.
//
// Usage:
//   node scripts/e2e-browser.mjs --url "http://127.0.0.1:18765/?key=CODE" \
//        --shot target/ui-shots/web-stream.png [--browser <path to msedge/chrome>]
//
// Options: --profile <dir> (default target/e2e-browser-profile), --debug-port 9333,
//          --no-fail (always exit 0), --panel-shot <path>.

import { spawn } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import process from 'node:process';

function parseArgs(argv) {
  const out = { debugPort: 9333, profile: 'target/e2e-browser-profile', shot: 'target/ui-shots/web-stream.png' };
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (!a.startsWith('--')) continue;
    const key = a.slice(2);
    const next = argv[i + 1];
    if (key === 'no-fail') { out.noFail = true; continue; }
    if (key === 'audio-fallback') { out.audioFallback = true; continue; }
    if (next !== undefined && !next.startsWith('--')) { out[key] = next; i++; }
  }
  return out;
}

const args = parseArgs(process.argv.slice(2));
if (!args.url) {
  console.error('missing --url');
  process.exit(2);
}
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const browserPath = args.browser || process.env.LUMAPLAY_BROWSER ||
  ['C:\\Program Files (x86)\\Microsoft\\Edge\\Application\\msedge.exe',
   'C:\\Program Files\\Microsoft\\Edge\\Application\\msedge.exe',
   'C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe',
   'C:\\Program Files (x86)\\Google\\Chrome\\Application\\chrome.exe'].find((p) => fs.existsSync(p));
if (!browserPath) {
  console.error('No Edge/Chrome found; pass --browser <path>');
  process.exit(2);
}

const profileDir = path.resolve(args.profile);
fs.mkdirSync(profileDir, { recursive: true });
const shotPath = path.resolve(args.shot);
fs.mkdirSync(path.dirname(shotPath), { recursive: true });

const targetUrl = new URL(args.url);
const apiBase = targetUrl.origin;
const pairingKey = targetUrl.searchParams.get('key') || '';

const results = [];
const jsErrors = [];
function check(name, ok, detail = '') {
  results.push({ name, ok: !!ok, detail });
  console.log(`${ok ? 'PASS' : 'FAIL'}  ${name}${detail ? '  — ' + detail : ''}`);
}

let browser;
let ws;
let lastId = 0;
const pending = new Map();
const listeners = new Map();

function send(method, params = {}) {
  const id = ++lastId;
  return new Promise((resolve, reject) => {
    pending.set(id, { resolve, reject, method });
    ws.send(JSON.stringify({ id, method, params }));
  });
}
function on(event, fn) {
  if (!listeners.has(event)) listeners.set(event, []);
  listeners.get(event).push(fn);
}
async function evaluate(expression) {
  const res = await send('Runtime.evaluate', { expression, returnByValue: true, awaitPromise: true });
  if (res.exceptionDetails) {
    throw new Error(`evaluate failed: ${res.exceptionDetails.text} ${res.exceptionDetails.exception?.description || ''}`);
  }
  return res.result?.value;
}
async function waitFor(fn, timeoutMs = 15000, label = 'condition') {
  const start = Date.now();
  let last;
  while (Date.now() - start < timeoutMs) {
    try {
      last = await fn();
      if (last) return last;
    } catch (e) {
      last = String(e);
    }
    await sleep(120);
  }
  throw new Error(`timeout waiting for ${label} (last=${JSON.stringify(last)})`);
}
async function apiStatus() {
  const res = await fetch(`${apiBase}/api/status?key=${encodeURIComponent(pairingKey)}`);
  if (!res.ok) throw new Error(`status ${res.status}`);
  return res.json();
}
async function clickSelector(selector) {
  const rect = await evaluate(`(() => {
    const el = document.querySelector(${JSON.stringify(selector)});
    if (!el) return null;
    const r = el.getBoundingClientRect();
    return { x: r.left + r.width / 2, y: r.top + r.height / 2, w: r.width, h: r.height, hidden: el.hidden };
  })()`);
  if (!rect || rect.w <= 0 || rect.h <= 0) throw new Error(`selector not clickable: ${selector}`);
  await send('Input.dispatchMouseEvent', { type: 'mouseMoved', x: rect.x, y: rect.y });
  await send('Input.dispatchMouseEvent', { type: 'mousePressed', x: rect.x, y: rect.y, button: 'left', clickCount: 1 });
  await send('Input.dispatchMouseEvent', { type: 'mouseReleased', x: rect.x, y: rect.y, button: 'left', clickCount: 1 });
  return rect;
}
async function captureShot(file) {
  const res = await send('Page.captureScreenshot', { format: 'png' });
  fs.writeFileSync(file, Buffer.from(res.data, 'base64'));
}

async function main() {
  const debugPort = Number(args.debugPort);
  fs.rmSync(profileDir, { recursive: true, force: true });
  browser = spawn(browserPath, [
    '--headless=new', '--disable-gpu', '--hide-scrollbars', '--no-first-run', '--no-default-browser-check',
    '--disable-background-timer-throttling', '--disable-renderer-backgrounding', '--disable-backgrounding-occluded-windows',
    '--autoplay-policy=no-user-gesture-required',
    `--remote-debugging-port=${debugPort}`, `--user-data-dir=${profileDir}`,
    '--window-size=1440,900', 'about:blank',
  ], { stdio: 'ignore', windowsHide: true });

  let version;
  for (let i = 0; i < 80; i++) {
    try {
      const r = await fetch(`http://127.0.0.1:${debugPort}/json/version`);
      if (r.ok) { version = await r.json(); break; }
    } catch (_) { /* retry */ }
    await sleep(150);
  }
  if (!version) throw new Error('browser DevTools endpoint did not start');
  console.log('browser:', version.Browser);

  const targetRes = await fetch(`http://127.0.0.1:${debugPort}/json/new?about:blank`, { method: 'PUT' });
  const target = await targetRes.json();
  ws = new WebSocket(target.webSocketDebuggerUrl);
  await new Promise((resolve, reject) => { ws.onopen = resolve; ws.onerror = (e) => reject(new Error('ws error: ' + e.message)); });
  ws.onmessage = (ev) => {
    const msg = JSON.parse(ev.data);
    if (msg.id && pending.has(msg.id)) {
      const p = pending.get(msg.id);
      pending.delete(msg.id);
      if (msg.error) p.reject(new Error(`${p.method}: ${msg.error.message}`));
      else p.resolve(msg.result);
    } else if (msg.method) {
      for (const fn of listeners.get(msg.method) || []) fn(msg.params);
    }
  };

  await send('Page.enable');
  await send('Runtime.enable');
  await send('Log.enable');
  await send('Emulation.setDeviceMetricsOverride', { width: 1440, height: 900, deviceScaleFactor: 1, mobile: false });

  on('Runtime.exceptionThrown', (p) => {
    jsErrors.push(p.exceptionDetails?.exception?.description || p.exceptionDetails?.text || 'exception');
  });
  on('Runtime.consoleAPICalled', (p) => {
    if (p.type === 'error') jsErrors.push('console.error: ' + p.args.map((a) => a.value ?? a.description ?? '').join(' '));
  });
  on('Log.entryAdded', (p) => {
    if (p.entry?.level === 'error') jsErrors.push('log: ' + p.entry.text + (p.entry.url ? ' @ ' + p.entry.url : ''));
  });

  // Fake a standard gamepad before any page script runs.
  await send('Page.addScriptToEvaluateOnNewDocument', {
    source: `(() => {
      window.__fakePad = {
        connected: true, id: 'Fake Xbox 360 Controller (STANDARD GAMEPAD)', index: 0, mapping: 'standard',
        timestamp: performance.now(), axes: [0, 0, 0, 0],
        buttons: Array.from({ length: 17 }, () => ({ pressed: false, value: 0 })),
      };
      const getPads = () => [window.__fakePad];
      try { Object.defineProperty(navigator, 'getGamepads', { value: getPads, configurable: true }); } catch (_) {}
    })();`,
  });

  // Optional: simulate a plain HTTP LAN origin (not a secure context) by hiding
  // AudioWorklet from page scripts, forcing the ScriptProcessor PCM fallback.
  if (args.audioFallback) {
    await send('Page.addScriptToEvaluateOnNewDocument', {
      source: `(() => {
        try { Object.defineProperty(window, 'AudioWorkletNode', { value: undefined, configurable: true }); }
        catch (_) { try { window.AudioWorkletNode = undefined; } catch (_) {} }
      })();`,
    });
  }

  await send('Page.navigate', { url: args.url });
  const loaded = await waitFor(async () => {
    const s = await evaluate(`(() => document.querySelector('#screen-stream') && !document.querySelector('#screen-stream').hidden && document.body.classList.contains('has-frame'))()`);
    return s ? true : false;
  }, 20000, 'first streamed frame');
  check('WebSocket stream shows first frame', loaded);

  // The gamepad poller runs on requestAnimationFrame, so give it a beat to notice the fake pad.
  await waitFor(async () => {
    const t = await evaluate(`document.querySelector('#gamepad-label')?.textContent || ''`);
    return /^手柄 · /.test(t);
  }, 5000, 'fake gamepad reflected in UI');

  const ui = await evaluate(`(() => {
    const c = document.querySelector('#stream-canvas');
    const t = (id) => document.querySelector(id)?.textContent?.trim();
    return {
      canvasW: c.width, canvasH: c.height,
      target: t('#target-name'), conn: t('#conn-label'),
      gamepad: t('#gamepad-label'), overlayHidden: document.querySelector('#control-overlay').hidden,
      overlayMiniVisible: !document.querySelector('#control-overlay').hidden && document.querySelector('#overlay-mini').getBoundingClientRect().width > 0,
      statusHidden: getComputedStyle(document.querySelector('#stage-status')).opacity === '0' || document.querySelector('#stage-status').hidden,
      title: document.title,
    };
  })()`);
  console.log('ui state:', JSON.stringify(ui));
  check('canvas has decoded frame dimensions', ui.canvasW > 0 && ui.canvasH > 0, `${ui.canvasW}x${ui.canvasH}`);
  check('HUD shows target and connected', !!ui.target && ui.target !== '—' && !!ui.conn, `target=${ui.target} conn=${ui.conn}`);
  check('fake gamepad detected in browser UI', /手柄|Xbox|Fake/i.test(ui.gamepad || '') && !/未检测到/.test(ui.gamepad || ''), ui.gamepad);

  // Audio pipeline: when the host reports a WASAPI loopback endpoint, the browser must
  // initialize the AudioWorklet player (or the ScriptProcessor fallback) and show the
  // audio control + independent browser volume slider in the dock.
  await sleep(650);
  const audioUi = await evaluate(`(() => {
    const m = window.__lumaMetrics ? window.__lumaMetrics() : null;
    const vol = document.querySelector('#audio-volume');
    return {
      audio: m ? m.audio : null,
      label: document.querySelector('#audio-label')?.textContent?.trim() || '',
      dockVisible: !!document.querySelector('#btn-audio') && document.querySelector('#btn-audio').getBoundingClientRect().width > 0,
      sliderVisible: !!vol && vol.getBoundingClientRect().width > 0,
      sliderValue: vol ? vol.value : null,
      sliderLabel: document.querySelector('#audio-volume-val')?.textContent?.trim() || '',
    };
  })()`);
  console.log('audio state:', JSON.stringify(audioUi));
  check('browser volume slider shown in dock', audioUi.sliderVisible && audioUi.sliderValue === '100' && audioUi.audio?.volume === 100, `value=${audioUi.sliderValue} label=${audioUi.sliderLabel}`);
  if (audioUi.audio && audioUi.audio.available) {
    const expectedEngine = args.audioFallback ? 'script' : 'worklet';
    check(`audio pipeline initialized (${expectedEngine})`, audioUi.dockVisible && audioUi.audio.engine === expectedEngine && audioUi.audio.contextState === 'running' && audioUi.audio.sampleRate > 0 && !audioUi.audio.initFailed, `${audioUi.label} engine=${audioUi.audio.engine} ${audioUi.audio.sampleRate}Hz ${audioUi.audio.contextState}`);
    const played0 = audioUi.audio.playedFrames;
    let played1 = played0;
    try {
      await waitFor(async () => {
        played1 = await evaluate(`window.__lumaMetrics().audio.playedFrames`);
        return played1 > played0;
      }, 4000, 'audio playback frames');
    } catch (_) { /* reported by the check below */ }
    check('audio PCM playback advances', played1 > played0, `${played0} → ${played1} frames`);
    // Browser volume slider must change only the local GainNode, not host volume.
    await evaluate(`(() => { const el = document.querySelector('#audio-volume'); el.value = '50'; el.dispatchEvent(new Event('input', { bubbles: true })); })()`);
    await sleep(280);
    const vol = await evaluate(`(() => ({ volume: window.__lumaMetrics().audio.volume, gain: window.__lumaMetrics().audio.gain, label: document.querySelector('#audio-volume-val')?.textContent?.trim() || '', saved: localStorage.getItem('lumaplay.audioVolume.v1') }))()`);
    check('browser volume slider drives local GainNode', vol.volume === 50 && Math.abs(vol.gain - 0.5) < 0.08 && vol.label === '50%' && vol.saved === '50', JSON.stringify(vol));
    await clickSelector('#btn-audio');
    await sleep(280);
    const muted = await evaluate(`({ label: document.querySelector('#audio-label')?.textContent?.trim(), muted: window.__lumaMetrics().audio.muted, volume: window.__lumaMetrics().audio.volume, gain: window.__lumaMetrics().audio.gain })`);
    await clickSelector('#btn-audio');
    await sleep(280);
    const unmuted = await evaluate(`({ label: document.querySelector('#audio-label')?.textContent?.trim(), muted: window.__lumaMetrics().audio.muted, volume: window.__lumaMetrics().audio.volume, gain: window.__lumaMetrics().audio.gain })`);
    check('audio mute button toggles independently of browser volume', muted.muted === true && Math.abs(muted.gain) < 0.06 && muted.volume === 50 && unmuted.muted === false && unmuted.volume === 50 && Math.abs(unmuted.gain - 0.5) < 0.08 && /静音/.test(muted.label) && !/静音/.test(unmuted.label), `${JSON.stringify(muted)} → ${JSON.stringify(unmuted)}`);
    // Restore default so screenshots show 100%.
    await evaluate(`(() => { const el = document.querySelector('#audio-volume'); el.value = '100'; el.dispatchEvent(new Event('input', { bubbles: true })); })()`);
    await sleep(220);
  } else {
    check('audio control shown when host audio unavailable', audioUi.dockVisible && audioUi.sliderVisible && !audioUi.audio.initFailed && /无音频|音频不可用/.test(audioUi.label), audioUi.label);
  }

  await captureShot(shotPath);
  console.log('saved screenshot:', shotPath);

  const before = await apiStatus();
  check('status reports input_metrics', !!before.input_metrics, JSON.stringify(before.input_metrics));

  // Gamepad change should produce packets on the host.
  await evaluate(`(() => {
    const p = window.__fakePad;
    p.axes[0] = 0.85; p.axes[1] = -0.4;
    p.buttons[0] = { pressed: true, value: 1 };
    p.buttons[6] = { pressed: true, value: 0.6 };
    p.buttons[7] = { pressed: false, value: 0.25 };
  })()`);
  // Headless rendering can run requestAnimationFrame slowly, so poll for the packet.
  let padDelta = 0;
  try {
    await waitFor(async () => {
      const st = await apiStatus();
      padDelta = (st.input_metrics?.gamepad_packets || 0) - (before.input_metrics?.gamepad_packets || 0);
      return padDelta > 0;
    }, 5000, 'gamepad packets forwarded to host');
  } catch (_) { /* reported by the check below */ }
  const afterPad = await apiStatus();
  padDelta = (afterPad.input_metrics?.gamepad_packets || 0) - (before.input_metrics?.gamepad_packets || 0);
  check('gamepad state is forwarded to host', padDelta > 0, `packets +${padDelta}`);

  // Switch to desktop mouse mode and enable control without pointer lock.
  await clickSelector('[data-mode="desktop"]');
  await sleep(150);
  await clickSelector('#overlay-mini');
  await sleep(250);
  const ctrl = await evaluate(`({ active: document.body.classList.contains('control-active'), label: document.querySelector('#control-label').textContent.trim(), mode: [...document.querySelectorAll('#mouse-mode button')].find(b => b.classList.contains('active'))?.dataset.mode, overlayHidden: document.querySelector('#control-overlay').hidden })`);
  console.log('control state:', JSON.stringify(ctrl));
  check('desktop mouse mode enables control', ctrl.active && ctrl.mode === 'desktop', JSON.stringify(ctrl));

  const metricsBefore = (await apiStatus()).input_metrics;
  // Keyboard: keydown + keyup for KeyW.
  await send('Input.dispatchKeyEvent', { type: 'rawKeyDown', key: 'w', code: 'KeyW', windowsVirtualKeyCode: 87, nativeVirtualKeyCode: 87 });
  await sleep(60);
  await send('Input.dispatchKeyEvent', { type: 'keyUp', key: 'w', code: 'KeyW', windowsVirtualKeyCode: 87, nativeVirtualKeyCode: 87 });
  await sleep(120);
  // Mouse: absolute move, button down/up, wheel, relative move.
  const canvasRect = await evaluate(`(() => { const r = document.querySelector('#stream-canvas').getBoundingClientRect(); return { x: r.left, y: r.top, w: r.width, h: r.height }; })()`);
  const cx = canvasRect.x + canvasRect.w * 0.5;
  const cy = canvasRect.y + canvasRect.h * 0.5;
  await send('Input.dispatchMouseEvent', { type: 'mouseMoved', x: canvasRect.x + canvasRect.w * 0.25, y: canvasRect.y + canvasRect.h * 0.3, buttons: 0 });
  await sleep(60);
  await send('Input.dispatchMouseEvent', { type: 'mouseMoved', x: cx, y: cy, buttons: 0 });
  await sleep(60);
  await send('Input.dispatchMouseEvent', { type: 'mousePressed', x: cx, y: cy, button: 'left', buttons: 1, clickCount: 1 });
  await sleep(60);
  await send('Input.dispatchMouseEvent', { type: 'mouseReleased', x: cx, y: cy, button: 'left', buttons: 0, clickCount: 1 });
  await sleep(60);
  await send('Input.dispatchMouseEvent', { type: 'mouseWheel', x: cx, y: cy, deltaX: 0, deltaY: -120 });
  await sleep(250);
  const metricsAfter = (await apiStatus()).input_metrics;
  const keyDelta = (metricsAfter.keys_injected || 0) - (metricsBefore.keys_injected || 0);
  const mouseDelta = (metricsAfter.mouse_injected || 0) - (metricsBefore.mouse_injected || 0);
  const binaryDelta = (metricsAfter.binary_packets || 0) - (metricsBefore.binary_packets || 0);
  check('keyboard events injected on host', keyDelta >= 2, `keys +${keyDelta}`);
  check('mouse events injected on host', mouseDelta >= 2, `mouse +${mouseDelta}`);
  const inputClient = await evaluate(`window.__lumaMetrics().input`);
  check('browser uses dedicated binary input channel', inputClient.transport === 'binary' && inputClient.binaryPackets > 0 && binaryDelta > 0, `transport=${inputClient.transport} packets=${inputClient.binaryPackets} records=${inputClient.binaryRecords} hostBinary+${binaryDelta}`);

  // Release and verify control toggle off.
  await clickSelector('#btn-control');
  await sleep(200);
  const ctrlOff = await evaluate(`({ active: document.body.classList.contains('control-active'), label: document.querySelector('#control-label').textContent.trim() })`);
  check('control can be turned off from dock', !ctrlOff.active, JSON.stringify(ctrlOff));

  // Settings panel + screenshot.
  await clickSelector('#btn-settings');
  await sleep(300);
  const panel = await evaluate(`(() => {
    const p = document.querySelector('#panel-settings');
    const cs = getComputedStyle(p); const r = p.getBoundingClientRect();
    const top = document.elementFromPoint(r.left + r.width / 2, r.top + 30);
    return { hidden: p.hidden, visible: r.width > 0, rect: [r.x, r.y, r.width, r.height], opacity: cs.opacity, display: cs.display, zIndex: cs.zIndex, transform: cs.transform, animation: cs.animationName, topEl: top ? (top.id || top.className) : null, anims: document.getAnimations().map(a => [a.animationName, a.playState, Math.round(a.currentTime || 0)]), label: p.querySelector('#val-width')?.textContent, fps: p.querySelector('#val-fps')?.textContent, quality: p.querySelector('#val-quality')?.textContent };
  })()`);
  check('quality panel opens', !panel.hidden && panel.visible, `rect=${JSON.stringify(panel.rect)} opacity=${panel.opacity} display=${panel.display} anim=${panel.animation} topEl=${panel.topEl} anims=${JSON.stringify(panel.anims)}`);
  if (args['panel-shot']) {
    await sleep(400);
    await evaluate(`(() => { try { document.getAnimations().forEach(a => a.finish()); } catch (_) {} })()`);
    await sleep(150);
    const ps = path.resolve(args['panel-shot']);
    fs.mkdirSync(path.dirname(ps), { recursive: true });
    await captureShot(ps);
    console.log('saved screenshot:', ps);
  }
  await clickSelector('[data-close-panel]');
  await sleep(200);

  // Help panel.
  await clickSelector('#btn-help');
  await sleep(250);
  const help = await evaluate(`(() => { const p = document.querySelector('#panel-help'); return { hidden: p.hidden, backend: document.querySelector('#help-backend-label')?.textContent, rows: document.querySelectorAll('#mapping-grid > *').length }; })()`);
  check('help panel opens with mapping info', !help.hidden && help.rows > 0, JSON.stringify(help));
  await clickSelector('#panel-help [data-close-panel]');
  await sleep(150);

  // Prepare a throw-away library entry so the hub editor/cover flow can be exercised.
  let cfgGameId = null;
  let cfgCreated = false;
  const cfgFixture = path.resolve(args.fixtureDir || 'target/e2e-fixtures', 'LumaPlayTestGame.exe');
  if (fs.existsSync(cfgFixture)) {
    const add = await fetch(`${apiBase}/api/games`, {
      method: 'POST', headers: { 'x-luma-key': pairingKey, 'content-type': 'application/json' },
      body: JSON.stringify({ path: cfgFixture, name: 'HubConfig E2E' }),
    });
    const j = await add.json().catch(() => null);
    if (j?.game?.id) {
      cfgGameId = j.game.id;
      cfgCreated = j.added === true;
      if (!cfgCreated) {
        await fetch(`${apiBase}/api/games/${encodeURIComponent(cfgGameId)}`, {
          method: 'PATCH', headers: { 'x-luma-key': pairingKey, 'content-type': 'application/json' },
          body: JSON.stringify({ name: 'HubConfig E2E', args: '', profile: null }),
        });
      }
    }
  }

  // Host hub panel: library, targets, recording, host controls, clients, text, gamepad tune.
  await clickSelector('#btn-hub');
  await sleep(300);
  const hub = await waitFor(async () => {
    const v = await evaluate(`(() => {
      const p = document.querySelector('#panel-hub');
      const r = p.getBoundingClientRect();
      return {
        hidden: p.hidden, rect: [r.x, r.y, r.width, r.height],
        targets: document.querySelectorAll('#hub-targets .hub-target').length,
        host: document.querySelector('#hub-host-state')?.textContent || '',
        clients: document.querySelector('#hub-client-count')?.textContent || '',
        rec: document.querySelector('#hub-rec-status')?.textContent || '',
        gamesHtml: document.querySelector('#hub-games')?.innerHTML.length || 0,
        hasRecStart: !!document.querySelector('#hub-rec-start'),
        hasStartup: !!document.querySelector('#hub-startup-btn'),
        hasGp: !!document.querySelector('#hub-gp-dz'),
      };
    })()`);
    return v.targets > 0 && /开机自启/.test(v.host) ? v : null;
  }, 5000, 'hub panel populated');
  check('hub panel opens and loads targets/host/clients/recording', !hub.hidden && hub.rect[2] > 300 && hub.targets > 0 && hub.hasRecStart && hub.hasStartup && hub.hasGp && hub.clients.length > 0 && hub.rec.length > 0 && hub.gamesHtml > 0, JSON.stringify(hub));
  const clientStatus = await waitFor(async () => {
    const v = await evaluate(`(() => {
      const txt = document.querySelector('#hub-clients')?.textContent || '';
      const sum = document.querySelector('#hub-client-summary')?.textContent || '';
      const panel = document.querySelector('#panel-hub')?.textContent || '';
      return {
        txt, sum,
        hasHistoryTitle: /连接记录（含断开原因）/.test(panel),
        hasHistoryBox: !!document.querySelector('#hub-client-history'),
        hasClear: !!document.querySelector('[data-hub="clients-history-clear"]'),
      };
    })()`);
    return /输入通道正常/.test(v.txt) && /RTT/.test(v.txt) && /已连接/.test(v.txt) && /近 10 分钟断开/.test(v.sum) && v.hasHistoryTitle && v.hasHistoryBox && v.hasClear ? v : null;
  }, 6000, 'hub live client status + history section').catch(() => null);
  check('hub shows live input channel / telemetry + connection history section', !!clientStatus, JSON.stringify(clientStatus));
  const gp = await evaluate(`(() => {
    const inp = document.querySelector('#hub-gp-dz');
    inp.value = '0.2'; inp.dispatchEvent(new Event('input', { bubbles: true }));
    const t = window.__lumaMetrics().gamepadTune;
    const saved = JSON.parse(localStorage.getItem('lumaplay.gamepad.v1') || 'null');
    const out = { tune: t, saved, label: document.querySelector('#hub-gp-dz-val')?.textContent };
    inp.value = '0.08'; inp.dispatchEvent(new Event('input', { bubbles: true }));
    return out;
  })()`);
  check('hub gamepad tuning updates live metrics + localStorage', Math.abs((gp.tune?.deadzone ?? -1) - 0.2) < 1e-6 && Math.abs((gp.saved?.deadzone ?? -1) - 0.2) < 1e-6 && gp.label === '0.20', JSON.stringify(gp));

  // Hub per-game editor: open → fill profile → save → verify via REST.
  if (cfgGameId) {
    const opened = await evaluate(`(() => {
      const cards = [...document.querySelectorAll('#hub-games .hub-game')];
      const card = cards.find((c) => c.textContent.includes('HubConfig E2E'));
      if (!card) return { found: false, count: cards.length };
      const btn = card.querySelector('[data-hub="game-edit"]');
      if (!btn) return { found: true, button: false };
      btn.click();
      return { found: true, button: true };
    })()`);
    const editorOpen = await waitFor(async () => {
      const v = await evaluate(`(() => {
        const ed = document.querySelector('#hub-game-editor');
        return { hidden: ed.hidden, name: document.querySelector('#hub-ge-name')?.value || '', title: document.querySelector('#hub-ge-title')?.textContent || '' };
      })()`);
      return !v.hidden && v.name === 'HubConfig E2E' ? v : null;
    }, 4000, 'hub game editor opens').catch(() => null);
    check('hub game editor opens with game fields', !!opened.found && opened.button && !!editorOpen && /HubConfig E2E/.test(editorOpen.title), JSON.stringify({ opened, editorOpen }));
    await evaluate(`(() => {
      const set = (id, value) => { const el = document.querySelector(id); el.value = value; el.dispatchEvent(new Event('input', { bubbles: true })); };
      set('#hub-ge-args', '--hub-test');
      set('#hub-ge-fps', '90');
      set('#hub-ge-width', '1600');
      set('#hub-ge-quality', '80');
      set('#hub-ge-abr', 'on');
    })()`);
    await clickSelector('#hub-game-editor [data-hub="game-save"]');
    const saved = await waitFor(async () => {
      const res = await fetch(`${apiBase}/api/games?key=${encodeURIComponent(pairingKey)}`);
      const j = await res.json().catch(() => null);
      const g = j?.games?.find((x) => x.id === cfgGameId);
      return g && g.args === '--hub-test' && g.profile?.fps === 90 && g.profile?.max_width === 1600 && g.profile?.quality === 80 && g.profile?.auto_bitrate === true ? g : null;
    }, 5000, 'hub game profile saved').catch(() => null);
    const editorClosed = await evaluate(`document.querySelector('#hub-game-editor').hidden === true`);
    check('hub game editor saves per-game profile (fps/width/quality/ABR) + closes', !!saved && editorClosed, JSON.stringify(saved ? { args: saved.args, profile: saved.profile } : null));

    // Cover upload through the real file input (CDP DOM.setFileInputFiles), then restore default.
    const iconPath = path.resolve('web/icon-512.png');
    await evaluate(`(() => {
      const cards = [...document.querySelectorAll('#hub-games .hub-game')];
      const card = cards.find((c) => c.textContent.includes('HubConfig E2E'));
      card?.querySelector('[data-hub="game-edit"]')?.click();
    })()`);
    await waitFor(async () => await evaluate(`!document.querySelector('#hub-game-editor').hidden`), 3000, 'editor reopens');
    const docNode = await send('DOM.getDocument', { depth: 1 });
    const inputNode = await send('DOM.querySelector', { nodeId: docNode.root.nodeId, selector: '#hub-ge-cover' });
    if (inputNode?.nodeId && fs.existsSync(iconPath)) {
      await send('DOM.setFileInputFiles', { nodeId: inputNode.nodeId, files: [iconPath] });
    }
    const uploaded = await waitFor(async () => {
      const res = await fetch(`${apiBase}/api/games?key=${encodeURIComponent(pairingKey)}`);
      const j = await res.json().catch(() => null);
      const g = j?.games?.find((x) => x.id === cfgGameId);
      return g && typeof g.cover === 'string' && g.cover.startsWith('cover_') ? g.cover : null;
    }, 6000, 'cover uploaded via hub file input').catch(() => null);
    check('hub file input uploads custom cover (stored as cover_*.jpg)', !!uploaded, String(uploaded));
    const coverShown = await waitFor(async () => {
      const v = await evaluate(`(() => {
        const cards = [...document.querySelectorAll('#hub-games .hub-game')];
        const card = cards.find((c) => c.textContent.includes('HubConfig E2E'));
        const img = card?.querySelector('img.hub-cover');
        const tags = card ? [...card.querySelectorAll('.hub-tag')].map((t) => t.textContent) : [];
        return { src: img?.getAttribute('src') || '', tags };
      })()`);
      return /v=\d+/.test(v.src) && v.tags.some((t) => /90 FPS/.test(t)) && v.tags.some((t) => /ABR/.test(t)) ? v : null;
    }, 5000, 'hub card re-renders with new cover + profile tags').catch(() => null);
    check('hub game card shows cache-busted cover URL + profile tags', !!coverShown, JSON.stringify(coverShown));
    await evaluate(`document.querySelector('#hub-game-editor [data-hub="game-cover-clear"]')?.click()`);
    const cleared = await waitFor(async () => {
      const res = await fetch(`${apiBase}/api/games?key=${encodeURIComponent(pairingKey)}`);
      const j = await res.json().catch(() => null);
      const g = j?.games?.find((x) => x.id === cfgGameId);
      return g && !g.cover;
    }, 5000, 'cover restored to default').catch(() => false);
    check('hub "恢复默认封面" clears custom cover', !!cleared);
  }

  // Process audio mixer panel: opens from dock, lists host stems, gain slider + reset talk to /api/audio.
  await clickSelector('#btn-mixer');
  const mixer = await waitFor(async () => {
    const v = await evaluate(`(() => {
      const p = document.querySelector('#panel-mixer');
      const r = p ? p.getBoundingClientRect() : null;
      return {
        hidden: p ? p.hidden : true,
        rect: r ? [r.x, r.y, r.width, r.height] : null,
        host: document.querySelector('#mixer-host-info')?.innerText || '',
        rows: [...document.querySelectorAll('#mixer-sources .mixer-row')].map((row) => ({
          pid: Number(row.dataset.pid),
          name: row.querySelector('.mixer-row-head b')?.textContent || '',
          hasMute: !!row.querySelector('[data-mixer-mute]'),
          hasRange: !!row.querySelector('input[data-mixer-gain]'),
          gain: row.querySelector('input[data-mixer-gain]')?.value || '',
        })),
        empty: !!document.querySelector('#mixer-sources .mixer-empty'),
      };
    })()`);
    return !v.hidden && /进程级音频分轨|默认输出设备回环/.test(v.host) && (v.rows.length > 0 || v.empty) ? v : null;
  }, 6000, 'mixer panel populated').catch(() => null);
  check('mixer panel opens with host audio mode + stem rows/empty hint', !!mixer && mixer.rect[2] > 300 && /48|44|96/.test(mixer.host), JSON.stringify(mixer));
  const firstRow = mixer?.rows?.[0];
  if (firstRow) {
    const rowShapeOk = typeof firstRow.pid === 'number' && firstRow.name.length > 0 && firstRow.hasMute && firstRow.hasRange && /^\d+$/.test(firstRow.gain);
    check('mixer row exposes process name + gain slider + mute button', rowShapeOk, JSON.stringify(firstRow));
    await evaluate(`(() => {
      const row = document.querySelector('#mixer-sources .mixer-row');
      const inp = row?.querySelector('input[data-mixer-gain]');
      if (!inp) return false;
      inp.value = '50';
      inp.dispatchEvent(new Event('input', { bubbles: true }));
      inp.dispatchEvent(new Event('change', { bubbles: true }));
      return true;
    })()`);
    const gainApplied = await waitFor(async () => {
      const j = await (await fetch(`${apiBase}/api/audio?key=${encodeURIComponent(pairingKey)}`)).json().catch(() => null);
      const row = (j?.sources || []).find((s) => s.pid === firstRow.pid);
      return row && Math.abs(row.gain - 0.5) < 1e-3 ? row : null;
    }, 4000, 'mixer gain sent to host').catch(() => null);
    check('mixer gain slider updates host stem gain (50%)', !!gainApplied && Math.abs(gainApplied.gain - 0.5) < 1e-3, JSON.stringify(gainApplied || null));
    await clickSelector('#btn-mixer-reset');
    const resetOk = await waitFor(async () => {
      const j = await (await fetch(`${apiBase}/api/audio?key=${encodeURIComponent(pairingKey)}`)).json().catch(() => null);
      const rows = j?.sources || [];
      return rows.every((s) => Math.abs(s.gain - 1) < 1e-3 && s.muted === false) ? rows : null;
    }, 4000, 'mixer reset applied').catch(() => null);
    check('mixer reset button restores host stem gain/mute', Array.isArray(resetOk), `sources=${resetOk?.length ?? 'null'}`);
  }
  await clickSelector('#btn-mixer');
  const mixerClosed = await waitFor(async () => await evaluate(`document.querySelector('#panel-mixer')?.hidden === true`), 2000, 'mixer panel closes').catch(() => false);
  check('mixer panel toggles closed from dock', !!mixerClosed);

  // Touch tuning sliders persist to localStorage + CSS variables (desktop preview still exposes them).
  const tt = await evaluate(`(() => {
    const s = document.querySelector('#hub-touch-scale');
    const o = document.querySelector('#hub-touch-opacity');
    s.value = '0.9'; s.dispatchEvent(new Event('input', { bubbles: true }));
    o.value = '0.6'; o.dispatchEvent(new Event('input', { bubbles: true }));
    const root = getComputedStyle(document.documentElement);
    const out = {
      scaleVar: root.getPropertyValue('--touch-scale').trim(),
      opacityVar: root.getPropertyValue('--touch-opacity').trim(),
      scaleLabel: document.querySelector('#hub-touch-scale-val')?.textContent?.trim(),
      opacityLabel: document.querySelector('#hub-touch-opacity-val')?.textContent?.trim(),
      savedScale: localStorage.getItem('lumaplay.touchScale.v1'),
      savedOpacity: localStorage.getItem('lumaplay.touchOpacity.v1'),
      metrics: window.__lumaMetrics().touchTune,
    };
    s.value = '1'; s.dispatchEvent(new Event('input', { bubbles: true }));
    o.value = '1'; o.dispatchEvent(new Event('input', { bubbles: true }));
    return out;
  })()`);
  check('hub touch tuning updates CSS vars/labels/metrics + localStorage', tt.scaleVar === '0.9' && Math.abs(parseFloat(tt.opacityVar) - 0.6) < 1e-6 && tt.scaleLabel === '90%' && tt.opacityLabel === '60%' && Math.abs(parseFloat(tt.savedScale) - 0.9) < 1e-6 && Math.abs(parseFloat(tt.savedOpacity) - 0.6) < 1e-6 && Math.abs((tt.metrics?.opacity ?? -1) - 0.6) < 1e-6, JSON.stringify(tt));

  if (args['hub-shot']) {
    await evaluate(`(() => { try { document.getAnimations().forEach(a => a.finish()); } catch (_) {} })()`);
    await sleep(150);
    const hs = path.resolve(args['hub-shot']);
    fs.mkdirSync(path.dirname(hs), { recursive: true });
    await captureShot(hs);
    console.log('saved screenshot:', hs);
  }

  if (cfgCreated && cfgGameId) {
    await fetch(`${apiBase}/api/games/${encodeURIComponent(cfgGameId)}`, { method: 'DELETE', headers: { 'x-luma-key': pairingKey } }).catch(() => {});
  }

  check('no browser JS errors', jsErrors.length === 0, jsErrors.slice(0, 4).join(' | '));
}

let exitCode = 1;
try {
  await main();
  exitCode = results.every((r) => r.ok) || args.noFail ? 0 : 1;
} catch (e) {
  console.error('E2E fatal:', e.message || e);
  console.error('jsErrors:', jsErrors.slice(0, 10));
  try {
    const dbg = await evaluate(`(() => ({
      href: location.href, title: document.title, bodyClass: document.body.className,
      connectHidden: document.querySelector('#screen-connect')?.hidden,
      streamHidden: document.querySelector('#screen-stream')?.hidden,
      connectError: document.querySelector('#connect-error')?.textContent,
      statusTitle: document.querySelector('#status-title')?.textContent,
      statusSub: document.querySelector('#status-sub')?.textContent,
      connectBtnText: document.querySelector('#connect-btn')?.textContent,
      stageStatusClass: document.querySelector('#stage-status')?.className,
    }))()`);
    console.error('page debug:', JSON.stringify(dbg));
  } catch (_) { /* ignore */ }
  exitCode = 2;
} finally {
  try { if (ws) ws.close(); } catch (_) { /* ignore */ }
  try { browser?.kill(); } catch (_) { /* ignore */ }
  await sleep(300);
  try { browser?.kill('SIGKILL'); } catch (_) { /* ignore */ }
  console.log(`SUMMARY pass=${results.filter((r) => r.ok).length} fail=${results.filter((r) => !r.ok).length} errors=${jsErrors.length}`);
  process.exit(exitCode);
}