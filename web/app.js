/* ============================================================
   LumaPlay · browser streaming client
   Sections: state → connection → stream frames → input → gamepad → UI → init
   ============================================================ */
(() => {
  'use strict';

  // ------------------------------------------------------------
  // Constants & helpers
  // ------------------------------------------------------------
  const STORAGE = {
    settings: 'lumaplay.settings.v1',
    mouseMode: 'lumaplay.mouseMode.v1',
    sensitivity: 'lumaplay.sensitivity.v1',
    lastKey: 'lumaplay.lastKey.v1',
  };
  const PRESETS = {
    smooth: { fps: 60, max_width: 1280, quality: 72 },
    balanced: { fps: 60, max_width: 1920, quality: 85 },
    sharp: { fps: 60, max_width: 1920, quality: 92 },
  };
  const WIDTH_OPTIONS = [0, 960, 1280, 1600, 1920, 2560, 3840];
  const FRAME_MAGIC = 0x32464d4c; // "LMF2" little-endian

  const $ = (id) => document.getElementById(id);
  const clamp = (v, lo, hi) => (v < lo ? lo : v > hi ? hi : v);
  const clampInt = (v, lo, hi) => clamp(Math.round(Number(v) || 0), lo, hi);
  const hasCreateImageBitmap = typeof createImageBitmap === 'function';

  function normalizeCode(raw) {
    return String(raw || '').toUpperCase().replace(/[^A-Z0-9]/g, '').slice(0, 8);
  }
  function sanitizeWidth(w) {
    w = Number(w);
    if (!Number.isFinite(w) || w <= 0) return 0;
    return clamp(Math.round(w), 640, 3840);
  }
  function sanitizeServerConfig(cfg) {
    cfg = cfg || {};
    return {
      fps: clampInt(cfg.fps ?? 60, 15, 60),
      max_width: sanitizeWidth(cfg.max_width ?? 1920),
      quality: clampInt(cfg.quality ?? 85, 40, 95),
    };
  }
  function loadSettings() {
    const def = { fps: 60, max_width: 1920, quality: 85 };
    try {
      const raw = JSON.parse(localStorage.getItem(STORAGE.settings) || 'null');
      if (raw && typeof raw === 'object') {
        const parsedWidth = sanitizeWidth(raw.max_width ?? def.max_width);
        return {
          fps: clampInt(raw.fps ?? def.fps, 15, 60),
          max_width: Number(raw.max_width) === 0 ? 0 : (parsedWidth || def.max_width),
          quality: clampInt(raw.quality ?? def.quality, 40, 95),
        };
      }
    } catch (_) { /* ignore */ }
    return def;
  }
  function saveSettings() {
    try { localStorage.setItem(STORAGE.settings, JSON.stringify(state.settings)); } catch (_) { /* ignore */ }
  }
  function loadSensitivity() {
    const v = parseFloat(localStorage.getItem(STORAGE.sensitivity));
    return Number.isFinite(v) ? clamp(v, 0.3, 3) : 1;
  }
  function formatMbps(v) {
    return v >= 10 ? `${v.toFixed(1)} Mbps` : `${v.toFixed(2)} Mbps`;
  }
  function nowMs() { return performance.now(); }

  // ------------------------------------------------------------
  // Application state
  // ------------------------------------------------------------
  const state = {
    screen: 'connect',
    key: '',
    connected: false,
    connecting: false,
    reconnecting: false,
    reconnectAttempt: 0,
    fatalClose: false,
    lastNotice: '',
    helloSent: false,
    host: '',
    version: '',
    target: null,
    capture: {
      state: 'idle', message: '', target_label: '', width: 0, height: 0,
      source_width: 0, source_height: 0, encode_ms: 0, frame_seq: 0, fps_limit: 60,
    },
    config: { fps: 60, max_width: 1920, quality: 85 },
    gamepadInfo: { backend: 'off', label: '', reason: '', vigem_available: false },
    running: null,
    clients: 0,
    mouseMode: 'locked',
    sensitivity: 1,
    streamReady: false,
    fullscreen: false,
    settings: { fps: 60, max_width: 1920, quality: 85 },
    latencyMs: null,
    panels: { settings: false, help: false },
    input: {
      enabled: false,
      pointerLocked: false,
      keysDown: new Set(),
      buttonsDown: new Set(),
      relX: 0,
      relY: 0,
      absX: 0,
      absY: 0,
      absDirty: false,
      lastAbsX: -1,
      lastAbsY: -1,
    },
    pad: { connected: false, id: '', axes: [0, 0, 0, 0], buttons: new Array(17).fill(0), triggers: [0, 0] },
    padLastSent: 0,
  };

  const perf = {
    windowStart: 0,
    framesInWindow: 0,
    bytesInWindow: 0,
    decodeMsInWindow: 0,
    fpsDisplay: 0,
    mbpsDisplay: 0,
    decodeDisplay: 0,
    lastFrameAt: 0,
    totalFrames: 0,
  };

  // Non-reactive runtime handles
  let ws = null;
  let wsGeneration = 0;
  let pendingFrame = null;
  let decodingFrame = false;
  let decodeWorkers = [];
  let decodeWorkersState = 'unknown';
  let decodeRequestId = 0;
  let canvasCtx = null;
  let reconnectTimer = 0;
  let configSendTimer = 0;
  let toastTimer = 0;
  let pingTimer = 0;
  let statsTimer = 0;
  let lockHintShown = false;

  // DOM cache
  const els = {};

  function cacheEls() {
    const ids = [
      'screen-connect', 'screen-stream', 'stage', 'stream-canvas', 'stage-status', 'status-spinner',
      'status-icon', 'status-title', 'status-sub', 'control-overlay', 'control-title', 'control-sub',
      'overlay-play', 'overlay-mini', 'overlay-target', 'overlay-mode', 'hud-top', 'conn-pill', 'conn-label',
      'target-chip', 'target-name', 'running-chip', 'running-name', 'stat-latency', 'stat-fps',
      'stat-bitrate', 'stat-res', 'btn-fullscreen', 'btn-disconnect', 'dock-wrap', 'btn-control',
      'control-label', 'mouse-mode', 'gamepad-chip', 'gamepad-label', 'btn-settings', 'btn-help',
      'panel-settings', 'panel-help', 'help-pad-status', 'help-pad-title', 'help-pad-sub', 'help-backend',
      'help-backend-label', 'help-backend-reason', 'mapping-grid', 'mapping-note', 'reconnect-overlay',
      'reconnect-sub', 'toast', 'connect-form', 'code-input', 'connect-btn', 'connect-error',
      'host-address', 'val-width', 'val-fps', 'val-quality', 'val-sens', 'set-width', 'set-fps',
      'set-quality', 'set-sens', 'set-note',
    ];
    ids.forEach((id) => {
      const camel = id.replace(/-([a-z])/g, (_, c) => c.toUpperCase());
      els[camel] = $(id);
    });
    els.codeField = els.codeInput.closest('.code-field');
    els.canvas = els.streamCanvas;
    els.presetButtons = Array.from(document.querySelectorAll('[data-preset]'));
    els.modeButtons = Array.from(els.mouseMode.querySelectorAll('button[data-mode]'));
    els.closePanelButtons = Array.from(document.querySelectorAll('[data-close-panel]'));
    els.btnFullscreenUse = els.btnFullscreen.querySelector('use');
    els.statusIconUse = els.statusIcon.querySelector('use');
  }

  // ------------------------------------------------------------
  // Toasts & connection screen helpers
  // ------------------------------------------------------------
  function toast(text, duration = 2400) {
    if (!text) return;
    clearTimeout(toastTimer);
    els.toast.textContent = text;
    els.toast.hidden = false;
    toastTimer = setTimeout(() => { els.toast.hidden = true; }, duration);
  }

  function setConnectError(msg) {
    els.connectError.textContent = msg || '';
    if (msg) {
      els.codeField.classList.remove('shake');
      void els.codeField.offsetWidth;
      els.codeField.classList.add('shake');
    }
  }

  function setConnecting(on) {
    state.connecting = on;
    els.connectBtn.classList.toggle('is-loading', on);
    els.connectBtn.disabled = on;
    els.codeInput.disabled = on;
    els.connectBtn.querySelector('.btn-label').textContent = on ? '正在连接…' : '连接主机';
  }

  function updateConnectHost() {
    els.hostAddress.textContent = location.host || '127.0.0.1:8765';
  }

  async function fetchConnectInfo(key) {
    let res;
    try {
      res = await fetch(`/api/connect?key=${encodeURIComponent(key)}`, { cache: 'no-store' });
    } catch (_) {
      const err = new Error('无法访问主机：请确认 Mac 与 Windows 电脑在同一局域网，且启动器正在运行。');
      err.status = 0;
      throw err;
    }
    let data = null;
    try { data = await res.json(); } catch (_) { /* ignore */ }
    if (!res.ok || !data || data.ok === false) {
      let msg = (data && data.error) || '';
      if (!msg) {
        if (res.status === 401) msg = '配对码不正确，请核对启动器上的 6 位配对码。';
        else if (res.status === 429) msg = '尝试次数过多，请等待 1 分钟后重试。';
        else msg = `连接失败（HTTP ${res.status}）`;
      }
      const err = new Error(msg);
      err.status = res.status;
      throw err;
    }
    return data;
  }

  async function connectToHost(rawKey) {
    if (state.connecting) return;
    const key = normalizeCode(rawKey);
    if (key.length < 4) {
      setConnectError('请输入启动器上显示的配对码（6 位字母与数字）。');
      els.codeInput.focus();
      return;
    }
    setConnectError('');
    setConnecting(true);
    try {
      const info = await fetchConnectInfo(key);
      state.key = key;
      try { localStorage.setItem(STORAGE.lastKey, key); } catch (_) { /* ignore */ }
      applyServerSnapshot(info);
      setConnecting(false);
      openSocket(false);
    } catch (e) {
      setConnecting(false);
      setConnectError(e.message || '连接失败，请重试。');
      els.codeInput.focus();
      els.codeInput.select();
    }
  }

  // ------------------------------------------------------------
  // WebSocket lifecycle
  // ------------------------------------------------------------
  function sendJson(obj) {
    if (!ws || ws.readyState !== WebSocket.OPEN) return false;
    try { ws.send(JSON.stringify(obj)); return true; } catch (_) { return false; }
  }
  function sendInput(obj) {
    return sendJson(Object.assign({ type: 'input' }, obj));
  }
  function sendPing() {
    if (!state.connected) return;
    sendJson({ type: 'ping', t: nowMs() });
  }

  function openSocket(isReconnect) {
    if (ws) {
      try { ws.onclose = null; ws.close(); } catch (_) { /* ignore */ }
      ws = null;
    }
    const gen = ++wsGeneration;
    const scheme = location.protocol === 'https:' ? 'wss' : 'ws';
    const url = `${scheme}://${location.host}/api/ws?key=${encodeURIComponent(state.key)}`;
    let sock;
    try {
      sock = new WebSocket(url);
    } catch (e) {
      handleSocketClose({ code: 1006, reason: 'constructor failed' });
      return;
    }
    ws = sock;
    sock.binaryType = 'arraybuffer';
    sock.onopen = () => { if (gen === wsGeneration) onSocketOpen(isReconnect); };
    sock.onmessage = (ev) => { if (gen === wsGeneration) handleSocketMessage(ev); };
    sock.onclose = (ev) => { if (gen === wsGeneration) handleSocketClose(ev); };
    sock.onerror = () => { /* onclose follows */ };
  }

  function onSocketOpen(isReconnect) {
    state.connected = true;
    state.reconnecting = false;
    state.reconnectAttempt = 0;
    state.fatalClose = false;
    state.lastNotice = '';
    state.panels.settings = false;
    state.panels.help = false;
    els.panelSettings.hidden = true;
    els.panelHelp.hidden = true;
    els.reconnectOverlay.hidden = true;
    clearTimeout(reconnectTimer);

    resetInputLocal();
    releasePointerLock();
    state.streamReady = false;
    document.body.classList.remove('has-frame', 'pointer-locked', 'control-active');
    clearCanvas();
    resetPerf();

    showStreamScreen();
    // Apply this browser's saved stream preferences to the host.
    sendJson({ type: 'config', fps: state.settings.fps, max_width: state.settings.max_width, quality: state.settings.quality });
    sendPing();
    refreshUi();
    if (isReconnect) toast('已重新连接到 Windows 主机');
  }

  function handleSocketClose(ev) {
    if (state.screen !== 'stream') {
      state.connected = false;
      setConnecting(false);
      if (!state.connecting && els.connectBtn && !els.connectBtn.disabled) {
        setConnectError('与主机的串流连接未能建立，请确认主机在线后重试。');
      }
      return;
    }
    const wasConnected = state.connected;
    state.connected = false;
    // Stop local input state immediately.
    state.input.enabled = false;
    state.input.pointerLocked = false;
    document.body.classList.remove('pointer-locked', 'control-active');
    releaseInputLocal();
    releasePointerLock();
    clearPendingFrames();

    const kicked = ev && ev.code === 4001;
    if (state.fatalClose || kicked) {
      const msg = state.lastNotice || '主机已断开连接，请重新配对。';
      state.fatalClose = false;
      resetToConnect(msg);
      return;
    }
    if (wasConnected && state.screen === 'stream') {
      startReconnect();
    }
  }

  function resetToConnect(message) {
    clearTimeout(reconnectTimer);
    wsGeneration++;
    if (ws) { try { ws.onclose = null; ws.close(); } catch (_) { /* ignore */ } ws = null; }
    releasePointerLock();
    exitFullscreenSafe();
    clearPendingFrames();
    resetInputLocal();
    closePanels(true);
    state.connected = false;
    state.reconnecting = false;
    state.reconnectAttempt = 0;
    state.fatalClose = false;
    state.streamReady = false;
    state.screen = 'connect';
    document.body.classList.remove('has-frame', 'pointer-locked', 'control-active', 'is-fullscreen');
    els.screenStream.hidden = true;
    els.screenConnect.hidden = false;
    els.reconnectOverlay.hidden = true;
    els.codeInput.value = state.key || localStorage.getItem(STORAGE.lastKey) || '';
    setConnecting(false);
    setConnectError(message || '');
    setTimeout(() => { try { els.codeInput.focus(); els.codeInput.select(); } catch (_) { /* ignore */ } }, 80);
  }

  function disconnectManual() {
    if (ws && ws.readyState === WebSocket.OPEN) {
      sendInput({ kind: 'release_all' });
      try { ws.close(1000, 'client disconnect'); } catch (_) { /* ignore */ }
    }
    resetToConnect('');
  }

  function startReconnect() {
    if (state.reconnecting) return;
    state.reconnecting = true;
    state.reconnectAttempt = 0;
    els.reconnectOverlay.hidden = false;
    els.reconnectSub.textContent = `正在尝试重新连接 ${location.host}…`;
    refreshUi();
    scheduleReconnect();
  }

  function scheduleReconnect() {
    clearTimeout(reconnectTimer);
    reconnectTimer = setTimeout(async () => {
      if (!state.reconnecting) return;
      state.reconnectAttempt++;
      els.reconnectSub.textContent = `第 ${state.reconnectAttempt} 次尝试重新连接 ${location.host}…`;
      refreshUi();
      try {
        const info = await fetchConnectInfo(state.key);
        if (!state.reconnecting) return;
        applyServerSnapshot(info);
        openSocket(true);
      } catch (e) {
        if (e.status === 401 || e.status === 429) {
          resetToConnect(e.message || '配对码已失效，请在启动器查看新的配对码。');
          return;
        }
        if (state.reconnectAttempt >= 8) {
          resetToConnect('与主机的连接已断开，请确认启动器和局域网状态后重试。');
          return;
        }
        scheduleReconnect();
      }
    }, 1300);
  }

  // ------------------------------------------------------------
  // Server messages
  // ------------------------------------------------------------
  function handleSocketMessage(ev) {
    if (typeof ev.data === 'string') {
      let msg;
      try { msg = JSON.parse(ev.data); } catch (_) { return; }
      handleServerJson(msg);
    } else if (ev.data instanceof ArrayBuffer) {
      parseAndQueueFrame(ev.data);
    } else if (ev.data && typeof ev.data.arrayBuffer === 'function') {
      ev.data.arrayBuffer().then(parseAndQueueFrame).catch(() => {});
    }
  }

  function handleServerJson(msg) {
    if (!msg || typeof msg !== 'object') return;
    switch (msg.type) {
      case 'hello':
        state.helloSeen = true;
        applyServerSnapshot(msg);
        refreshUi();
        break;
      case 'status':
        applyServerSnapshot(msg);
        refreshUi();
        break;
      case 'capture_state':
        if (msg.capture) applyCapture(msg.capture);
        refreshUi();
        break;
      case 'config':
        onServerConfig(msg.config);
        break;
      case 'stats':
        if (msg.capture) applyCapture(msg.capture);
        if (msg.clients != null) state.clients = msg.clients;
        updateStatsUi();
        break;
      case 'pong': {
        const sent = Number(msg.t);
        if (Number.isFinite(sent)) {
          const rtt = Math.max(0, nowMs() - sent);
          state.latencyMs = state.latencyMs == null ? rtt : state.latencyMs * 0.72 + rtt * 0.28;
          updateStatsUi();
        }
        break;
      }
      case 'notice':
        if (msg.message) toast(msg.message, 3200);
        if (msg.fatal) {
          state.fatalClose = true;
          state.lastNotice = msg.message || '主机已断开连接';
        }
        break;
      case 'error':
        if (msg.message) toast(msg.message, 3200);
        break;
      default:
        break;
    }
  }

  function applyServerSnapshot(msg) {
    if (msg.host) state.host = msg.host;
    if (msg.version) state.version = msg.version;
    if (msg.clients != null) state.clients = msg.clients;
    if ('target' in msg) state.target = msg.target || null;
    if (msg.config) state.config = sanitizeServerConfig(msg.config);
    if (msg.gamepad) state.gamepadInfo = Object.assign({ backend: 'off', label: '', reason: '', vigem_available: false }, msg.gamepad);
    if ('running' in msg) state.running = msg.running || null;
    if (msg.capture) applyCapture(msg.capture);
  }

  function applyCapture(cap) {
    if (!cap) return;
    const prev = state.capture || {};
    const prevLabel = prev.target_label || '';
    const prevState = prev.state || 'idle';
    state.capture = Object.assign({}, prev, cap);
    let reset = false;
    if (state.capture.target_label && prevLabel && state.capture.target_label !== prevLabel) reset = true;
    if (state.capture.state === 'starting' && prevState !== 'starting') reset = true;
    if (reset) resetStreamForNewTarget(false);
  }

  function resetStreamForNewTarget(doRefresh = true) {
    state.streamReady = false;
    document.body.classList.remove('has-frame');
    clearCanvas();
    if (doRefresh) refreshUi();
  }

  function clearCanvas() {
    if (!els.canvas) return;
    if (canvasCtx) {
      try { canvasCtx.clearRect(0, 0, els.canvas.width, els.canvas.height); } catch (_) { /* ignore */ }
    }
  }

  function onServerConfig(cfg) {
    const c = sanitizeServerConfig(cfg);
    state.config = c;
    // If the user is not currently changing settings locally, follow the host's active config.
    if (!configSendTimer) {
      if (c.fps !== state.settings.fps || c.max_width !== state.settings.max_width || c.quality !== state.settings.quality) {
        state.settings = { fps: c.fps, max_width: c.max_width, quality: c.quality };
        saveSettings();
        setSettingsForm(state.settings);
      }
    }
    updateStatsUi();
  }

  // ------------------------------------------------------------
  // Frame pipeline (latest-frame-wins)
  // ------------------------------------------------------------
  function parseAndQueueFrame(buf) {
    if (!(buf instanceof ArrayBuffer) || buf.byteLength < 24) return;
    const dv = new DataView(buf);
    if (dv.getUint32(0, true) !== FRAME_MAGIC) return;
    const seq = dv.getUint32(4, true);
    const w = dv.getUint16(8, true);
    const h = dv.getUint16(10, true);
    const tileCount = dv.getUint16(20, true);
    if (w < 2 || h < 2 || tileCount < 1 || tileCount > 64) return;
    const tableEnd = 24 + tileCount * 8;
    if (tableEnd > buf.byteLength) return;
    const tiles = [];
    let cursor = tableEnd;
    let expectY = 0;
    let payloadBytes = 0;
    for (let i = 0; i < tileCount; i++) {
      const base = 24 + i * 8;
      const ty = dv.getUint16(base, true);
      const th = dv.getUint16(base + 2, true);
      const len = dv.getUint32(base + 4, true);
      if (th < 1 || ty !== expectY || len < 2 || cursor + len > buf.byteLength) return;
      tiles.push({ y: ty, h: th, offset: cursor, len });
      cursor += len;
      expectY += th;
      payloadBytes += len;
    }
    if (expectY !== h) return;
    pendingFrame = { buffer: buf, seq, w, h, tiles, payloadBytes, recvAt: nowMs() };
    pumpFrameDecode();
  }

  function clearPendingFrames() {
    pendingFrame = null;
  }

  async function decodeJpegBlob(blob) {
    if (hasCreateImageBitmap) {
      try {
        // Plain 1-arg createImageBitmap is measurably faster in Chromium than passing
        // color-space/premultiply options, and JPEG screen tiles have no alpha/EXIF anyway.
        return await createImageBitmap(blob);
      } catch (_) {
        return await decodeWithImage(blob);
      }
    }
    return await decodeWithImage(blob);
  }

  function closeDrawable(drawable) {
    try { if (drawable && typeof drawable.close === 'function') drawable.close(); } catch (_) { /* ignore */ }
  }

  // Two persistent Web Workers decode the JPEG strips in parallel (Blob construction +
  // createImageBitmap) and transfer the resulting ImageBitmaps back to the page. The main thread
  // only schedules the split and draws the bitmaps, so input/stats/UI never block on decode.
  function disableDecodeWorkers() {
    decodeWorkersState = 'broken';
    const entries = decodeWorkers;
    decodeWorkers = [];
    for (const entry of entries) {
      if (entry.pending) {
        const pending = entry.pending;
        entry.pending = null;
        pending.reject(new Error('decode worker disabled'));
      }
      try { entry.worker.terminate(); } catch (_) { /* ignore */ }
    }
  }

  function ensureDecodeWorkers() {
    if (decodeWorkersState === 'ready') return true;
    if (decodeWorkersState === 'broken') return false;
    if (typeof Worker !== 'function' || !hasCreateImageBitmap) {
      decodeWorkersState = 'broken';
      return false;
    }
    try {
      const source = `
        self.onmessage = async (event) => {
          const d = event.data;
          try {
            const blobs = d.tiles.map((t) => new Blob([new Uint8Array(d.buffer, t.off, t.len)], { type: 'image/jpeg' }));
            const results = await Promise.allSettled(blobs.map((b) => createImageBitmap(b)));
            const bitmaps = [];
            let failure = null;
            for (const r of results) {
              if (r.status === 'fulfilled') bitmaps.push(r.value);
              else failure = r.reason;
            }
            if (failure) {
              for (const bm of bitmaps) { try { bm.close(); } catch (_) {} }
              self.postMessage({ id: d.id, error: String((failure && failure.message) || failure) });
              return;
            }
            self.postMessage({ id: d.id, bitmaps }, bitmaps);
          } catch (err) {
            self.postMessage({ id: d.id, error: String((err && err.message) || err) });
          }
        };
      `;
      const url = URL.createObjectURL(new Blob([source], { type: 'text/javascript' }));
      const entries = [];
      decodeWorkers = entries;
      for (let i = 0; i < 2; i++) {
        const worker = new Worker(url);
        const entry = { worker, pending: null };
        worker.onmessage = (ev) => {
          const pending = entry.pending;
          const data = ev.data || {};
          if (!pending || data.id !== pending.id) return;
          entry.pending = null;
          if (data.error) pending.reject(new Error(data.error));
          else pending.resolve(Array.isArray(data.bitmaps) ? data.bitmaps : []);
        };
        worker.onerror = (ev) => {
          const pending = entry.pending;
          if (pending) {
            entry.pending = null;
            pending.reject(new Error((ev && ev.message) || 'decode worker error'));
          }
          disableDecodeWorkers();
        };
        entries.push(entry);
      }
      decodeWorkersState = 'ready';
      return true;
    } catch (_) {
      disableDecodeWorkers();
      return false;
    }
  }

  function postDecodeTask(entry, payload, transfer) {
    return new Promise((resolve, reject) => {
      if (!entry || entry.pending) {
        reject(new Error('decode worker unavailable'));
        return;
      }
      const id = ++decodeRequestId;
      entry.pending = { id, resolve, reject };
      try {
        entry.worker.postMessage({ id, ...payload }, transfer);
      } catch (err) {
        entry.pending = null;
        reject(err);
      }
    });
  }

  async function decodeWithWorkers(job) {
    const n = job.tiles.length;
    const workerCount = Math.min(decodeWorkers.length, n >= 2 ? 2 : 1);
    const perWorker = Math.ceil(n / workerCount);
    const tasks = [];
    for (let w = 0; w < workerCount; w++) {
      const startIdx = w * perWorker;
      const endIdx = w === workerCount - 1 ? n : Math.min(n, startIdx + perWorker);
      if (startIdx >= endIdx) continue;
      const first = job.tiles[startIdx];
      const last = job.tiles[endIdx - 1];
      const start = first.offset;
      const end = last.offset + last.len;
      const buffer = job.buffer.slice(start, end);
      const metas = [];
      for (let i = startIdx; i < endIdx; i++) {
        const tile = job.tiles[i];
        metas.push({ off: tile.offset - start, len: tile.len });
      }
      tasks.push({
        entry: decodeWorkers[w],
        payload: { tiles: metas, buffer },
        transfer: [buffer],
      });
    }
    const settled = await Promise.allSettled(tasks.map((t) => postDecodeTask(t.entry, t.payload, t.transfer)));
    const batches = [];
    let failure = null;
    let count = 0;
    for (const s of settled) {
      if (s.status === 'fulfilled') {
        batches.push(s.value);
        count += s.value.length;
      } else {
        failure = s.reason;
      }
    }
    if (failure || count !== n) {
      for (const batch of batches) for (const drawable of batch) closeDrawable(drawable);
      throw failure || new Error('decode worker returned incomplete tiles');
    }
    return batches.flat();
  }

  async function decodeOnMain(job) {
    const drawables = [];
    try {
      return await Promise.all(job.tiles.map(async (tile) => {
        const blob = new Blob([new Uint8Array(job.buffer, tile.offset, tile.len)], { type: 'image/jpeg' });
        const drawable = await decodeJpegBlob(blob);
        drawables.push(drawable);
        return drawable;
      }));
    } catch (err) {
      for (const drawable of drawables) closeDrawable(drawable);
      throw err;
    }
  }

  async function decodeFrameTiles(job) {
    if (decodeWorkersState !== 'broken' && ensureDecodeWorkers()) {
      try {
        return await decodeWithWorkers(job);
      } catch (err) {
        console.warn('[LumaPlay] worker decode failed, falling back to main thread:', err);
        disableDecodeWorkers();
      }
    }
    return await decodeOnMain(job);
  }

  async function pumpFrameDecode() {
    if (decodingFrame) return;
    decodingFrame = true;
    try {
      while (pendingFrame) {
        const job = pendingFrame;
        pendingFrame = null;
        let drawables = [];
        try {
          drawables = await decodeFrameTiles(job);
          if (state.screen !== 'stream') continue;
          drawFrame(job, drawables);
        } catch (err) {
          console.warn('[LumaPlay] frame decode failed:', err);
        } finally {
          for (const drawable of drawables) closeDrawable(drawable);
        }
      }
    } finally {
      decodingFrame = false;
    }
    if (pendingFrame) pumpFrameDecode();
  }

  function decodeWithImage(blob) {
    return new Promise((resolve, reject) => {
      const url = URL.createObjectURL(blob);
      const img = new Image();
      img.onload = () => { URL.revokeObjectURL(url); resolve(img); };
      img.onerror = () => { URL.revokeObjectURL(url); reject(new Error('image decode error')); };
      img.src = url;
    });
  }

  function drawFrame(job, drawables) {
    const canvas = els.canvas;
    if (!canvasCtx) {
      canvasCtx = canvas.getContext('2d', { alpha: false, desynchronized: true });
    }
    if (canvas.width !== job.w || canvas.height !== job.h) {
      canvas.width = job.w;
      canvas.height = job.h;
    }
    try {
      for (let i = 0; i < job.tiles.length; i++) {
        const tile = job.tiles[i];
        canvasCtx.drawImage(drawables[i], 0, tile.y, job.w, tile.h);
      }
    } catch (_) {
      return;
    }
    const t = nowMs();
    const first = !state.streamReady;
    if (first) {
      state.streamReady = true;
      document.body.classList.add('has-frame');
      perf.windowStart = 0;
      updateStatusOverlay();
      refreshUi();
    }
    perf.framesInWindow++;
    perf.bytesInWindow += job.payloadBytes;
    perf.decodeMsInWindow += Math.max(0, t - job.recvAt);
    perf.lastFrameAt = t;
    perf.totalFrames++;
  }

  function resetPerf() {
    perf.windowStart = 0;
    perf.framesInWindow = 0;
    perf.bytesInWindow = 0;
    perf.decodeMsInWindow = 0;
    perf.fpsDisplay = 0;
    perf.mbpsDisplay = 0;
    perf.decodeDisplay = 0;
    perf.lastFrameAt = 0;
    state.latencyMs = null;
  }

  function tickStats() {
    if (state.screen === 'stream' && state.connected) {
      const t = nowMs();
      if (!perf.windowStart) perf.windowStart = t;
      const dt = (t - perf.windowStart) / 1000;
      if (dt >= 0.45) {
        perf.fpsDisplay = perf.framesInWindow / dt;
        perf.mbpsDisplay = (perf.bytesInWindow * 8) / dt / 1e6;
        perf.decodeDisplay = perf.framesInWindow ? perf.decodeMsInWindow / perf.framesInWindow : 0;
        perf.framesInWindow = 0;
        perf.bytesInWindow = 0;
        perf.decodeMsInWindow = 0;
        perf.windowStart = t;
      }
    }
    updateStatsUi();
  }

  // ------------------------------------------------------------
  // Input: keyboard / mouse / pointer lock
  // ------------------------------------------------------------
  function resetInputLocal() {
    state.input.enabled = false;
    state.input.pointerLocked = false;
    state.input.keysDown.clear();
    state.input.buttonsDown.clear();
    state.input.relX = 0;
    state.input.relY = 0;
    state.input.absDirty = false;
    state.input.lastAbsX = -1;
    state.input.lastAbsY = -1;
  }

  function releaseInputLocal() {
    state.input.keysDown.clear();
    state.input.buttonsDown.clear();
    state.input.relX = 0;
    state.input.relY = 0;
    state.input.absDirty = false;
  }

  function releaseInputs() {
    releaseInputLocal();
    if (state.connected) sendInput({ kind: 'release_all' });
  }

  function releasePointerLock() {
    try {
      if (document.pointerLockElement) document.exitPointerLock();
    } catch (_) { /* ignore */ }
  }

  function requestFullscreenSafe() {
    const root = document.documentElement;
    try {
      if (root.requestFullscreen) {
        const p = root.requestFullscreen();
        if (p && p.catch) p.catch(() => {});
      } else if (root.webkitRequestFullscreen) {
        root.webkitRequestFullscreen();
      }
    } catch (_) { /* ignore */ }
  }

  function exitFullscreenSafe() {
    try {
      if (document.fullscreenElement && document.exitFullscreen) {
        const p = document.exitFullscreen();
        if (p && p.catch) p.catch(() => {});
      } else if (document.webkitFullscreenElement && document.webkitExitFullscreen) {
        document.webkitExitFullscreen();
      }
    } catch (_) { /* ignore */ }
  }

  function toggleFullscreen() {
    if (document.fullscreenElement || document.webkitFullscreenElement) exitFullscreenSafe();
    else requestFullscreenSafe();
  }

  function requestPointerLockSafe() {
    const el = els.canvas;
    if (!el.requestPointerLock) {
      toast('当前浏览器不支持鼠标锁定，请切换到「桌面鼠标」模式。');
      return;
    }
    const plain = () => {
      try {
        const p = el.requestPointerLock();
        if (p && typeof p.catch === 'function') {
          p.catch(() => toast('鼠标锁定被浏览器阻止，请直接点击画面重试。'));
        }
      } catch (err) {
        toast('鼠标锁定失败：请直接点击画面，或切换到「桌面鼠标」模式。');
      }
    };
    try {
      const p = el.requestPointerLock({ unadjustedMovement: true });
      if (p && typeof p.catch === 'function') {
        p.catch(() => plain());
      }
    } catch (_) {
      plain();
    }
  }

  function isTypingTarget(t) {
    if (!t) return false;
    const tag = t.tagName;
    return tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT' || t.isContentEditable;
  }

  function controlShouldReceiveKeys() {
    if (state.screen !== 'stream' || !state.connected || state.reconnecting) return false;
    if (!state.input.enabled) return false;
    if (isTypingTarget(document.activeElement)) return false;
    if (state.input.pointerLocked) return true;
    if (state.mouseMode !== 'desktop') return false;
    if (state.panels.settings || state.panels.help) return false;
    const ae = document.activeElement;
    return ae === els.canvas || ae === document.body || ae === null;
  }

  function activateControl(useFullscreen) {
    if (state.screen !== 'stream' || !state.connected || state.reconnecting || !state.streamReady) return;
    if (state.capture.state !== 'running') return;
    closePanels(true);
    if (state.mouseMode === 'locked') {
      requestPointerLockSafe();
      if (useFullscreen) requestFullscreenSafe();
    } else {
      if (useFullscreen) requestFullscreenSafe();
      state.input.enabled = true;
      try { els.canvas.focus({ preventScroll: true }); } catch (_) { /* ignore */ }
      sendInput({ kind: 'focus' });
      refreshUi();
    }
  }

  function deactivateControl() {
    if (document.pointerLockElement) {
      try { document.exitPointerLock(); } catch (_) { /* ignore */ }
    }
    state.input.enabled = false;
    state.input.pointerLocked = false;
    releaseInputs();
    refreshUi();
  }

  function toggleControl() {
    if (state.input.enabled) deactivateControl();
    else activateControl(false);
  }

  function setMouseMode(mode) {
    if (mode !== 'locked' && mode !== 'desktop') return;
    if (state.mouseMode === mode) return;
    releaseInputs();
    const wasLocked = !!document.pointerLockElement;
    state.mouseMode = mode;
    state.input.enabled = false;
    state.input.pointerLocked = false;
    try { localStorage.setItem(STORAGE.mouseMode, mode); } catch (_) { /* ignore */ }
    if (wasLocked) releasePointerLock();
    refreshUi();
    toast(mode === 'locked' ? '已切换为「鼠标锁定」：点击画面锁定鼠标' : '已切换为「桌面鼠标」：点击画面后可直接操作远程桌面');
  }

  function onPointerLockChange() {
    const locked = document.pointerLockElement === els.canvas;
    const was = state.input.pointerLocked;
    state.input.pointerLocked = locked;
    if (locked) {
      if (state.mouseMode !== 'locked') {
        releasePointerLock();
        return;
      }
      state.input.enabled = true;
      try { els.canvas.focus({ preventScroll: true }); } catch (_) { /* ignore */ }
      sendInput({ kind: 'focus' });
      if (!lockHintShown) {
        lockHintShown = true;
        toast('鼠标已锁定 · 按 Esc 释放鼠标并暂停键鼠控制', 3000);
      }
    } else if (was) {
      if (state.mouseMode === 'locked') {
        state.input.enabled = false;
        releaseInputs();
      }
    }
    refreshUi();
  }

  function canvasCoords(ev) {
    const rect = els.canvas.getBoundingClientRect();
    if (rect.width <= 0 || rect.height <= 0) return null;
    return {
      x: clamp((ev.clientX - rect.left) / rect.width, 0, 1),
      y: clamp((ev.clientY - rect.top) / rect.height, 0, 1),
    };
  }

  function flushAbsMouse(force = false) {
    if (!state.connected || !state.input.enabled || state.mouseMode !== 'desktop') {
      state.input.absDirty = false;
      return;
    }
    if (!state.input.absDirty && !force) return;
    const x = state.input.absX;
    const y = state.input.absY;
    state.input.absDirty = false;
    if (!force && Math.abs(x - state.input.lastAbsX) < 0.0004 && Math.abs(y - state.input.lastAbsY) < 0.0004) return;
    state.input.lastAbsX = x;
    state.input.lastAbsY = y;
    sendInput({ kind: 'mouse_move', x: Math.round(x * 10000) / 10000, y: Math.round(y * 10000) / 10000 });
  }

  function flushMouse() {
    if (!state.connected || !state.input.enabled) {
      state.input.relX = 0;
      state.input.relY = 0;
      state.input.absDirty = false;
      return;
    }
    if (state.input.pointerLocked) {
      const dx = state.input.relX;
      const dy = state.input.relY;
      state.input.relX = 0;
      state.input.relY = 0;
      if (Math.abs(dx) > 0.01 || Math.abs(dy) > 0.01) {
        sendInput({ kind: 'mouse_rel', dx: Math.round(dx * 100) / 100, dy: Math.round(dy * 100) / 100 });
      }
    } else if (state.mouseMode === 'desktop') {
      flushAbsMouse(false);
    }
  }

  function onCanvasMouseDown(ev) {
    if (state.screen !== 'stream' || !state.connected || state.reconnecting) return;
    if (state.panels.settings || state.panels.help) {
      closePanels(true);
      ev.preventDefault();
      return;
    }
    if (!state.input.enabled) {
      ev.preventDefault();
      activateControl(false);
      return;
    }
    if (state.mouseMode === 'desktop') {
      const p = canvasCoords(ev);
      if (p) {
        state.input.absX = p.x;
        state.input.absY = p.y;
        state.input.absDirty = true;
        flushAbsMouse(true);
      }
    } else if (!state.input.pointerLocked) {
      return;
    }
    ev.preventDefault();
    const btn = typeof ev.button === 'number' ? ev.button : 0;
    if (state.input.buttonsDown.has(btn)) return;
    state.input.buttonsDown.add(btn);
    sendInput({ kind: 'mouse_button', button: btn, action: 'down' });
  }

  function onWindowMouseUp(ev) {
    if (state.screen !== 'stream') return;
    const btn = typeof ev.button === 'number' ? ev.button : 0;
    if (!state.input.buttonsDown.has(btn)) return;
    state.input.buttonsDown.delete(btn);
    sendInput({ kind: 'mouse_button', button: btn, action: 'up' });
  }

  function onDocumentMouseMove(ev) {
    if (state.screen !== 'stream' || !state.connected || !state.input.enabled) return;
    if (state.input.pointerLocked) {
      const mx = Number(ev.movementX) || 0;
      const my = Number(ev.movementY) || 0;
      state.input.relX += mx * state.sensitivity;
      state.input.relY += my * state.sensitivity;
      return;
    }
    if (state.mouseMode === 'desktop' && ev.target === els.canvas) {
      const p = canvasCoords(ev);
      if (p) {
        state.input.absX = p.x;
        state.input.absY = p.y;
        state.input.absDirty = true;
      }
    }
  }

  function onCanvasWheel(ev) {
    if (state.screen !== 'stream' || !state.connected || !state.input.enabled) return;
    if (!state.input.pointerLocked && state.mouseMode !== 'desktop') return;
    ev.preventDefault();
    let dx = Number(ev.deltaX) || 0;
    let dy = Number(ev.deltaY) || 0;
    if (ev.deltaMode === 1) { dx *= 16; dy *= 16; }
    else if (ev.deltaMode === 2) { dx *= 120; dy *= 120; }
    sendInput({ kind: 'wheel', dx: Math.round(clamp(dx, -1200, 1200)), dy: Math.round(clamp(dy, -1200, 1200)) });
  }

  function onKeyDown(ev) {
    if (state.screen !== 'stream') return;
    if (ev.code === 'Escape' && (state.panels.settings || state.panels.help)) {
      closePanels();
      ev.preventDefault();
      ev.stopPropagation();
      return;
    }
    if (!controlShouldReceiveKeys()) return;
    if (!ev.code) return;
    ev.preventDefault();
    ev.stopPropagation();
    if (state.input.keysDown.has(ev.code)) return;
    state.input.keysDown.add(ev.code);
    sendInput({ kind: 'key', code: ev.code, action: 'down', key: typeof ev.key === 'string' && ev.key.length <= 24 ? ev.key : '' });
  }

  function onKeyUp(ev) {
    if (state.screen !== 'stream') return;
    if (!state.input.keysDown.has(ev.code)) return;
    ev.preventDefault();
    ev.stopPropagation();
    state.input.keysDown.delete(ev.code);
    sendInput({ kind: 'key', code: ev.code, action: 'up' });
  }

  // ------------------------------------------------------------
  // Gamepad bridge (Gamepad API → host)
  // ------------------------------------------------------------
  function pollGamepad(now) {
    if (state.screen !== 'stream' || !state.connected || state.reconnecting) return;
    if (typeof navigator.getGamepads !== 'function') return;
    let pad = null;
    let list = [];
    try { list = navigator.getGamepads() || []; } catch (_) { return; }
    for (let i = 0; i < list.length; i++) {
      const p = list[i];
      if (p && p.connected) { pad = p; break; }
    }
    if (!pad) {
      if (state.pad.connected) {
        state.pad = { connected: false, id: '', axes: [0, 0, 0, 0], buttons: new Array(17).fill(0), triggers: [0, 0] };
        sendInput({ kind: 'gamepad', connected: false });
        state.padLastSent = 0;
        refreshPadUi();
      }
      return;
    }
    const axes = [0, 1, 2, 3].map((i) => {
      const v = Number(pad.axes && pad.axes[i]);
      if (!Number.isFinite(v)) return 0;
      return Math.abs(v) < 0.035 ? 0 : clamp(v, -1, 1);
    });
    const buttons = new Array(17).fill(0);
    const src = pad.buttons || [];
    for (let i = 0; i < 17; i++) {
      const b = src[i];
      let v = 0;
      if (b && typeof b === 'object') v = b.value != null ? Number(b.value) : (b.pressed ? 1 : 0);
      else if (b != null) v = Number(b);
      buttons[i] = Number.isFinite(v) ? clamp(v, 0, 1) : 0;
    }
    const triggers = [buttons[6], buttons[7]];
    const prev = state.pad;
    const changed = !prev.connected || prev.id !== (pad.id || '标准手柄')
      || axes.some((v, i) => Math.abs(v - prev.axes[i]) > 0.015)
      || buttons.some((v, i) => Math.abs(v - prev.buttons[i]) > 0.015);
    state.pad = { connected: true, id: pad.id || '标准手柄', axes, buttons, triggers };
    if (changed && (prev.connected !== true || prev.id !== state.pad.id)) refreshPadUi();
    const interval = changed ? 16 : 34;
    if (!state.padLastSent || now - state.padLastSent >= interval) {
      state.padLastSent = now;
      sendInput({ kind: 'gamepad', connected: true, axes, buttons, triggers, id: state.pad.id });
    }
  }

  // ------------------------------------------------------------
  // Settings / panels / stats UI
  // ------------------------------------------------------------
  function updateSettingsLabels() {
    const w = parseInt(els.setWidth.value, 10);
    els.valWidth.textContent = w === 0 ? '原始' : `${w} px`;
    const f = parseInt(els.setFps.value, 10);
    els.valFps.textContent = `${f} FPS`;
    const q = parseInt(els.setQuality.value, 10);
    els.valQuality.textContent = `${q}`;
    updatePresetHighlight();
  }

  function updatePresetHighlight() {
    const f = parseInt(els.setFps.value, 10);
    const w = parseInt(els.setWidth.value, 10);
    const q = parseInt(els.setQuality.value, 10);
    els.presetButtons.forEach((btn) => {
      const p = PRESETS[btn.dataset.preset];
      btn.classList.toggle('active', !!p && p.fps === f && p.max_width === w && p.quality === q);
    });
  }

  function setSettingsForm(s) {
    let best = WIDTH_OPTIONS[0];
    if (s.max_width > 0) {
      best = WIDTH_OPTIONS.slice(1).reduce((a, b) => (Math.abs(b - s.max_width) < Math.abs(a - s.max_width) ? b : a), WIDTH_OPTIONS[1]);
    }
    els.setWidth.value = String(best);
    els.setFps.value = String(clampInt(s.fps, 15, 60));
    els.setQuality.value = String(clampInt(s.quality, 40, 95));
    updateSettingsLabels();
  }

  function readSettingsForm() {
    return {
      fps: clampInt(els.setFps.value, 15, 60),
      max_width: sanitizeWidth(els.setWidth.value),
      quality: clampInt(els.setQuality.value, 40, 95),
    };
  }

  function scheduleConfigSend() {
    state.settings = readSettingsForm();
    saveSettings();
    updateSettingsLabels();
    clearTimeout(configSendTimer);
    configSendTimer = setTimeout(() => {
      configSendTimer = 0;
      sendJson({ type: 'config', fps: state.settings.fps, max_width: state.settings.max_width, quality: state.settings.quality });
    }, 180);
    updateStatsUi();
  }

  function applyPreset(name) {
    const p = PRESETS[name];
    if (!p) return;
    state.settings = { fps: p.fps, max_width: p.max_width, quality: p.quality };
    saveSettings();
    setSettingsForm(state.settings);
    clearTimeout(configSendTimer);
    configSendTimer = 0;
    sendJson({ type: 'config', fps: p.fps, max_width: p.max_width, quality: p.quality });
    updateStatsUi();
  }

  function syncPanelButtons() {
    els.btnSettings.classList.toggle('active', state.panels.settings);
    els.btnHelp.classList.toggle('active', state.panels.help);
  }

  function togglePanel(name) {
    if (state.screen !== 'stream') return;
    const next = !state.panels[name];
    closePanels(true);
    if (next) {
      state.panels[name] = true;
      els.panelSettings.hidden = name !== 'settings';
      els.panelHelp.hidden = name !== 'help';
    }
    syncPanelButtons();
    if (!next) {
      if (state.input.enabled && state.mouseMode === 'desktop' && !state.reconnecting) {
        try { els.canvas.focus({ preventScroll: true }); } catch (_) { /* ignore */ }
      }
    }
  }

  function closePanels(keepFocusControl = false) {
    const had = state.panels.settings || state.panels.help;
    state.panels.settings = false;
    state.panels.help = false;
    if (els.panelSettings) els.panelSettings.hidden = true;
    if (els.panelHelp) els.panelHelp.hidden = true;
    if (els.btnSettings) syncPanelButtons();
    if (had && !keepFocusControl && state.screen === 'stream' && state.input.enabled && state.mouseMode === 'desktop' && !state.reconnecting) {
      try { els.canvas.focus({ preventScroll: true }); } catch (_) { /* ignore */ }
    }
  }

  function updateStatsUi() {
    if (!els.statLatency) return;
    els.statLatency.textContent = state.latencyMs != null ? `${Math.max(0, Math.round(state.latencyMs))} ms` : '—';
    const running = state.capture.state === 'running';
    const streaming = state.connected && state.streamReady && running;
    if (streaming) {
      els.statFps.textContent = perf.fpsDisplay >= 0.5 ? `${Math.round(perf.fpsDisplay)} FPS` : '静止';
      els.statBitrate.textContent = perf.mbpsDisplay >= 0.005 ? formatMbps(perf.mbpsDisplay) : '0 Mbps';
    } else {
      els.statFps.textContent = '—';
      els.statBitrate.textContent = '—';
    }
    const c = state.capture;
    els.statRes.textContent = c.width && c.height ? `${c.width}×${c.height}` : '—';
    const enc = Number(c.encode_ms) || 0;
    if (c.width && c.height) {
      els.setNote.textContent = `主机编码耗时约 ${enc.toFixed(1)} ms · 目标 ${state.config.fps} FPS · 输出 ${c.width}×${c.height}（源 ${c.source_width}×${c.source_height}）`;
    } else {
      const w = state.config.max_width === 0 ? '原始分辨率' : `${state.config.max_width} px`;
      els.setNote.textContent = `调整会立即应用到正在运行的串流。主机当前 ${w} · ${state.config.fps} FPS · 画质 ${state.config.quality}。`;
    }
  }

  function refreshPadUi() {
    if (!els.gamepadChip) return;
    const backend = (state.gamepadInfo && state.gamepadInfo.backend) || 'off';
    const pad = state.pad;
    const connected = !!pad.connected;
    els.gamepadChip.classList.toggle('connected', connected && backend !== 'off');
    let text;
    if (backend === 'off') text = '手柄输入已关闭';
    else if (connected) text = backend === 'vigem' ? '手柄 · Xbox 虚拟手柄' : '手柄 · 键鼠映射';
    else text = backend === 'vigem' ? '等待手柄 · ViGEm 就绪' : '未检测到手柄 · 键鼠映射';
    els.gamepadChip.title = connected ? `浏览器已识别手柄：${pad.id}` : '在 Mac 上连接手柄后按任意键';
    els.gamepadLabel.textContent = text;

    els.helpPadStatus.classList.toggle('connected', connected);
    if (connected) {
      els.helpPadTitle.textContent = '已检测到手柄';
      const id = pad.id || '标准手柄';
      els.helpPadSub.textContent = id.length > 72 ? `${id.slice(0, 72)}…` : id;
    } else {
      els.helpPadTitle.textContent = '未检测到手柄';
      els.helpPadSub.textContent = '通过 USB 或蓝牙连接手柄，然后按任意键';
    }
  }

  function updateBackendUi() {
    const info = state.gamepadInfo || {};
    const backend = info.backend || 'off';
    const label = info.label || (backend === 'vigem' ? 'Xbox 360 虚拟手柄' : backend === 'keyboard' ? '键鼠映射模式' : '已关闭');
    els.helpBackendLabel.textContent = label;
    els.helpBackendReason.textContent = info.reason || '';
    els.helpBackend.classList.toggle('vigem', backend === 'vigem');
    els.mappingGrid.classList.toggle('dim', backend === 'vigem');
    els.mappingNote.textContent = backend === 'vigem'
      ? '主机已启用原生 Xbox 360 虚拟手柄：游戏会把它识别为标准 XInput 手柄，下方键鼠映射不会生效。'
      : '当前为主机「键鼠映射」模式；在 Windows 安装 ViGEmBus 驱动并重启启动器后，会自动升级为原生 Xbox 360 虚拟手柄。';
    refreshPadUi();
  }

  function updateConnUi() {
    const reconnecting = state.reconnecting || (!state.connected && state.screen === 'stream');
    els.connLabel.textContent = reconnecting ? '重连中' : (state.connected ? '已连接' : '未连接');
    els.connPill.classList.toggle('reconnecting', reconnecting);
    els.reconnectOverlay.hidden = !(state.reconnecting && state.screen === 'stream');
  }

  function updateTargetUi() {
    const label = state.capture.target_label || (state.target && state.target.label) || '等待主机画面';
    els.targetName.textContent = label;
    els.targetChip.title = `当前采集目标：${label}`;
    els.overlayTarget.textContent = label;
    if (state.running) {
      els.runningChip.hidden = false;
      els.runningName.textContent = `正在运行：${state.running.name}`;
    } else {
      els.runningChip.hidden = true;
      els.runningName.textContent = '';
    }
  }

  function updateControlUi() {
    const lockedMode = state.mouseMode === 'locked';
    els.modeButtons.forEach((b) => b.classList.toggle('active', b.dataset.mode === state.mouseMode));
    els.overlayMode.textContent = lockedMode ? '鼠标锁定（相对位移）' : '桌面鼠标（直接点击）';
    els.controlTitle.textContent = lockedMode ? '点击画面开始控制' : '点击画面启用桌面控制';
    els.controlSub.innerHTML = lockedMode
      ? '鼠标将被锁定用于游戏，按 <kbd>Esc</kbd> 可随时释放。键盘、鼠标与手柄输入会直接发送到 Windows 主机。'
      : '鼠标指针会直接点击 Windows 桌面；键盘输入将发送到主机。适合启动器、2D 游戏与网页操作。';
    els.overlayPlay.querySelector('span').textContent = lockedMode ? '全屏开玩' : '全屏并启用';
    els.overlayMini.textContent = '仅启用控制';

    document.body.classList.toggle('pointer-locked', !!state.input.pointerLocked);
    document.body.classList.toggle('control-active', !!state.input.enabled);

    if (state.input.enabled) {
      els.btnControl.classList.add('on');
      els.btnControl.classList.remove('accent');
      els.controlLabel.textContent = lockedMode ? '鼠标已锁定' : '停止控制';
    } else {
      els.btnControl.classList.remove('on');
      els.btnControl.classList.add('accent');
      els.controlLabel.textContent = lockedMode ? '开始控制' : '启用桌面控制';
    }
  }

  function showStageStatus(kind, title, sub) {
    els.stageStatus.hidden = false;
    els.statusTitle.textContent = title;
    els.statusSub.textContent = sub || '';
    const loading = kind === 'loading';
    els.statusSpinner.hidden = !loading;
    els.statusIcon.hidden = loading;
    els.statusIcon.classList.toggle('warn', kind === 'warn');
    els.statusIcon.classList.toggle('error', kind === 'error');
    els.statusIconUse.setAttribute('href', kind === 'error' ? '#i-info' : '#i-monitor');
  }

  function updateStatusOverlay() {
    if (!els.stageStatus) return;
    if (state.screen !== 'stream') {
      els.controlOverlay.hidden = true;
      return;
    }
    const c = state.capture;
    const st = c.state || 'idle';
    let showControl = false;
    if (st === 'running') {
      if (!state.streamReady) {
        showStageStatus('loading', '正在接收主机画面…', '首帧即将到达 · 正在解码画面');
      } else {
        els.stageStatus.hidden = true;
        showControl = !state.input.enabled && state.connected && !state.reconnecting;
      }
    } else if (st === 'starting' || st === 'idle') {
      showStageStatus('loading', st === 'starting' ? '正在切换采集目标…' : '正在启动画面采集…', c.message || '请稍候');
    } else if (st === 'stopped') {
      showStageStatus('warn', '主机已暂停画面串流', '请在 Windows 启动器中恢复画面串流，画面会自动回来。');
    } else if (st === 'closed') {
      showStageStatus('warn', '目标窗口已关闭', '主机正在切回桌面画面，或请在启动器中选择新的采集目标。');
    } else if (st === 'error') {
      showStageStatus('error', '画面采集出错', c.message || '请在 Windows 启动器中检查采集目标。');
    } else {
      showStageStatus('loading', '正在连接主机画面…', '');
    }
    els.controlOverlay.hidden = !showControl;
  }

  function refreshUi() {
    if (!els.screenStream) return;
    updateConnUi();
    updateTargetUi();
    updateControlUi();
    updateStatusOverlay();
    updateBackendUi();
    updateStatsUi();
    syncPanelButtons();
  }

  function showStreamScreen() {
    state.screen = 'stream';
    els.screenConnect.hidden = true;
    els.screenStream.hidden = false;
    refreshUi();
  }

  function syncFullscreenUi() {
    const fs = !!(document.fullscreenElement || document.webkitFullscreenElement);
    state.fullscreen = fs;
    document.body.classList.toggle('is-fullscreen', fs);
    if (els.btnFullscreenUse) els.btnFullscreenUse.setAttribute('href', fs ? '#i-shrink' : '#i-fullscreen');
  }

  // ------------------------------------------------------------
  // Event wiring
  // ------------------------------------------------------------
  function bindEvents() {
    // Connect form
    els.codeInput.addEventListener('input', () => {
      const pos = els.codeInput.selectionStart;
      const clean = normalizeCode(els.codeInput.value);
      if (els.codeInput.value !== clean) {
        els.codeInput.value = clean;
        try { els.codeInput.setSelectionRange(Math.min(pos, clean.length), Math.min(pos, clean.length)); } catch (_) { /* ignore */ }
      }
      if (els.connectError.textContent) els.connectError.textContent = '';
    });
    els.codeInput.addEventListener('keydown', (ev) => {
      if (ev.key === 'Enter') {
        ev.preventDefault();
        connectToHost(els.codeInput.value);
      }
    });
    els.connectForm.addEventListener('submit', (ev) => {
      ev.preventDefault();
      connectToHost(els.codeInput.value);
    });

    // Stream chrome
    els.btnDisconnect.addEventListener('click', disconnectManual);
    els.btnFullscreen.addEventListener('click', toggleFullscreen);
    els.btnControl.addEventListener('click', toggleControl);
    els.overlayPlay.addEventListener('click', () => activateControl(true));
    els.overlayMini.addEventListener('click', () => activateControl(false));
    els.modeButtons.forEach((b) => b.addEventListener('click', () => setMouseMode(b.dataset.mode)));
    els.btnSettings.addEventListener('click', () => togglePanel('settings'));
    els.btnHelp.addEventListener('click', () => togglePanel('help'));
    els.closePanelButtons.forEach((b) => b.addEventListener('click', () => closePanels()));

    // Panels: clicking outside closes them
    document.addEventListener('mousedown', (ev) => {
      if (!(state.panels.settings || state.panels.help)) return;
      const t = ev.target;
      if (t && t.closest && t.closest('#panel-settings, #panel-help, #btn-settings, #btn-help')) return;
      closePanels();
    }, true);

    // Settings controls
    [els.setWidth, els.setFps, els.setQuality].forEach((el) => {
      el.addEventListener('input', scheduleConfigSend);
      el.addEventListener('change', scheduleConfigSend);
    });
    els.presetButtons.forEach((b) => b.addEventListener('click', () => applyPreset(b.dataset.preset)));
    els.setSens.addEventListener('input', () => {
      state.sensitivity = clamp(parseFloat(els.setSens.value) || 1, 0.3, 3);
      els.valSens.textContent = `${state.sensitivity.toFixed(2)}×`;
      try { localStorage.setItem(STORAGE.sensitivity, String(state.sensitivity)); } catch (_) { /* ignore */ }
    });

    // Canvas / stage mouse
    els.canvas.addEventListener('mousedown', onCanvasMouseDown);
    els.canvas.addEventListener('wheel', onCanvasWheel, { passive: false });
    els.stage.addEventListener('contextmenu', (ev) => ev.preventDefault());
    window.addEventListener('mouseup', onWindowMouseUp);
    window.addEventListener('mousemove', onDocumentMouseMove);

    // Keyboard
    window.addEventListener('keydown', onKeyDown, true);
    window.addEventListener('keyup', onKeyUp, true);

    // Pointer lock / fullscreen
    document.addEventListener('pointerlockchange', onPointerLockChange);
    document.addEventListener('pointerlockerror', () => {
      toast('鼠标锁定失败：请直接点击画面重试，或切换到「桌面鼠标」模式。');
    });
    document.addEventListener('fullscreenchange', syncFullscreenUi);
    document.addEventListener('webkitfullscreenchange', syncFullscreenUi);

    // Focus / visibility safety
    window.addEventListener('blur', () => {
      if (state.screen === 'stream') {
        releaseInputLocal();
        if (state.connected) sendInput({ kind: 'release_all' });
      }
    });
    document.addEventListener('visibilitychange', () => {
      if (document.hidden && state.screen === 'stream') {
        releaseInputLocal();
        if (state.connected) sendInput({ kind: 'release_all' });
      }
    });
    window.addEventListener('pagehide', () => {
      if (state.connected) sendInput({ kind: 'release_all' });
    });

    // Gamepad events (actual polling happens every animation frame)
    window.addEventListener('gamepadconnected', (ev) => {
      const id = ev.gamepad && ev.gamepad.id ? ev.gamepad.id : '标准手柄';
      toast(`检测到手柄：${id}`, 2800);
      refreshPadUi();
    });
    window.addEventListener('gamepaddisconnected', () => {
      state.pad = { connected: false, id: '', axes: [0, 0, 0, 0], buttons: new Array(17).fill(0), triggers: [0, 0] };
      state.padLastSent = 0;
      sendInput({ kind: 'gamepad', connected: false });
      refreshPadUi();
      toast('手柄已断开');
    });
  }

  // ------------------------------------------------------------
  // Main loops & init
  // ------------------------------------------------------------
  function frameLoop(now) {
    requestAnimationFrame(frameLoop);
    if (state.screen !== 'stream') return;
    flushMouse();
    pollGamepad(now);
  }

  function init() {
    cacheEls();
    updateConnectHost();

    const savedMode = localStorage.getItem(STORAGE.mouseMode);
    state.mouseMode = savedMode === 'desktop' ? 'desktop' : 'locked';
    state.sensitivity = loadSensitivity();
    els.setSens.value = String(state.sensitivity);
    els.valSens.textContent = `${state.sensitivity.toFixed(2)}×`;

    state.settings = loadSettings();
    setSettingsForm(state.settings);

    bindEvents();
    els.screenStream.hidden = true;
    els.screenConnect.hidden = false;
    document.body.classList.remove('has-frame', 'pointer-locked', 'control-active', 'is-fullscreen');
    refreshUi();

    const params = new URLSearchParams(location.search);
    const urlKey = normalizeCode(params.get('key') || '');
    const lastKey = normalizeCode(localStorage.getItem(STORAGE.lastKey) || '');
    if (urlKey) {
      els.codeInput.value = urlKey;
      connectToHost(urlKey);
    } else {
      if (lastKey) els.codeInput.value = lastKey;
      setTimeout(() => { try { els.codeInput.focus(); } catch (_) { /* ignore */ } }, 120);
    }

    requestAnimationFrame(frameLoop);
    statsTimer = setInterval(tickStats, 350);
    pingTimer = setInterval(() => { if (state.connected && ws && ws.readyState === WebSocket.OPEN) sendPing(); }, 2000);
  }

  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', init);
  } else {
    init();
  }
})();