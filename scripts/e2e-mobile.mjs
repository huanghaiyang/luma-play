#!/usr/bin/env node
// End-to-end mobile-browser check for LumaPlay using the Chrome DevTools Protocol.
// Emulates a phone (mobile metrics + touch emulation + Android UA) against a running
// LumaPlay host (run with LUMAPLAY_DRY_RUN_INPUT=1) and verifies:
//   - mobile pairing page layout (no horizontal overflow, 44px tap targets, form first)
//   - automatic touch UI detection and responsive landscape stream layout
//   - virtual gamepad touches -> LUI1 gamepad packets -> host gamepad_packets
//   - touchpad drag / tap / two-finger right click / scroll -> host mouse + wheel
//   - soft keyboard bridge -> host scan-code key taps (incl. Shift + punctuation)
//   - mobile menu sheet, bottom-sheet settings panel, help panel mobile section
//   - portrait layout containment and screenshots
//
// Usage:
//   node scripts/e2e-mobile.mjs --url "http://127.0.0.1:18765/?key=CODE" \
//        --shot target/tmp/e2e-shots/mobile-gamepad.png [--browser <path>]
// Options: --connect-shot, --dock-shot, --trackpad-shot, --panel-shot, --portrait-shot,
//          --profile <dir>, --debug-port 9444, --no-fail.

import { spawn } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import process from 'node:process';

function parseArgs(argv) {
  const out = {
    debugPort: 9444,
    profile: 'target/e2e-browser-mobile-profile',
    shot: 'target/tmp/e2e-shots/mobile-gamepad.png',
    'connect-shot': 'target/tmp/e2e-shots/mobile-connect.png',
    'dock-shot': 'target/tmp/e2e-shots/mobile-dock.png',
    'trackpad-shot': 'target/tmp/e2e-shots/mobile-trackpad.png',
    'portrait-shot': 'target/tmp/e2e-shots/mobile-portrait.png',
  };
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (!a.startsWith('--')) continue;
    const key = a.slice(2);
    const next = argv[i + 1];
    if (key === 'no-fail') { out.noFail = true; continue; }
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
function resolveShot(p) {
  const abs = path.resolve(p);
  fs.mkdirSync(path.dirname(abs), { recursive: true });
  return abs;
}
const targetUrl = new URL(args.url);
const apiBase = targetUrl.origin;
const pairingKey = targetUrl.searchParams.get('key') || '';
const baseUrl = args['base-url'] || `${targetUrl.origin}/`;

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
async function metrics() {
  return evaluate(`window.__lumaMetrics ? window.__lumaMetrics() : null`);
}
async function rectOf(selector) {
  return evaluate(`(() => {
    const el = document.querySelector(${JSON.stringify(selector)});
    if (!el) return null;
    const r = el.getBoundingClientRect();
    return { x: r.left, y: r.top, w: r.width, h: r.height, cx: r.left + r.width / 2, cy: r.top + r.height / 2 };
  })()`);
}
async function clickSelector(selector) {
  const rect = await rectOf(selector);
  if (!rect || rect.w <= 0 || rect.h <= 0) throw new Error(`selector not clickable: ${selector}`);
  await send('Input.dispatchMouseEvent', { type: 'mouseMoved', x: rect.cx, y: rect.cy });
  await send('Input.dispatchMouseEvent', { type: 'mousePressed', x: rect.cx, y: rect.cy, button: 'left', clickCount: 1 });
  await send('Input.dispatchMouseEvent', { type: 'mouseReleased', x: rect.cx, y: rect.cy, button: 'left', clickCount: 1 });
  return rect;
}
let touchId = 0;
function touchPoints(list) {
  return list.map((p) => ({ x: p.x, y: p.y, id: p.id, radiusX: 8, radiusY: 8, force: 1 }));
}
async function touchStart(points) {
  if (points.length === 1 && points[0].id == null) points[0].id = ++touchId;
  await send('Input.dispatchTouchEvent', { type: 'touchStart', touchPoints: touchPoints(points) });
  return points;
}
async function touchMove(points) {
  await send('Input.dispatchTouchEvent', { type: 'touchMove', touchPoints: touchPoints(points) });
}
async function touchEnd() {
  await send('Input.dispatchTouchEvent', { type: 'touchEnd', touchPoints: [] });
}
// Tap without awaiting the dispatch ack in between: headless software rendering can
// stall CDP acks for >1s while the browser-side pointerdown->pointerup gap stays short.
async function quickTap(points, holdMs = 35) {
  const startP = send('Input.dispatchTouchEvent', { type: 'touchStart', touchPoints: touchPoints(points) });
  await sleep(holdMs);
  const endP = send('Input.dispatchTouchEvent', { type: 'touchEnd', touchPoints: [] });
  await Promise.all([startP, endP]);
}
async function touchTap(x, y) {
  const p = [{ x, y, id: ++touchId }];
  await touchStart(p);
  await sleep(40);
  await touchEnd();
  await sleep(80);
}
async function setViewport(width, height, mobile = true) {
  await send('Emulation.setDeviceMetricsOverride', {
    width, height, deviceScaleFactor: 2, mobile,
    screenOrientation: { type: width > height ? 'landscapePrimary' : 'portraitPrimary', angle: width > height ? 90 : 0 },
  });
  await sleep(250);
}
async function captureShot(file) {
  const res = await send('Page.captureScreenshot', { format: 'png' });
  fs.writeFileSync(resolveShot(file), Buffer.from(res.data, 'base64'));
  console.log('saved screenshot:', path.resolve(file));
}

async function main() {
  const debugPort = Number(args.debugPort);
  fs.rmSync(profileDir, { recursive: true, force: true });
  browser = spawn(browserPath, [
    '--headless=new', '--disable-gpu', '--hide-scrollbars', '--no-first-run', '--no-default-browser-check',
    '--disable-background-timer-throttling', '--disable-renderer-backgrounding', '--disable-backgrounding-occluded-windows',
    '--autoplay-policy=no-user-gesture-required',
    `--remote-debugging-port=${debugPort}`, `--user-data-dir=${profileDir}`,
    '--window-size=900,600', 'about:blank',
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
  await send('Network.enable');
  await send('Network.setUserAgentOverride', {
    userAgent: 'Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/132.0.0.0 Mobile Safari/537.36',
    platform: 'Linux armv8l',
  });
  await send('Emulation.setTouchEmulationEnabled', { enabled: true, maxTouchPoints: 5 });
  await setViewport(390, 844, true);

  on('Runtime.exceptionThrown', (p) => {
    jsErrors.push(p.exceptionDetails?.exception?.description || p.exceptionDetails?.text || 'exception');
  });
  on('Runtime.consoleAPICalled', (p) => {
    if (p.type === 'error') jsErrors.push('console.error: ' + p.args.map((a) => a.value ?? a.description ?? '').join(' '));
  });
  on('Log.entryAdded', (p) => {
    if (p.entry?.level === 'error') jsErrors.push('log: ' + p.entry.text);
  });

  // ------------------------------------------------------------------
  // 1. Mobile pairing page (portrait)
  // ------------------------------------------------------------------
  await send('Page.navigate', { url: baseUrl });
  await waitFor(async () => evaluate(`!!document.querySelector('#screen-connect') && !document.querySelector('#screen-connect').hidden && document.body.classList.contains('is-touch')`), 12000, 'mobile connect screen');
  await sleep(350);
  const connect = await evaluate(`(() => {
    const q = (s) => document.querySelector(s);
    const r = (s) => { const el = q(s); if (!el) return null; const b = el.getBoundingClientRect(); const cs = getComputedStyle(el); return { x: b.x, y: b.y, w: b.width, h: b.height, display: cs.display, fontSize: cs.fontSize }; };
    return {
      touchUi: window.__lumaMetrics().touch.ui,
      bodyClass: document.body.className,
      inner: [innerWidth, innerHeight],
      overflowX: document.documentElement.scrollWidth - innerWidth,
      copy: r('.connect-copy'), topPill: r('.top-pill'), preview: r('.preview-card'),
      panel: r('.connect-panel'), input: r('#code-input'), button: r('#connect-btn'),
      title: q('.connect-copy h1')?.textContent?.trim(),
      coarse: matchMedia('(pointer: coarse)').matches,
    };
  })()`);
  console.log('connect mobile:', JSON.stringify(connect));
  check('touch UI auto-detected on mobile browser', connect.touchUi === true && /is-touch/.test(connect.bodyClass), connect.bodyClass);
  check('pairing form is the first screen on phone', connect.panel && connect.panel.y >= 0 && connect.panel.x >= 0 && connect.panel.x + connect.panel.w <= connect.inner[0] + 1 && connect.copy.display === 'none' && connect.preview.display === 'none' && connect.topPill.display === 'none', `panel=${JSON.stringify(connect.panel)} inner=${connect.inner}`);
  check('mobile pairing page has no horizontal overflow', connect.overflowX <= 1, `overflowX=${connect.overflowX}`);
  check('mobile tap targets are >= 44px', connect.button && connect.button.h >= 44 && connect.input && connect.input.h >= 44 && parseFloat(connect.input.fontSize) >= 16, `btn=${connect.button?.h} input=${connect.input?.h} font=${connect.input?.fontSize}`);
  await captureShot(args['connect-shot']);

  // ------------------------------------------------------------------
  // 2. Landscape stream session
  // ------------------------------------------------------------------
  await setViewport(844, 390, true);
  await send('Page.navigate', { url: args.url });
  const loaded = await waitFor(async () => evaluate(`(() => document.querySelector('#screen-stream') && !document.querySelector('#screen-stream').hidden && document.body.classList.contains('has-frame'))()`), 20000, 'mobile stream first frame');
  check('mobile browser shows streamed frame', loaded);
  await sleep(350);

  const streamUi = await evaluate(`(() => {
    const q = (s) => document.querySelector(s);
    const cs = (s) => getComputedStyle(q(s));
    const r = (s) => { const b = q(s).getBoundingClientRect(); return { x: b.x, y: b.y, w: b.width, h: b.height }; };
    return {
      bodyClass: document.body.className,
      touch: window.__lumaMetrics().touch,
      coarse: matchMedia('(pointer: coarse)').matches,
      hud: r('#hud-top'), frame: r('#stream-frame'), stage: [innerWidth, innerHeight],
      menuVisible: cs('#btn-mobile-menu').display !== 'none' && r('#btn-mobile-menu').w > 0,
      mouseModeDisplay: cs('#mouse-mode').display,
      dockOpacity: cs('#dock-wrap').opacity,
      dockPointer: cs('#dock-wrap').pointerEvents,
      overlayHidden: q('#control-overlay').hidden,
      overlayTitle: q('#control-title').textContent.trim(),
      overlayPlay: q('#overlay-play span').textContent.trim(),
      overlayMode: q('#overlay-mode').textContent.trim(),
      controlLabel: q('#control-label').textContent.trim(),
      controlIcon: q('#control-overlay .control-icon use')?.getAttribute('href'),
      touchMode: document.body.dataset.touchMode,
      desktopViewport: innerWidth > innerHeight,
    };
  })()`);
  console.log('stream mobile:', JSON.stringify(streamUi));
  check('stream uses touch layout in landscape', /is-touch/.test(streamUi.bodyClass) && streamUi.touch.ui && streamUi.touch.mode === 'gamepad' && streamUi.touchMode === 'gamepad', `${streamUi.bodyClass} mode=${streamUi.touchMode}`);
  check('touch HUD exposes menu and hides desktop-only mouse mode', streamUi.menuVisible && streamUi.mouseModeDisplay === 'none', `menu=${streamUi.menuVisible} mouseMode=${streamUi.mouseModeDisplay}`);
  check('mobile dock starts collapsed', streamUi.dockOpacity === '0' && streamUi.dockPointer === 'none', `opacity=${streamUi.dockOpacity} pointer=${streamUi.dockPointer}`);
  check('control invite is localized for touch', streamUi.overlayTitle.includes('触控') && streamUi.overlayPlay === '开始游戏' && streamUi.overlayMode.includes('触控手柄') && streamUi.controlIcon === '#i-gamepad', `${streamUi.overlayTitle} / ${streamUi.overlayPlay} / ${streamUi.overlayMode} / ${streamUi.controlIcon}`);
  check('landscape stream frame fills height within viewport', streamUi.frame.w > 0 && streamUi.frame.h <= streamUi.stage[1] + 1 && streamUi.frame.y >= -1 && streamUi.hud.x >= 0 && streamUi.hud.x + streamUi.hud.w <= streamUi.stage[0] + 1, `frame=${JSON.stringify(streamUi.frame)} hud=${JSON.stringify(streamUi.hud)}`);

  // Activate touch control from the invite card.
  await clickSelector('#overlay-mini');
  await sleep(300);
  const active = await evaluate(`(() => {
    const q = (s) => document.querySelector(s);
    const cs = (s) => getComputedStyle(q(s));
    return {
      active: document.body.classList.contains('control-active'),
      ariaHidden: q('#mobile-controls').getAttribute('aria-hidden'),
      controlsDisplay: cs('#mobile-controls').display,
      vgDisplay: cs('#vg-layer').display,
      tpDisplay: cs('#tp-layer').display,
      overlayHidden: q('#control-overlay').hidden,
      controlLabel: q('#control-label').textContent.trim(),
      transport: window.__lumaMetrics().input.transport,
    };
  })()`);
  console.log('touch control:', JSON.stringify(active));
  check('touch control activates without pointer lock', active.active && active.overlayHidden && active.controlsDisplay === 'block' && active.vgDisplay === 'block' && active.tpDisplay === 'none' && active.ariaHidden === 'false', JSON.stringify(active));
  await captureShot(args.shot);

  const statusBefore = await apiStatus();
  const hostGpBefore = statusBefore.input_metrics?.gamepad_packets || 0;

  // Left stick drag + multi-touch with A button.
  const stick = await rectOf('#vg-stick-left');
  const btnA = await rectOf('[data-vbtn="0"]');
  const sideA = { x: stick.cx + stick.w * 0.30, y: stick.cy - stick.h * 0.10 };
  const stickId = ++touchId;
  const aId = ++touchId;
  await touchStart([{ x: stick.cx, y: stick.cy, id: stickId }]);
  await touchMove([{ x: sideA.x, y: sideA.y, id: stickId }]);
  await sleep(40);
  const stickState = await metrics();
  check('left stick drives virtual gamepad axes', stickState.touch.axes[0] > 0.5 && stickState.touch.virtualPadPackets > 0, `axes=${JSON.stringify(stickState.touch.axes.map(v => +v.toFixed(2)))} packets=${stickState.touch.virtualPadPackets}`);
  // Add second finger on A (multi-touch: keep stick held).
  await touchStart([{ x: sideA.x, y: sideA.y, id: stickId }, { x: btnA.cx, y: btnA.cy, id: aId }]);
  await sleep(60);
  const multi = await evaluate(`(() => ({ aPressed: document.querySelector('[data-vbtn="0"]').classList.contains('pressed'), a: window.__lumaMetrics().touch.buttons[0], axes: window.__lumaMetrics().touch.axes }))()`);
  check('multi-touch holds stick and A button together', multi.aPressed && multi.a >= 0.99 && multi.axes[0] > 0.5, JSON.stringify(multi));
  await touchEnd();
  await sleep(140);
  const released = await metrics();
  check('releasing touches neutralizes virtual gamepad', released.touch.buttons.every((v) => v === 0) && released.touch.axes.every((v) => Math.abs(v) < 0.01), `axes=${JSON.stringify(released.touch.axes)} buttonsPressed=${released.touch.buttons.filter(v => v > 0).length}`);

  // Other buttons (Y, LT trigger, D-pad up, START) + right stick.
  const buttonFailures = [];
  for (const [label, idx] of [['Y', 3], ['LT', 6], ['D-pad↑', 12], ['START', 9]]) {
    const r = await rectOf(`[data-vbtn="${idx}"]`);
    const id = ++touchId;
    await touchStart([{ x: r.cx, y: r.cy, id }]);
    await sleep(35);
    const pressed = await evaluate(`(() => { const el = document.querySelector('[data-vbtn="${idx}"]'); const m = window.__lumaMetrics().touch; return { cls: el.classList.contains('pressed'), value: m.buttons[${idx}] }; })()`);
    await touchEnd();
    await sleep(35);
    if (!pressed.cls || pressed.value < 0.99) buttonFailures.push(`${label}=${JSON.stringify(pressed)}`);
  }
  check('virtual face / trigger / dpad / start buttons register', buttonFailures.length === 0, buttonFailures.join(' | ') || 'Y, LT, D-pad↑, START');
  const rstick = await rectOf('#vg-stick-right');
  const rsId = ++touchId;
  const rsRight = { x: rstick.cx + rstick.w * 0.30, y: rstick.cy, id: rsId };
  await touchStart([{ x: rstick.cx, y: rstick.cy, id: rsId }]);
  await touchMove([rsRight]);
  await sleep(40);
  const rs = await metrics();
  check('right stick drives camera axes', rs.touch.axes[2] > 0.5, `axes=${JSON.stringify(rs.touch.axes.map(v => +v.toFixed(2)))}`);
  await touchEnd();
  await sleep(120);

  let hostGpAfter = 0;
  try {
    await waitFor(async () => {
      const st = await apiStatus();
      hostGpAfter = (st.input_metrics?.gamepad_packets || 0) - hostGpBefore;
      return hostGpAfter > 0;
    }, 4000, 'virtual gamepad packets on host');
  } catch (_) { /* reported below */ }
  const statusAfterGp = await apiStatus();
  hostGpAfter = (statusAfterGp.input_metrics?.gamepad_packets || 0) - hostGpBefore;
  check('virtual gamepad reaches host gamepad_packets', hostGpAfter > 0, `host gamepad_packets +${hostGpAfter} backend=${statusAfterGp.input_metrics?.backend}`);
  const clientGp = await metrics();
  check('virtual gamepad uses dedicated LUI1 channel', clientGp.input.transport === 'binary' && clientGp.input.binaryPackets > 0 && clientGp.input.binaryRecords > 0, `transport=${clientGp.input.transport} packets=${clientGp.input.binaryPackets} records=${clientGp.input.binaryRecords}`);

  // ------------------------------------------------------------------
  // 3. Mobile menu sheet + switch to touchpad
  // ------------------------------------------------------------------
  await clickSelector('#btn-mobile-menu');
  await waitFor(async () => evaluate(`getComputedStyle(document.querySelector('#dock-wrap')).opacity === '1'`), 4000, 'mobile dock shown');
  await sleep(160);
  const dock = await evaluate(`(() => {
    const q = (s) => document.querySelector(s);
    const w = q('#dock-wrap'); const b = w.getBoundingClientRect(); const cs = getComputedStyle(w);
    const tm = q('#touch-mode'); const tb = tm.getBoundingClientRect();
    const av = q('#audio-volume'); const ab = av.getBoundingClientRect();
    return {
      open: document.body.classList.contains('mobile-dock-open'),
      opacity: cs.opacity, pointer: cs.pointerEvents,
      rect: [b.x, b.y, b.width, b.height], inner: [innerWidth, innerHeight],
      touchModeDisplay: getComputedStyle(tm).display,
      touchModeRect: [tb.x, tb.y, tb.width, tb.height],
      volumeDisplay: getComputedStyle(av).display,
      volumeRect: [ab.x, ab.y, ab.width, ab.height],
      menuActive: q('#btn-mobile-menu').classList.contains('active'),
      expanded: q('#btn-mobile-menu').getAttribute('aria-expanded'),
    };
  })()`);
  console.log('mobile dock:', JSON.stringify(dock));
  check('mobile menu sheet opens from HUD button', dock.open && dock.opacity === '1' && dock.pointer === 'auto' && dock.menuActive && dock.expanded === 'true', JSON.stringify(dock));
  check('mobile menu fits inside the viewport', dock.rect[0] >= -1 && dock.rect[0] + dock.rect[2] <= dock.inner[0] + 1 && dock.rect[1] >= -1 && dock.rect[1] + dock.rect[3] <= dock.inner[1] + 1, `rect=${JSON.stringify(dock.rect)} inner=${JSON.stringify(dock.inner)}`);
  check('mobile menu exposes touch mode selector', dock.touchModeDisplay !== 'none' && dock.touchModeRect[2] > 0, JSON.stringify(dock.touchModeRect));
  check('mobile menu exposes browser volume slider', dock.volumeDisplay !== 'none' && dock.volumeRect[2] > 0 && dock.volumeRect[0] >= dock.rect[0] - 1 && dock.volumeRect[0] + dock.volumeRect[2] <= dock.rect[0] + dock.rect[2] + 1, `slider=${JSON.stringify(dock.volumeRect)} dock=${JSON.stringify(dock.rect)}`);
  const volChange = await evaluate(`(() => { const v = document.querySelector('#audio-volume'); v.value = '35'; v.dispatchEvent(new Event('input', { bubbles: true })); return { volume: window.__lumaMetrics().audio.volume, saved: localStorage.getItem('lumaplay.audioVolume.v1'), label: document.querySelector('#audio-volume-val')?.textContent?.trim() }; })()`);
  check('mobile volume slider adjusts browser volume', volChange.volume === 35 && volChange.saved === '35' && volChange.label === '35%', JSON.stringify(volChange));
  await evaluate(`(() => { const v = document.querySelector('#audio-volume'); v.value = '100'; v.dispatchEvent(new Event('input', { bubbles: true })); })()`);
  await captureShot(args['dock-shot']);

  await clickSelector('[data-touch-mode="trackpad"]');
  await sleep(300);
  const tp = await evaluate(`(() => {
    const q = (s) => document.querySelector(s);
    const cs = (s) => getComputedStyle(q(s));
    return {
      mode: window.__lumaMetrics().touch.mode,
      dataMode: document.body.dataset.touchMode,
      active: document.body.classList.contains('control-active'),
      vgDisplay: cs('#vg-layer').display,
      tpDisplay: cs('#tp-layer').display,
      dockOpen: document.body.classList.contains('mobile-dock-open'),
      transport: window.__lumaMetrics().input.transport,
      hint: q('#tp-hint').textContent.trim(),
    };
  })()`);
  console.log('touchpad mode:', JSON.stringify(tp));
  check('touch mode switches to trackpad while keeping control active', tp.mode === 'trackpad' && tp.dataMode === 'trackpad' && tp.active && tp.tpDisplay === 'block' && tp.vgDisplay === 'none' && !tp.dockOpen, JSON.stringify(tp));
  await captureShot(args['trackpad-shot']);

  // ------------------------------------------------------------------
  // 4. Trackpad gestures -> host mouse / wheel
  // ------------------------------------------------------------------
  const beforeTp = await apiStatus();
  const hostMouseBefore = beforeTp.input_metrics?.mouse_injected || 0;
  const surface = await rectOf('#tp-surface');
  const sx = surface.x + surface.w * 0.42;
  const sy = surface.y + surface.h * 0.5;

  const moveId = ++touchId;
  await touchStart([{ x: sx, y: sy, id: moveId }]);
  await touchMove([{ x: sx + 24, y: sy + 10, id: moveId }]);
  await touchMove([{ x: sx + 52, y: sy + 22, id: moveId }]);
  await touchMove([{ x: sx + 86, y: sy + 34, id: moveId }]);
  await sleep(60);
  await touchEnd();
  await sleep(160);
  const afterMove = await metrics();
  check('trackpad drag sends relative mouse motion', afterMove.touch.trackpadMoves > 0 && afterMove.input.touchRelative === true && afterMove.input.packets > 0, `moves=${afterMove.touch.trackpadMoves} packets=${afterMove.input.packets}`);

  const tapId = ++touchId;
  await quickTap([{ x: sx, y: sy, id: tapId }], 35);
  await sleep(160);
  const afterTap = await metrics();
  check('trackpad tap sends left click', afterTap.touch.trackpadClicks >= 1, `clicks=${afterTap.touch.trackpadClicks}`);

  const f1 = { x: sx, y: sy, id: ++touchId };
  const f2 = { x: sx + 50, y: sy + 8, id: ++touchId };
  await quickTap([f1, f2], 35);
  await sleep(160);
  const afterRight = await metrics();
  check('two-finger tap sends right click', afterRight.touch.trackpadClicks >= 2, `clicks=${afterRight.touch.trackpadClicks}`);

  const s1 = { x: sx, y: sy, id: ++touchId };
  const s2 = { x: sx + 60, y: sy + 10, id: ++touchId };
  await touchStart([s1, s2]);
  await touchMove([{ x: s1.x, y: s1.y - 22, id: s1.id }, { x: s2.x, y: s2.y - 22, id: s2.id }]);
  await touchMove([{ x: s1.x, y: s1.y - 46, id: s1.id }, { x: s2.x, y: s2.y - 46, id: s2.id }]);
  await sleep(60);
  await touchEnd();
  await sleep(200);

  // Hold buttons (left click hold/release) + Esc soft key.
  const leftHold = await rectOf('#tp-btn-left');
  const holdId = ++touchId;
  await touchStart([{ x: leftHold.cx, y: leftHold.cy, id: holdId }]);
  await sleep(60);
  const holdState = await evaluate(`({ cls: document.querySelector('#tp-btn-left').classList.contains('pressed') })`);
  await touchEnd();
  await sleep(160);
  check('hold left button routes mouse button down/up', holdState.cls, JSON.stringify(holdState));

  await clickSelector('#tp-btn-esc');
  await sleep(140);

  const afterTp = await apiStatus();
  const hostMouseDelta = (afterTp.input_metrics?.mouse_injected || 0) - hostMouseBefore;
  check('trackpad gestures reach host mouse / wheel injection', hostMouseDelta >= 6, `host mouse_injected +${hostMouseDelta}`);
  const tpClient = await metrics();
  check('trackpad input uses dedicated binary channel', tpClient.input.transport === 'binary' && tpClient.touch.softKeys >= 1, `transport=${tpClient.input.transport} softKeys=${tpClient.touch.softKeys}`);

  // ------------------------------------------------------------------
  // 5. Soft keyboard bridge
  // ------------------------------------------------------------------
  const keyBefore = await apiStatus();
  const hostKeysBefore = keyBefore.input_metrics?.keys_injected || 0;
  await clickSelector('#tp-btn-keyboard');
  await sleep(260);
  const kbFocus = await evaluate(`({ active: document.activeElement && document.activeElement.id, on: document.querySelector('#tp-btn-keyboard').classList.contains('is-on') })`);
  check('keyboard button focuses hidden soft-keyboard input', kbFocus.active === 'mobile-key-input' && kbFocus.on, JSON.stringify(kbFocus));
  await send('Input.insertText', { text: 'Hi!' });
  await sleep(260);
  const kbAfterInsert = await metrics();
  await evaluate(`(() => { const el = document.querySelector('#mobile-key-input'); el.value = 'Hi'; el.dispatchEvent(new Event('input', { bubbles: true })); return el.value; })()`);
  await sleep(200);
  const kbAfterDelete = await metrics();
  check('soft keyboard sends Shift-aware key taps to host', kbAfterInsert.touch.softKeys >= 3 && kbAfterDelete.touch.softKeys > kbAfterInsert.touch.softKeys, `softKeys ${kbAfterInsert.touch.softKeys} -> ${kbAfterDelete.touch.softKeys}`);
  await waitFor(async () => {
    const st = await apiStatus();
    return ((st.input_metrics?.keys_injected || 0) - hostKeysBefore) >= 6;
  }, 4000, 'soft keyboard key injection on host');
  const keyAfter = await apiStatus();
  const hostKeyDelta = (keyAfter.input_metrics?.keys_injected || 0) - hostKeysBefore;
  check('soft keyboard reaches host keys_injected', hostKeyDelta >= 6, `host keys_injected +${hostKeyDelta}`);
  await evaluate(`(() => { document.querySelector('#mobile-key-input').blur(); })()`);

  // ------------------------------------------------------------------
  // 6. Settings bottom sheet + help mobile section
  // ------------------------------------------------------------------
  await clickSelector('#btn-mobile-menu');
  await sleep(220);
  await clickSelector('#btn-settings');
  await sleep(300);
  const panel = await evaluate(`(() => {
    const p = document.querySelector('#panel-settings'); const b = p.getBoundingClientRect(); const cs = getComputedStyle(p);
    return { hidden: p.hidden, display: cs.display, rect: [b.x, b.y, b.width, b.height], inner: [innerWidth, innerHeight], dockOpen: document.body.classList.contains('mobile-dock-open') };
  })()`);
  console.log('mobile settings:', JSON.stringify(panel));
  check('settings panel opens as in-viewport bottom sheet', !panel.hidden && panel.display !== 'none' && panel.rect[0] >= 7 && panel.rect[0] + panel.rect[2] <= panel.inner[0] - 7 && panel.rect[1] >= 0 && panel.rect[1] + panel.rect[3] <= panel.inner[1] + 1 && !panel.dockOpen, JSON.stringify(panel));
  if (args['panel-shot']) await captureShot(args['panel-shot']);
  await clickSelector('#panel-settings [data-close-panel]');
  await sleep(200);

  await clickSelector('#btn-mobile-menu');
  await sleep(200);
  await clickSelector('#btn-help');
  await sleep(260);
  const help = await evaluate(`(() => {
    const p = document.querySelector('#panel-help'); const b = p.getBoundingClientRect();
    const sec = p.querySelector('.touch-only-section');
    const sb = sec ? sec.getBoundingClientRect() : null;
    return { hidden: p.hidden, rect: [b.x, b.y, b.width, b.height], inner: [innerWidth, innerHeight], touchSection: !!sec && sb.height > 0, items: sec ? sec.querySelectorAll('li').length : 0 };
  })()`);
  console.log('mobile help:', JSON.stringify(help));
  check('help panel shows mobile touch section inside viewport', !help.hidden && help.touchSection && help.items >= 3 && help.rect[0] >= 7 && help.rect[1] >= 0 && help.rect[1] + help.rect[3] <= help.inner[1] + 1, JSON.stringify(help));
  await clickSelector('#panel-help [data-close-panel]');
  await sleep(180);

  // Host hub as a mobile bottom sheet with scrollable sections.
  await clickSelector('#btn-mobile-menu');
  await sleep(200);
  await clickSelector('#btn-hub');
  await sleep(350);
  let hubMobile = null;
  for (let i = 0; i < 20; i++) {
    hubMobile = await evaluate(`(() => {
      const p = document.querySelector('#panel-hub'); const b = p.getBoundingClientRect(); const cs = getComputedStyle(p);
      const sc = p.querySelector('.hub-scroll');
      return { hidden: p.hidden, display: cs.display, opacity: cs.opacity, visibility: cs.visibility, zIndex: cs.zIndex, rect: [b.x, b.y, b.width, b.height], inner: [innerWidth, innerHeight], targets: p.querySelectorAll('#hub-targets .hub-target').length, host: document.querySelector('#hub-host-state')?.textContent || '', dockOpen: document.body.classList.contains('mobile-dock-open'), scrollable: !!sc && sc.scrollHeight > sc.clientHeight, overflowX: p.scrollWidth - p.clientWidth, controlsDisplay: getComputedStyle(document.querySelector('#mobile-controls')).display, topEl: (() => { const t = document.elementFromPoint(b.left + b.width / 2, b.top + 30); return t ? (t.id || t.className || t.tagName) : null; })() };
    })()`);
    if (hubMobile.targets > 0 && /开机自启/.test(hubMobile.host)) break;
    await sleep(150);
  }
  console.log('mobile hub:', JSON.stringify(hubMobile));
  check('host hub opens as scrollable in-viewport bottom sheet', !hubMobile.hidden && hubMobile.display !== 'none' && hubMobile.targets > 0 && /开机自启/.test(hubMobile.host) && !hubMobile.dockOpen && hubMobile.controlsDisplay === 'none' && hubMobile.overflowX <= 1 && hubMobile.rect[0] >= 7 && hubMobile.rect[0] + hubMobile.rect[2] <= hubMobile.inner[0] - 7 && hubMobile.rect[1] >= 0 && hubMobile.rect[1] + hubMobile.rect[3] <= hubMobile.inner[1] + 1, JSON.stringify(hubMobile));
  if (args['hub-shot']) { await evaluate(`(() => { try { document.getAnimations().forEach(a => a.finish()); } catch (_) {} })()`); await sleep(150); await captureShot(args['hub-shot']); }

  // Touch control tuning: sliders update CSS vars immediately, persist, scale controls in viewport.
  const touchTune = await evaluate(`(() => {
    const s = document.querySelector('#hub-touch-scale'); const o = document.querySelector('#hub-touch-opacity');
    s.value = '0.9'; s.dispatchEvent(new Event('input', { bubbles: true }));
    o.value = '0.6'; o.dispatchEvent(new Event('input', { bubbles: true }));
    return {
      savedScale: localStorage.getItem('lumaplay.touchScale.v1'),
      savedOpacity: localStorage.getItem('lumaplay.touchOpacity.v1'),
      scaleLabel: document.querySelector('#hub-touch-scale-val')?.textContent?.trim(),
      opacityLabel: document.querySelector('#hub-touch-opacity-val')?.textContent?.trim(),
      scaleVar: getComputedStyle(document.documentElement).getPropertyValue('--touch-scale').trim(),
      opacityVar: getComputedStyle(document.documentElement).getPropertyValue('--touch-opacity').trim(),
    };
  })()`);
  await clickSelector('#panel-hub [data-close-panel]');
  await sleep(350);
  const applied = await evaluate(`(() => {
    const layer = document.querySelector('#mobile-controls');
    const cs = getComputedStyle(layer);
    const ctrls = [...layer.querySelectorAll('.vg-btn, .vg-stick, .tp-btn')].filter((el) => { const r = el.getBoundingClientRect(); return r.width > 0 && r.height > 0; });
    const rects = ctrls.map((el) => el.getBoundingClientRect());
    const inView = rects.length > 0 && rects.every((r) => r.left >= -1 && r.top >= -1 && r.right <= innerWidth + 1 && r.bottom <= innerHeight + 1);
    return { opacity: parseFloat(cs.opacity), transform: ctrls.length ? getComputedStyle(ctrls[0]).transform : '', inView, count: ctrls.length };
  })()`);
  check('mobile touch tuning persists + fades control layer', Math.abs(parseFloat(touchTune.savedScale) - 0.9) < 1e-6 && Math.abs(parseFloat(touchTune.savedOpacity) - 0.6) < 1e-6 && touchTune.scaleLabel === '90%' && touchTune.opacityLabel === '60%' && touchTune.scaleVar === '0.9' && Math.abs(parseFloat(touchTune.opacityVar) - 0.6) < 1e-6, JSON.stringify(touchTune));
  check('mobile touch tuning scales controls (0.9x) and keeps them in viewport', Math.abs(applied.opacity - 0.6) < 0.05 && /^matrix\(0\.9, 0, 0, 0\.9/.test(applied.transform) && applied.inView, JSON.stringify(applied));
  await evaluate(`(() => {
    const s = document.querySelector('#hub-touch-scale'); const o = document.querySelector('#hub-touch-opacity');
    s.value = '1'; s.dispatchEvent(new Event('input', { bubbles: true }));
    o.value = '1'; o.dispatchEvent(new Event('input', { bubbles: true }));
  })()`);
  await sleep(300);
  await evaluate(`(() => { try { document.getAnimations().forEach((a) => a.finish()); } catch (_) {} })()`);
  const resettled = await evaluate(`(() => {
    const cs = getComputedStyle(document.querySelector('#mobile-controls'));
    const ctrls = [...document.querySelectorAll('#mobile-controls .vg-btn, #mobile-controls .vg-stick, #mobile-controls .tp-btn')].filter((el) => { const r = el.getBoundingClientRect(); return r.width > 0 && r.height > 0; });
    return { opacity: parseFloat(cs.opacity), transform: ctrls.length ? getComputedStyle(ctrls[0]).transform : '', savedScale: localStorage.getItem('lumaplay.touchScale.v1'), savedOpacity: localStorage.getItem('lumaplay.touchOpacity.v1') };
  })()`);
  check('mobile touch tuning resets to 100% defaults', Math.abs(resettled.opacity - 1) < 0.02 && /^matrix\(1, 0, 0, 1/.test(resettled.transform) && parseFloat(resettled.savedScale) === 1 && parseFloat(resettled.savedOpacity) === 1, JSON.stringify(resettled));

  // ------------------------------------------------------------------
  // 7. Portrait layout containment (virtual gamepad)
  // ------------------------------------------------------------------
  await clickSelector('#btn-mobile-menu');
  await sleep(200);
  await clickSelector('[data-touch-mode="gamepad"]');
  await sleep(200);
  await setViewport(390, 844, true);
  await sleep(300);
  const portrait = await evaluate(`(() => {
    const q = (s) => document.querySelector(s);
    const R = (s) => { const b = q(s).getBoundingClientRect(); return { x: Math.round(b.x), y: Math.round(b.y), w: Math.round(b.width), h: Math.round(b.height) }; };
    const inside = (r) => r.w > 0 && r.h > 0 && r.x >= -1 && r.y >= -1 && r.x + r.w <= innerWidth + 1 && r.y + r.h <= innerHeight + 1;
    const sels = ['#hud-top', '#vg-stick-left', '#vg-stick-right', '#vg-dpad', '#vg-face', '[data-vbtn="6"]', '[data-vbtn="7"]', '[data-vbtn="8"]', '[data-vbtn="9"]'];
    const rects = {}; const bad = [];
    for (const s of sels) { const r = R(s); rects[s] = r; if (!inside(r)) bad.push(s + '=' + JSON.stringify(r)); }
    return { inner: [innerWidth, innerHeight], mode: window.__lumaMetrics().touch.mode, rects, bad, frame: R('#stream-frame'), overflowX: document.documentElement.scrollWidth - innerWidth };
  })()`);
  console.log('portrait layout:', JSON.stringify(portrait));
  check('portrait virtual gamepad controls stay inside the viewport', portrait.bad.length === 0 && portrait.mode === 'gamepad' && portrait.overflowX <= 1, portrait.bad.join(' | ') || `inner=${portrait.inner}`);
  await captureShot(args['portrait-shot']);

  await evaluate(`(() => { try { document.querySelector('#btn-control').click(); } catch (_) {} })()`);
  await sleep(150);
  await captureShot(args['portrait-shot'].replace(/\.png$/i, '-idle.png'));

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
      touch: window.__lumaMetrics ? window.__lumaMetrics().touch : null,
      inner: [innerWidth, innerHeight],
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