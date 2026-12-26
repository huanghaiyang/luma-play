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
    audioMuted: 'lumaplay.audioMuted.v1',
    audioVolume: 'lumaplay.audioVolume.v1',
    touchMode: 'lumaplay.touchMode.v1',
    gamepad: 'lumaplay.gamepad.v1',
    gamepadSlot: 'lumaplay.gamepadSlot.v1',
    touchScale: 'lumaplay.touchScale.v1',
    touchOpacity: 'lumaplay.touchOpacity.v1',
  };
  const PRESETS = {
    smooth: { fps: 60, max_width: 1280, quality: 72 },
    balanced: { fps: 60, max_width: 1920, quality: 85 },
    sharp: { fps: 60, max_width: 1920, quality: 92 },
    esports: { fps: 120, max_width: 1920, quality: 70 },
  };
  const WIDTH_OPTIONS = [0, 960, 1280, 1600, 1920, 2560, 3840];
  const MAGIC_INIT = 0x31494d4c; // "LMI1" little-endian: stream init segment
  const MAGIC_FRAME = 0x31464d4c; // "LMF1" little-endian: one fMP4 moof+mdat fragment
  const MAGIC_AUDIO = 0x31414d4c; // "LMA1" little-endian: raw interleaved stereo i16le PCM
  const MAGIC_AUDIO_OPUS = 0x32414d4c; // "LMA2" little-endian: one 10 ms stereo Opus packet
  const IS_LITTLE_ENDIAN = new Uint8Array(new Uint16Array([1]).buffer)[0] === 1;
  // Coalesce mouse motion into at most one packet per 2 ms. With the dedicated input
  // WebSocket + binary batching, tiny packets are cheap and 2 ms halves pointer latency
  // compared with the old 4 ms / rAF cadence.
  const INPUT_FLUSH_INTERVAL_MS = 2;
  // Binary input protocol ("LUI1"): magic + concatenated compact event records.
  const INPUT_MAGIC = new Uint8Array([0x4c, 0x55, 0x49, 0x31]);
  const INPUT_TAG = { KEY: 1, MOUSE_REL: 2, MOUSE_ABS: 3, MOUSE_BUTTON: 4, WHEEL: 5, GAMEPAD: 6, FOCUS: 7, RELEASE_ALL: 8, GAMEPAD_SLOTTED: 10 };
  const INPUT_FOCUS_BYTES = new Uint8Array([INPUT_TAG.FOCUS]);
  const INPUT_RELEASE_BYTES = new Uint8Array([INPUT_TAG.RELEASE_ALL]);
  // Gamepad polling runs on a fast timer as well as rAF: Safari / Chrome may expose new
  // controller state between animation frames, and changed snapshots are sent immediately.
  const GAMEPAD_POLL_MS = 4;
  const GAMEPAD_KEEPALIVE_MS = 50;
  // Chromium exposes `pointerrawupdate`, which fires per raw mouse sample instead of
  // being aligned to the rendering frame. Keep `mousemove` as a fallback for Safari /
  // synthetic events and de-duplicate whichever stream arrives second.
  const HAS_RAW_POINTER = typeof window !== 'undefined' && 'onpointerrawupdate' in window;
  // Mobile / tablet touch controls. Virtual gamepad snapshots reuse the exact same LUI1
  // gamepad record as a physical controller, so the host injection path is unchanged.
  const VIRTUAL_PAD_ID = '触控手柄 · LumaPlay';
  // Multi-player controller slots (host supports P1–P4 independently, one virtual Xbox 360
  // pad per slot when ViGEmBus is installed). Virtual touch gamepad claims the last pad index
  // so it never collides with physical controller indexes 0–14.
  const GAMEPAD_MAX_SLOTS = 4;
  const VIRTUAL_PAD_INDEX = 15;
  const TP_MOVE_SCALE = 1.45;   // finger travel -> relative mouse units, multiplied by sensitivity
  const TP_TAP_MS = 700;        // max stationary press duration counted as a tap / click
  const TP_TAP_MOVE = 10;       // max finger travel (CSS px) counted as a tap / click
  const TP_WHEEL_STEP = 60;     // two-finger scroll delta before emitting a wheel record
  const IS_APPLE_MOBILE = /iPhone|iPad|iPod/i.test(navigator.userAgent || '')
    || (/Macintosh/i.test(navigator.userAgent || '') && (navigator.maxTouchPoints || 0) > 1 && ('ontouchend' in window));
  // AudioWorklet PCM player: adaptive jitter buffer for raw host PCM chunks.
  // - Waits until targetMs (default 30 ms) is buffered before starting, so the first
  //   audible sample never begins on a half-full queue.
  // - Caps backlog at target + pad (20 ms) by dropping oldest chunks, keeping
  //   capture-to-speaker latency bounded instead of growing after tab stalls.
  // - A starvation grows the target by 10 ms (up to 90 ms) to absorb Wi-Fi jitter;
  //   after 15 s of clean playback it decays 5 ms at a time back toward 30 ms.
  const AUDIO_TARGET_MS = 30;
  const AUDIO_PAD_MS = 20;
  const AUDIO_MIN_TARGET_MS = 25;
  const AUDIO_MAX_TARGET_MS = 90;
  // Fallback PCM player for insecure LAN origins / browsers without AudioWorklet.
  // ScriptProcessor delivers larger 1024-frame quanta (~21 ms at 48 kHz), so it
  // uses a slightly deeper jitter target while keeping the same adaptive policy.
  const AUDIO_SCRIPT_TARGET_MS = 40;
  const AUDIO_SCRIPT_PAD_MS = 40;
  const AUDIO_SCRIPT_MIN_TARGET_MS = 35;
  const AUDIO_SCRIPT_MAX_TARGET_MS = 140;
  const AUDIO_SCRIPT_BUFFER_SIZE = 1024;
  const AUDIO_WORKLET_SRC = `
class LumaPcmPlayer extends AudioWorkletProcessor {
  constructor() {
    super();
    this.channels = 2;
    this.chunks = [];
    this.offset = 0;
    this.bufferedFrames = 0;
    this.sampleRate = 48000;
    this.targetFrames = 1440;
    this.padFrames = 960;
    this.minTargetFrames = 1200;
    this.maxTargetFrames = 4320;
    this.maxFrames = 2400;
    this.started = false;
    this.starvedAt = 0;
    this.pendingUnderrun = false;
    this.underruns = 0;
    this.droppedFrames = 0;
    this.samplesPlayed = 0;
    this.reportFrames = 0;
    this.stableFrames = 0;
    this.port.onmessage = (e) => {
      const d = e.data;
      if (!d) return;
      if (d.type === 'config') {
        this.channels = d.channels || 2;
        this.sampleRate = d.sampleRate || 48000;
        const perMs = this.sampleRate / 1000;
        this.targetFrames = Math.round((d.targetMs || 30) * perMs);
        this.padFrames = Math.round((d.padMs || 20) * perMs);
        this.minTargetFrames = Math.round((d.minTargetMs || 25) * perMs);
        this.maxTargetFrames = Math.round((d.maxTargetMs || 90) * perMs);
        this.maxFrames = this.targetFrames + this.padFrames;
      } else if (d.type === 'pcm') {
        const samples = d.samples;
        if (samples && samples.length) {
          const ch = this.channels || 2;
          if (this.pendingUnderrun) {
            // A packet arriving soon after starvation means the stream was active and
            // late (jitter): count it and widen the target by 10 ms. If it arrives
            // after a long gap it was just silence, so keep the current target.
            this.pendingUnderrun = false;
            if (currentTime - this.starvedAt <= 0.12) {
              this.underruns++;
              this.targetFrames = Math.min(this.maxTargetFrames, this.targetFrames + Math.round(this.sampleRate * 0.01));
              this.maxFrames = this.targetFrames + this.padFrames;
            }
          }
          this.chunks.push(samples);
          this.bufferedFrames += samples.length / ch;
          // Trim oldest audio only when buffered beyond target + pad.
          while (this.bufferedFrames > this.maxFrames && this.chunks.length > 1) {
            const old = this.chunks.shift();
            const oldFrames = old.length / ch;
            this.bufferedFrames -= oldFrames;
            this.droppedFrames += oldFrames;
          }
        }
      } else if (d.type === 'clear') {
        this.chunks.length = 0;
        this.offset = 0;
        this.bufferedFrames = 0;
        this.started = false;
        this.starvedAt = 0;
        this.pendingUnderrun = false;
        this.stableFrames = 0;
      }
    };
  }
  process(inputs, outputs) {
    const out = outputs[0];
    const ch = this.channels || 2;
    const frames = out[0].length;
    const outCh = out.length;
    if (!this.started && this.bufferedFrames >= this.targetFrames) this.started = true;
    if (!this.started) {
      for (let c = 0; c < outCh; c++) out[c].fill(0);
    } else {
      let written = 0;
      while (written < frames) {
        if (!this.chunks.length) break;
        const cur = this.chunks[0];
        const total = cur.length / ch;
        const avail = total - this.offset;
        const take = Math.min(avail, frames - written);
        for (let i = 0; i < take; i++) {
          const base = (this.offset + i) * ch;
          const l = cur[base] || 0;
          const r = ch > 1 ? (cur[base + 1] || 0) : l;
          for (let c = 0; c < outCh; c++) out[c][written + i] = c === 0 ? l : (c === 1 ? r : 0);
        }
        written += take;
        this.offset += take;
        this.bufferedFrames = Math.max(0, this.bufferedFrames - take);
        if (this.offset >= total) { this.chunks.shift(); this.offset = 0; }
      }
      if (written < frames) {
        // Starvation mid-quantum: pause until enough audio is buffered again.
        this.started = false;
        this.starvedAt = currentTime;
        this.pendingUnderrun = true;
        this.stableFrames = 0;
        for (let c = 0; c < outCh; c++) out[c].fill(0, written);
      } else {
        this.stableFrames += frames;
        if (this.stableFrames >= this.sampleRate * 15) {
          this.stableFrames = 0;
          if (this.targetFrames > this.minTargetFrames) {
            this.targetFrames = Math.max(this.minTargetFrames, this.targetFrames - Math.round(this.sampleRate * 0.005));
            this.maxFrames = this.targetFrames + this.padFrames;
          }
        }
      }
    }
    this.samplesPlayed += frames;
    this.reportFrames += frames;
    if (this.reportFrames >= 4800) {
      this.reportFrames = 0;
      this.port.postMessage({
        type: 'stats',
        bufferedFrames: this.bufferedFrames,
        targetFrames: this.targetFrames,
        started: this.started,
        underruns: this.underruns,
        droppedFrames: this.droppedFrames,
        playedFrames: this.samplesPlayed,
      });
    }
    return true;
  }
}
registerProcessor('luma-pcm-player', LumaPcmPlayer);
`;
  const webCodecsSupported = typeof VideoDecoder === 'function' && typeof EncodedVideoChunk === 'function';
  const forceMseDecode = (() => {
    try {
      const p = new URLSearchParams(location.search);
      return p.get('mse') === '1' || p.get('wc') === '0';
    } catch (_) { return false; }
  })();
  let webCodecsDisabled = forceMseDecode || !webCodecsSupported;
  // Audio transport preference: default auto (negotiate Opus when the browser can decode it),
  // `?audio=pcm` forces raw PCM, `?audio=opus` requests Opus without falling back on failure.
  const audioCodecPref = (() => {
    try {
      const v = new URLSearchParams(location.search).get('audio');
      return v === 'pcm' ? 'pcm' : v === 'opus' ? 'opus' : 'auto';
    } catch (_) { return 'auto'; }
  })();

  const $ = (id) => document.getElementById(id);
  const clamp = (v, lo, hi) => (v < lo ? lo : v > hi ? hi : v);
  const clampInt = (v, lo, hi) => clamp(Math.round(Number(v) || 0), lo, hi);
  
  function normalizeCode(raw) {
    return String(raw || '').toUpperCase().replace(/[^A-Z0-9]/g, '').slice(0, 8);
  }
  function sanitizeWidth(w) {
    w = Number(w);
    if (!Number.isFinite(w) || w <= 0) return 0;
    return clamp(Math.round(w), 640, 3840);
  }
  function sanitizeEncoder(v) {
    const s = String(v || '').toLowerCase();
    return ['auto', 'nvenc', 'amf', 'mft'].includes(s) ? s : 'auto';
  }
  function sanitizeServerConfig(cfg) {
    cfg = cfg || {};
    return {
      fps: clampInt(cfg.fps ?? 60, 15, 120),
      max_width: sanitizeWidth(cfg.max_width ?? 1920),
      quality: clampInt(cfg.quality ?? 85, 40, 95),
      auto_bitrate: cfg.auto_bitrate !== false,
      encoder: sanitizeEncoder(cfg.encoder),
    };
  }
  function detectTouchUi() {
    try {
      const force = new URLSearchParams(location.search).get('touch');
      if (force === '1') return true;
      if (force === '0') return false;
    } catch (_) { /* ignore */ }
    const mq = (q) => typeof window.matchMedia === 'function' && window.matchMedia(q).matches;
    if (mq('(pointer: coarse)') && mq('(hover: none)')) return true;
    if (IS_APPLE_MOBILE) return true;
    const uaMobile = /Android|iPhone|iPad|iPod|Mobile|HarmonyOS|OpenHarmony/i.test(navigator.userAgent || '');
    return uaMobile && (navigator.maxTouchPoints || 0) > 0;
  }
  function loadSettings() {
    const def = { fps: 60, max_width: 1920, quality: 85, auto_bitrate: true, encoder: 'auto' };
    try {
      const raw = JSON.parse(localStorage.getItem(STORAGE.settings) || 'null');
      if (raw && typeof raw === 'object') {
        const parsedWidth = sanitizeWidth(raw.max_width ?? def.max_width);
        return {
          fps: clampInt(raw.fps ?? def.fps, 15, 120),
          max_width: Number(raw.max_width) === 0 ? 0 : (parsedWidth || def.max_width),
          quality: clampInt(raw.quality ?? def.quality, 40, 95),
          auto_bitrate: raw.auto_bitrate !== false,
          encoder: sanitizeEncoder(raw.encoder),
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

  // Stable per-tab id so the host can group reconnects of the same browser tab even
  // across page reloads within this tab.
  function getTabId() {
    const k = 'lumaplay.tabId.v1';
    try {
      let v = sessionStorage.getItem(k);
      if (!v) {
        v = (typeof crypto !== 'undefined' && crypto.randomUUID)
          ? crypto.randomUUID()
          : `t${Date.now().toString(36)}${Math.random().toString(36).slice(2, 10)}`;
        sessionStorage.setItem(k, v);
      }
      return v;
    } catch (_) {
      return 'tab';
    }
  }
  function describeCloseCode(code) {
    const c = Number(code);
    switch (c) {
      case 1000: return '正常关闭';
      case 1001: return '页面离开';
      case 1005: return '未收到关闭码';
      case 1006: return '网络异常中断';
      case 1011: return '主机内部错误';
      case 1012: return '主机重启';
      case 1013: return '主机繁忙';
      case 1015: return 'TLS 握手失败';
      case 4001: return '被主机移出';
      case 4002: return '心跳超时';
      default: return c ? `关闭码 ${c}` : '连接中断';
    }
  }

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
    clientId: null,
    lastServerMessageAt: 0,
    pendingReports: [],
    lastCloseInfo: null,
    reconnectReason: '',
    host: '',
    version: '',
    target: null,
    capture: {
      state: 'idle', message: '', target_label: '', width: 0, height: 0,
      source_width: 0, source_height: 0, encode_ms: 0, frame_seq: 0, fps_limit: 60, encoder: '', encoder_backend: '', convert: '',
      bitrate_kbps: 0, adaptive_scale: 1, congestion_events: 0, auto_bitrate: true, zero_copy: false,
    },
    config: { fps: 60, max_width: 1920, quality: 85, auto_bitrate: true, encoder: 'auto' },
    gamepadInfo: { backend: 'off', label: '', reason: '', vigem_available: false, max_slots: GAMEPAD_MAX_SLOTS },
    gamepadSlots: [],
    gamepadSlotPref: 'auto',
    gamepadClaims: {},
    pads: {},
    running: null,
    pause: { paused: false, reason: '', since_ms: 0, game_id: '', pids: [], error: '' },
    clients: 0,
    mouseMode: 'locked',
    sensitivity: 1,
    streamReady: false,
    fullscreen: false,
    mediaError: '',
    settings: { fps: 60, max_width: 1920, quality: 85, auto_bitrate: true, encoder: 'auto' },
    latencyMs: null,
    clockOffsetMs: null,
    mediaLatencyMs: null,
    panels: { settings: false, help: false, hub: false, mixer: false },
    audioWarmCtx: null,
    mixer: { data: null, timer: 0, sending: {}, lastSig: '' },
    spectate: false,
    hub: { recording: null, recordings: [], clients: [], history: [], summary: null, targets: null, games: [], startup: null, wol: null, wolSeeded: false, wolResult: '', busy: false, editingId: null, coverBust: {} },
    gamepadTune: { deadzone: 0.08, sensitivity: 1, invertY: false, rumble: true },
    touchTune: { scale: 1, opacity: 1 },
    touchUi: false,
    touchMode: 'gamepad',
    mobileDockOpen: false,
    virtualPad: {
      holding: false,
      engaged: false,
      axes: [0, 0, 0, 0],
      buttons: new Array(17).fill(0),
      triggers: [0, 0],
      buttonPointers: new Map(),
    },
    input: {
      enabled: false,
      pointerLocked: false,
      touchRelative: false,
      keysDown: new Set(),
      buttonsDown: new Set(),
      relX: 0,
      relY: 0,
      absX: 0,
      absY: 0,
      absDirty: false,
      lastAbsX: -1,
      lastAbsY: -1,
      flushTimer: 0,
      pendingSince: 0,
      lastFlushAt: 0,
      queueMs: 0,
      lastQueueMs: 0,
      mousePackets: 0,
      outbox: [],
      outboxScheduled: false,
      transport: 'json',
      binaryPackets: 0,
      binaryRecords: 0,
      jsonPackets: 0,
      gamepadPackets: 0,
      rawPointerEvents: 0,
      lastRawPointerAt: 0,
      virtualPadPackets: 0,
      touchMoves: 0,
      touchClicks: 0,
      touchKeys: 0,
    },
    pad: { connected: false, id: '', axes: [0, 0, 0, 0], buttons: new Array(17).fill(0), triggers: [0, 0] },
    padLastSent: 0,
    audio: {
      muted: false,
      volume: 100,
      available: false,
      engine: 'none',
      sampleRate: 0,
      channels: 2,
      ctx: null,
      player: null,
      node: null,
      gain: null,
      frames: 0,
      packets: 0,
      bytes: 0,
      initFailed: false,
      bufferMs: 0,
      targetMs: AUDIO_TARGET_MS,
      started: false,
      underruns: 0,
      droppedFrames: 0,
      playedFrames: 0,
      codec: 'pcm',
      opusAvailable: false,
      opusRequested: false,
      opusDecoder: null,
      opusTimestamp: 0,
      opusChunks: 0,
      opusBytes: 0,
      opusDecodedFrames: 0,
      opusErrors: 0,
      opusFallback: '',
      opusNegotiationSeq: 0,
    },
  };

  const perf = {
    epochBase: Date.now() - (typeof performance !== 'undefined' ? performance.now() : 0),
    windowStart: 0,
    framesInWindow: 0,
    presentedInWindow: 0,
    bytesInWindow: 0,
    decodeMsInWindow: 0,
    fpsDisplay: 0,
    mbpsDisplay: 0,
    decodeDisplay: 0,
    lastFrameAt: 0,
    totalFrames: 0,
    resyncCount: 0,
    feedbackAt: 0,
  };
  const hasVideoFrameCallback = typeof HTMLVideoElement !== 'undefined' && 'requestVideoFrameCallback' in HTMLVideoElement.prototype;
  let videoFrameHookBound = false;

  // Non-reactive runtime handles
  let ws = null;
  let wsGeneration = 0;
  let inputWs = null;
  let inputWsGeneration = 0;
  let inputReconnectTimer = 0;
  let inputReconnectAttempt = 0;
  let inputLastSeenAt = 0;
  let streamLastForcedReconnectAt = 0;
  const STREAM_SILENCE_MS = 7000;
  const INPUT_SILENCE_MS = 12000;
  let media = null; // active MSE session (see createMediaSession)
  let mediaGeneration = 0;
  let resyncTimer = 0;
  let reconnectTimer = 0;
  let configSendTimer = 0;
  let toastTimer = 0;
  let pingTimer = 0;
  let statsTimer = 0;
  let lockHintShown = false;
  let audioGeneration = 0;
  // Touch runtime state (non-reactive pointer bookkeeping and one-time hints)
  const touchRuntime = {
    sticks: [],
    holdButtons: [],
    tpPointers: new Map(),        // pointerId -> { x, y, startX, startY }
    tpGesture: { startT: 0, moved: false, maxFingers: 0 },
    tpWheelAcc: 0,
    mobileKeysLast: '',
    composing: false,
    touchHintShown: false,
    fullscreenHintShown: false,
  };

  // DOM cache
  const els = {};

  function cacheEls() {
    const ids = [
      'screen-connect', 'screen-stream', 'stage', 'stream-frame', 'stream-video', 'stream-canvas', 'stage-status', 'status-spinner',
      'status-icon', 'status-title', 'status-sub', 'control-overlay', 'control-title', 'control-sub',
      'overlay-play', 'overlay-mini', 'overlay-target', 'overlay-mode', 'hud-top', 'conn-pill', 'conn-label',
      'target-chip', 'target-name', 'running-chip', 'running-name', 'stat-latency', 'stat-fps',
      'stat-bitrate', 'stat-res', 'btn-fullscreen', 'btn-disconnect', 'dock-wrap', 'btn-control',
      'control-label', 'mouse-mode', 'gamepad-chip', 'gamepad-label', 'audio-ctl', 'btn-audio', 'audio-label',
      'audio-volume', 'audio-volume-val', 'btn-settings', 'btn-help', 'btn-mixer', 'panel-mixer',
      'mixer-host-info', 'mixer-sources', 'btn-mixer-refresh', 'btn-mixer-reset',
      'panel-settings', 'panel-help', 'help-pad-status', 'help-pad-title', 'help-pad-sub', 'help-backend',
      'help-backend-label', 'help-backend-reason', 'mapping-grid', 'mapping-note', 'reconnect-overlay',
      'reconnect-sub', 'toast', 'connect-form', 'code-input', 'connect-btn', 'connect-error',
      'host-address', 'val-width', 'val-fps', 'val-quality', 'val-sens', 'set-width', 'set-fps',
      'set-quality', 'set-sens', 'set-note', 'btn-mobile-menu', 'touch-mode', 'mobile-controls',
      'vg-layer', 'tp-layer', 'tp-surface', 'tp-hint', 'tp-btn-left', 'tp-btn-right',
      'tp-btn-keyboard', 'tp-btn-esc', 'mobile-key-input', 'vg-stick-left', 'vg-stick-right',
      'vg-face', 'vg-dpad', 'set-auto-bitrate', 'set-encoder', 'val-encoder', 'btn-hub', 'panel-hub', 'spectate-badge',
      'hub-host-state', 'hub-startup-btn', 'hub-pair-result', 'hub-clients', 'hub-client-count',
      'hub-client-summary', 'hub-client-history',
      'hub-games', 'hub-game-path', 'hub-game-name', 'hub-targets', 'hub-rec-status',
      'hub-rec-list', 'hub-rec-start', 'hub-rec-stop', 'hub-rec-replay', 'hub-text',
      'hub-gp-dz', 'hub-gp-dz-val', 'hub-gp-sens', 'hub-gp-sens-val', 'hub-gp-inv', 'hub-gp-rumble',
      'hub-gp-slot', 'hub-gp-slot-hint', 'hub-gp-slots',
      'hub-game-editor', 'hub-ge-title', 'hub-ge-name', 'hub-ge-args', 'hub-ge-cwd', 'hub-ge-fps',
      'hub-ge-width', 'hub-ge-quality', 'hub-ge-abr', 'hub-ge-autocap', 'hub-ge-admin', 'hub-ge-cover',
      'hub-touch-scale', 'hub-touch-scale-val', 'hub-touch-opacity', 'hub-touch-opacity-val',
      'hub-wol-adapters', 'hub-wol-mac', 'hub-wol-broadcast', 'hub-wol-port', 'hub-wol-password',
      'hub-wol-result', 'hub-wol-last',
    ];
    ids.forEach((id) => {
      const camel = id.replace(/-([a-z])/g, (_, c) => c.toUpperCase());
      els[camel] = $(id);
    });
    els.codeField = els.codeInput.closest('.code-field');
    els.canvas = els.streamCanvas;
    els.video = els.streamVideo;
    els.frame = els.streamFrame;
    els.presetButtons = Array.from(document.querySelectorAll('[data-preset]'));
    els.modeButtons = Array.from(els.mouseMode.querySelectorAll('button[data-mode]'));
    els.closePanelButtons = Array.from(document.querySelectorAll('[data-close-panel]'));
    els.btnFullscreenUse = els.btnFullscreen.querySelector('use');
    els.statusIconUse = els.statusIcon.querySelector('use');
    els.btnAudioUse = els.btnAudio ? els.btnAudio.querySelector('use') : null;
    els.controlIconUse = document.querySelector('#control-overlay .control-icon use');
    els.touchModeButtons = els.touchMode ? Array.from(els.touchMode.querySelectorAll('button[data-touch-mode]')) : [];
    els.vgButtons = Array.from(document.querySelectorAll('#mobile-controls [data-vbtn]'));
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
      const err = new Error('无法访问主机：请确认手机 / 电脑与 Windows 主机在同一局域网，且启动器正在运行。');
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
    prewarmAudio();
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
  // Legacy JSON input path (fallback when the dedicated binary input socket is down).
  function sendInput(obj) {
    if (state.spectate) return false;
    state.input.jsonPackets++;
    return sendJson(Object.assign({ type: 'input' }, obj));
  }
  // Prefer the dedicated binary input WebSocket; fall back to JSON on the main socket.
  function sendInputRecord(obj, record) {
    if (state.spectate) return false;
    if (record && inputWs && inputWs.readyState === WebSocket.OPEN) return queueInputBytes(record);
    return sendInput(obj);
  }
  // Queue one compact record; records produced in the same JS task (e.g. keydown +
  // mousedown) are concatenated into a single `LUI1` WebSocket frame in a microtask, which
  // adds no measurable latency but lets the host inject them in one SendInput batch.
  function queueInputBytes(record) {
    const inp = state.input;
    if (state.spectate) return false;
    if (!record || !inputWs || inputWs.readyState !== WebSocket.OPEN) return false;
    inp.outbox.push(record);
    if (inp.outbox.length >= 64) {
      flushInputOutbox();
      return true;
    }
    if (!inp.outboxScheduled) {
      inp.outboxScheduled = true;
      const run = () => { inp.outboxScheduled = false; flushInputOutbox(); };
      if (typeof queueMicrotask === 'function') queueMicrotask(run);
      else Promise.resolve().then(run);
    }
    return true;
  }
  function flushInputOutbox() {
    const inp = state.input;
    const q = inp.outbox;
    if (!q.length) return false;
    if (!inputWs || inputWs.readyState !== WebSocket.OPEN) {
      q.length = 0;
      return false;
    }
    let payload = 0;
    for (let i = 0; i < q.length; i++) payload += q[i].length;
    const buf = new Uint8Array(4 + payload);
    buf.set(INPUT_MAGIC, 0);
    let off = 4;
    for (let i = 0; i < q.length; i++) { buf.set(q[i], off); off += q[i].length; }
    const records = q.length;
    q.length = 0;
    try {
      inputWs.send(buf.buffer);
    } catch (_) {
      return false;
    }
    inp.binaryPackets++;
    inp.binaryRecords += records;
    return true;
  }
  function sendReleaseAll() {
    sendInputRecord({ kind: 'release_all' }, INPUT_RELEASE_BYTES);
    flushInputOutbox();
  }

  function dropInputSocket(sock) {
    if (sock && inputWs !== sock) return;
    const old = inputWs;
    inputWs = null;
    inputWsGeneration++;
    if (old) {
      old.onopen = null;
      old.onclose = null;
      old.onerror = null;
      old.onmessage = null;
      try { old.close(); } catch (_) { /* ignore */ }
    }
    state.input.transport = 'json';
    state.input.outbox.length = 0;
    state.input.outboxScheduled = false;
    if (state.connected && state.screen === 'stream' && !state.reconnecting) {
      // The host releases held inputs when the input socket closes; drop local key
      // state too and send release_all over the main socket before reconnecting.
      releaseInputLocal();
      sendJson({ type: 'input', kind: 'release_all' });
      scheduleInputReconnect();
    }
  }

  // Dedicated input WebSocket: isolated from the video/audio stream socket so H.264
  // backpressure on the main socket can never queue keyboard / mouse / gamepad packets.
  function openInputSocket() {
    if (state.spectate) return;
    if (!state.connected || state.reconnecting) return;
    if (!state.clientId) return;
    if (inputWs && (inputWs.readyState === WebSocket.OPEN || inputWs.readyState === WebSocket.CONNECTING)) return;
    const scheme = location.protocol === 'https:' ? 'wss' : 'ws';
    let sock;
    try {
      sock = new WebSocket(`${scheme}://${location.host}/api/input?key=${encodeURIComponent(state.key)}&client=${encodeURIComponent(state.clientId)}&tab=${encodeURIComponent(getTabId())}`);
    } catch (_) {
      scheduleInputReconnect();
      return;
    }
    sock.binaryType = 'arraybuffer';
    const gen = ++inputWsGeneration;
    inputWs = sock;
    sock.onopen = () => {
      if (gen !== inputWsGeneration) { try { sock.close(); } catch (_) { /* ignore */ } return; }
      inputReconnectAttempt = 0;
      inputLastSeenAt = nowMs();
      state.input.transport = 'binary';
      flushInputOutbox();
    };
    // The host sends a tiny app-level keepalive JSON every 5 s on this socket so the
    // browser can detect a half-open input channel (packets would silently vanish)
    // and fall back to the main socket immediately.
    sock.onmessage = () => {
      if (gen !== inputWsGeneration) return;
      inputLastSeenAt = nowMs();
    };
    sock.onclose = () => {
      if (gen !== inputWsGeneration) return;
      dropInputSocket(sock);
    };
    sock.onerror = () => { /* onclose follows */ };
  }
  function scheduleInputReconnect() {
    if (inputReconnectTimer || !state.connected || state.reconnecting) return;
    inputReconnectAttempt++;
    const delay = Math.min(2000, Math.round(150 * Math.pow(1.6, Math.min(5, inputReconnectAttempt - 1))));
    inputReconnectTimer = setTimeout(() => {
      inputReconnectTimer = 0;
      openInputSocket();
    }, delay);
  }
  function closeInputSocket() {
    if (inputReconnectTimer) {
      clearTimeout(inputReconnectTimer);
      inputReconnectTimer = 0;
    }
    inputWsGeneration++;
    inputReconnectAttempt = 0;
    inputLastSeenAt = 0;
    if (inputWs) {
      const old = inputWs;
      inputWs = null;
      old.onopen = null;
      old.onclose = null;
      old.onerror = null;
      old.onmessage = null;
      try { old.close(); } catch (_) { /* ignore */ }
    }
    state.input.transport = 'json';
    state.input.outbox.length = 0;
    state.input.outboxScheduled = false;
  }
  function sendPing() {
    if (!state.connected) return;
    sendJson({ type: 'ping', t: nowMs() });
  }

  // Telemetry back to the host's adaptive bitrate controller: decoder backlog,
  // frame age and resync events reveal congestion before TCP buffers overflow.
  function sendFeedback(urgent) {
    if (!state.connected || !ws || ws.readyState !== WebSocket.OPEN) return;
    const now = nowMs();
    const since = now - (perf.feedbackAt || 0);
    if (since < (urgent ? 250 : 500)) return;
    perf.feedbackAt = now;
    const m = media;
    // A freshly created VideoDecoder needs a short warm-up (GPU process start, first
    // IDR). Do not report congestion from that transient burst.
    const warm = !!(m && m.mode === 'webcodecs' && m.decoderStartedAt && now - m.decoderStartedAt < 1500);
    const queue = !warm && m && m.decoder ? m.decoder.decodeQueueSize : 0;
    const ageMs = !warm && state.mediaLatencyMs != null ? Math.round(state.mediaLatencyMs) : -1;
    sendJson({
      type: 'feedback',
      mode: m ? m.mode : 'none',
      queue,
      ageMs,
      resync: !!urgent,
      fps: Math.round((perf.fpsDisplay || 0) * 10) / 10,
      targetFps: Number(state.capture.fps_limit) || Number(state.settings.fps) || 60,
      bitrateMbps: Number((perf.mbpsDisplay || 0).toFixed(2)),
      rtt: state.latencyMs != null ? Math.round(state.latencyMs) : null,
      autoBitrate: state.settings.auto_bitrate !== false,
    });
  }

  function queueCloseReport(ev, extra) {
    const sessionId = state.clientId;
    if (!sessionId) return;
    const now = nowMs();
    const conn = (typeof navigator !== 'undefined' && navigator.connection) ? navigator.connection : null;
    const rep = {
      session_id: sessionId,
      code: ev && Number.isFinite(Number(ev.code)) ? Number(ev.code) : 1006,
      reason: String((ev && ev.reason) || '').slice(0, 160),
      was_clean: !!(ev && ev.wasClean),
      at_ms: Date.now(),
      last_rx_age_ms: state.lastServerMessageAt ? Math.round(now - state.lastServerMessageAt) : null,
      hidden: !!document.hidden,
      online: navigator.onLine !== false,
      visibility: document.visibilityState || '',
      rtt_ms: state.latencyMs != null ? Math.round(state.latencyMs * 10) / 10 : null,
      fps: Math.round((perf.fpsDisplay || 0) * 10) / 10,
      bitrate_mbps: Number((perf.mbpsDisplay || 0).toFixed(2)),
      input_transport: state.input.transport || '',
      downlink_mbps: conn && Number.isFinite(conn.downlink) ? conn.downlink : null,
      effective_type: conn && conn.effectiveType ? String(conn.effectiveType) : null,
    };
    state.pendingReports.push(rep);
    if (state.pendingReports.length > 5) state.pendingReports.shift();
    state.lastCloseInfo = Object.assign({}, rep, { local: !!(extra && extra.local) });
  }

  function flushPendingReports() {
    if (!state.pendingReports.length || !ws || ws.readyState !== WebSocket.OPEN) return;
    const pending = state.pendingReports.splice(0, state.pendingReports.length);
    for (const rep of pending) {
      try {
        ws.send(JSON.stringify(Object.assign({ type: 'client_report' }, rep)));
      } catch (_) {
        state.pendingReports.unshift(rep);
        break;
      }
    }
  }

  // Watchdog: the host pushes `stats` every second. If the browser stops receiving ANY
  // frame while the socket still says OPEN (Wi-Fi drop, Mac sleep, NAT timeout), TCP may
  // take minutes to notice. Detect it locally and rebuild the connection in ~7 s.
  function checkStreamLiveness(now = nowMs()) {
    if (state.screen !== 'stream' || !state.connected || state.reconnecting) return;
    if (ws && ws.readyState === WebSocket.OPEN && state.lastServerMessageAt) {
      const silent = now - state.lastServerMessageAt;
      if (silent >= STREAM_SILENCE_MS && now - streamLastForcedReconnectAt >= 3000) {
        streamLastForcedReconnectAt = now;
        forceStreamReconnect(1006, `心跳超时：${Math.round(silent)} ms 未收到主机数据`);
        return;
      }
    }
    // A half-open input socket would swallow keyboard/mouse/gamepad packets silently.
    // Drop it (falling back to the main socket immediately) when its keepalive stops.
    if (!document.hidden && inputWs && inputWs.readyState === WebSocket.OPEN && inputLastSeenAt && state.input.transport === 'binary') {
      const inputSilent = now - inputLastSeenAt;
      if (inputSilent >= INPUT_SILENCE_MS) {
        dropInputSocket(inputWs);
      }
    }
  }

  function forceStreamReconnect(code, reason) {
    const old = ws;
    ws = null;
    wsGeneration++;
    if (old) {
      old.onopen = null;
      old.onmessage = null;
      old.onclose = null;
      old.onerror = null;
      try { old.close(); } catch (_) { /* ignore */ }
    }
    handleSocketClose({ code, reason, wasClean: false }, true);
  }

  function openSocket(isReconnect) {
    if (ws) {
      try { ws.onclose = null; ws.close(); } catch (_) { /* ignore */ }
      ws = null;
    }
    closeInputSocket();
    const gen = ++wsGeneration;
    const scheme = location.protocol === 'https:' ? 'wss' : 'ws';
    const url = `${scheme}://${location.host}/api/ws?key=${encodeURIComponent(state.key)}${state.spectate ? '&spectate=1' : ''}&tab=${encodeURIComponent(getTabId())}`;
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
    state.clientId = null;
    state.lastServerMessageAt = nowMs();
    state.panels.settings = false;
    state.panels.help = false;
    state.panels.hub = false;
    state.panels.mixer = false;
    els.panelSettings.hidden = true;
    els.panelHelp.hidden = true;
    if (els.panelHub) els.panelHub.hidden = true;
    if (els.panelMixer) els.panelMixer.hidden = true;
    stopMixerPolling();
    els.reconnectOverlay.hidden = true;
    clearTimeout(reconnectTimer);

    resetInputLocal();
    if (state.touchUi) { setMobileDock(false); blurMobileKeyboard(); }
    releasePointerLock();
    releaseWakeLock();
    // The dedicated input socket is opened once `hello` assigns our session id.
    syncSpectateUi();
    requestWakeLock();
    state.streamReady = false;
    state.mediaError = '';
    document.body.classList.remove('has-frame', 'pointer-locked', 'control-active');
    closeAudio();
    stopMediaSession();
    clearCanvas();
    resetPerf();

    showStreamScreen();
    // Apply this browser's saved stream preferences to the host.
    sendJson({ type: 'config', fps: state.settings.fps, max_width: state.settings.max_width, quality: state.settings.quality, auto_bitrate: state.settings.auto_bitrate !== false, encoder: state.settings.encoder || 'auto' });
    sendPing();
    refreshUi();
    if (isReconnect) toast('已重新连接到 Windows 主机');
  }

  function handleSocketClose(ev, forced = false) {
    if (state.screen !== 'stream') {
      state.connected = false;
      state.clientId = null;
      setConnecting(false);
      if (!state.connecting && els.connectBtn && !els.connectBtn.disabled) {
        setConnectError('与主机的串流连接未能建立，请确认主机在线后重试。');
      }
      return;
    }
    const wasConnected = state.connected;
    state.connected = false;
    closeInputSocket();
    // Stop local input state immediately.
    state.input.enabled = false;
    state.input.pointerLocked = false;
    document.body.classList.remove('pointer-locked', 'control-active');
    releaseInputLocal();
    releasePointerLock();
    clearPendingFrames();
    closeAudio();

    const kicked = ev && ev.code === 4001;
    if (state.fatalClose || kicked) {
      const msg = state.lastNotice || '主机已断开连接，请重新配对。';
      state.fatalClose = false;
      state.clientId = null;
      resetToConnect(msg);
      return;
    }
    if (wasConnected && state.screen === 'stream') {
      queueCloseReport(ev, { local: !!forced });
      state.clientId = null;
      const codeDesc = describeCloseCode(ev && ev.code);
      const rawReason = ev && ev.reason ? String(ev.reason).slice(0, 80) : '';
      state.reconnectReason = forced ? (rawReason || codeDesc) : `${codeDesc}${rawReason ? `（${rawReason}）` : ''}`;
      startReconnect();
    } else {
      state.clientId = null;
    }
  }

  function resetToConnect(message) {
    clearTimeout(reconnectTimer);
    wsGeneration++;
    closeInputSocket();
    if (ws) { try { ws.onclose = null; ws.close(); } catch (_) { /* ignore */ } ws = null; }
    releasePointerLock();
    exitFullscreenSafe();
    clearPendingFrames();
    closeAudio();
    resetInputLocal();
    if (state.touchUi) { setMobileDock(false); blurMobileKeyboard(); }
    closePanels(true);
    state.connected = false;
    state.reconnecting = false;
    state.reconnectAttempt = 0;
    state.fatalClose = false;
    state.streamReady = false;
    state.clientId = null;
    state.lastServerMessageAt = 0;
    state.pendingReports = [];
    state.reconnectReason = '';
    releaseWakeLock();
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
      sendReleaseAll();
      try { ws.close(1000, 'client disconnect'); } catch (_) { /* ignore */ }
    }
    resetToConnect('');
  }

  function startReconnect() {
    if (state.reconnecting) return;
    state.reconnecting = true;
    state.reconnectAttempt = 0;
    els.reconnectOverlay.hidden = false;
    els.reconnectSub.textContent = `上次断开：${state.reconnectReason || '连接中断'} · 正在尝试重新连接 ${location.host}…`;
    refreshUi();
    scheduleReconnect(450);
  }

  // Short first retries recover instantly from a Wi-Fi blip; capped backoff keeps trying
  // for ~2 minutes instead of giving up after 10 s (long roaming / DHCP renewals).
  function reconnectDelay(attempt) {
    return Math.min(5000, Math.round(450 * Math.pow(1.55, Math.min(9, Math.max(0, attempt - 1)))));
  }

  function scheduleReconnect(delayOverride) {
    clearTimeout(reconnectTimer);
    const delay = delayOverride != null ? delayOverride : reconnectDelay(state.reconnectAttempt + 1);
    reconnectTimer = setTimeout(async () => {
      if (!state.reconnecting) return;
      state.reconnectAttempt++;
      els.reconnectSub.textContent = `上次断开：${state.reconnectReason || '连接中断'} · 第 ${state.reconnectAttempt} 次重连 ${location.host}…`;
      refreshUi();
      try {
        if (typeof navigator !== 'undefined' && navigator.onLine === false) {
          const e = new Error('浏览器处于离线状态');
          e.status = 0;
          throw e;
        }
        // A dead TCP path can leave fetch hanging for a long time; race it with a deadline
        // so the next retry starts promptly.
        const info = await Promise.race([
          fetchConnectInfo(state.key),
          new Promise((_, reject) => setTimeout(() => {
            const e = new Error('连接主机超时');
            e.status = 0;
            reject(e);
          }, 4500)),
        ]);
        if (!state.reconnecting) return;
        applyServerSnapshot(info);
        openSocket(true);
      } catch (e) {
        if (e.status === 401 || e.status === 429) {
          resetToConnect(e.message || '配对码已失效，请在启动器查看新的配对码。');
          return;
        }
        if (state.reconnectAttempt >= 30) {
          resetToConnect('与主机的连接已断开，请确认启动器和局域网状态后重试。');
          return;
        }
        scheduleReconnect(reconnectDelay(state.reconnectAttempt + 1));
      }
    }, delay);
  }

  // ------------------------------------------------------------
  // Server messages
  // ------------------------------------------------------------
  function handleSocketMessage(ev) {
    state.lastServerMessageAt = nowMs();
    if (typeof ev.data === 'string') {
      let msg;
      try { msg = JSON.parse(ev.data); } catch (_) { return; }
      handleServerJson(msg);
    } else if (ev.data instanceof ArrayBuffer) {
      parseBinaryMessage(ev.data);
    } else if (ev.data && typeof ev.data.arrayBuffer === 'function') {
      ev.data.arrayBuffer().then(parseBinaryMessage).catch(() => {});
    }
  }

  function handleServerJson(msg) {
    if (!msg || typeof msg !== 'object') return;
    switch (msg.type) {
      case 'hello':
        state.helloSeen = true;
        if (msg.client_id != null && Number.isFinite(Number(msg.client_id))) state.clientId = Number(msg.client_id);
        state.lastServerMessageAt = nowMs();
        // A new stream session has a new client_id and the host has released the previous
        // session's controller claims; re-claim slots on the next poll / when pads connect.
        state.gamepadClaims = {};
        state.padLastSent = 0;
        (state.pads || (state.pads = {}));
        for (const k of Object.keys(state.pads)) state.pads[k].lastSent = 0;
        applyServerSnapshot(msg);
        // Report how our PREVIOUS session actually ended (close code / silent time),
        // then open the low-latency input socket bound to this session id.
        flushPendingReports();
        if (!state.spectate) openInputSocket();
        refreshUi();
        break;
      case 'status':
        applyServerSnapshot(msg);
        refreshUi();
        if (state.panels.hub) renderHubGames();
        break;
      case 'capture_state':
        if (msg.capture) applyCapture(msg.capture);
        refreshUi();
        break;
      case 'config':
        onServerConfig(msg.config);
        break;
      case 'audio_config':
        setupAudio(msg);
        break;
      case 'rumble':
        handleRumbleMessage(msg);
        break;
      case 'gamepad_slot':
        handleGamepadSlotMessage(msg);
        break;
      case 'gamepad_released':
        if (msg.slots) state.gamepadSlots = msg.slots;
        if (msg.pad != null) delete state.gamepadClaims[Number(msg.pad)];
        renderGamepadSlots();
        break;
      case 'recording':
        if (msg.recording) {
          state.hub.recording = msg.recording;
          renderHubRecordingStatus();
        }
        break;
      case 'stats':
        if (msg.capture) applyCapture(msg.capture);
        if (msg.clients != null) state.clients = msg.clients;
        if (msg.pause) state.pause = Object.assign({ paused: false, reason: '', since_ms: 0, game_id: '', pids: [], error: '' }, msg.pause);
        if (msg.gamepad_slots) state.gamepadSlots = msg.gamepad_slots;
        updateStatsUi();
        if (state.panels.hub) renderGamepadSlots();
        break;
      case 'pong': {
        const sent = Number(msg.t);
        if (Number.isFinite(sent)) {
          const receivedAt = nowMs();
          const rtt = Math.max(0, receivedAt - sent);
          const samples = state.rttSamples || (state.rttSamples = []);
          let offset = null;
          // Estimate client-clock minus host-clock from the echoed server timestamp.
          if (typeof msg.server_time === 'number' && Number.isFinite(msg.server_time)) {
            const midClientEpoch = perf.epochBase + (sent + receivedAt) / 2;
            offset = midClientEpoch - msg.server_time;
          }
          samples.push({ rtt, offset });
          if (samples.length > 5) samples.shift();
          const sortedRtt = samples.map((s) => s.rtt).sort((a, b) => a - b);
          state.latencyMs = sortedRtt[Math.floor(sortedRtt.length / 2)];
          // Use the least-delayed round trip so a one-off main-thread stall does not
          // poison the clock offset and hide the real end-to-end latency.
          let best = null;
          for (const s of samples) {
            if (s.offset != null && (!best || s.rtt < best.rtt)) best = s;
          }
          if (best) state.clockOffsetMs = best.offset;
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
    if (msg.gamepad) state.gamepadInfo = Object.assign({ backend: 'off', label: '', reason: '', vigem_available: false, max_slots: GAMEPAD_MAX_SLOTS }, msg.gamepad);
    if (Array.isArray(msg.gamepad_slots)) state.gamepadSlots = msg.gamepad_slots;
    if ('running' in msg) state.running = msg.running || null;
    if (msg.pause) state.pause = Object.assign({ paused: false, reason: '', since_ms: 0, game_id: '', pids: [], error: '' }, msg.pause);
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
    state.mediaError = '';
    document.body.classList.remove('has-frame');
    stopMediaSession();
    clearCanvas();
    if (doRefresh) refreshUi();
  }

  function clearCanvas() {
    if (!els.canvas) return;
    // The canvas is a transparent input overlay above the MSE <video>; only its intrinsic
    // dimensions matter for pointer coordinate mapping and E2E diagnostics.
    try { els.canvas.width = 0; els.canvas.height = 0; } catch (_) { /* ignore */ }
  }

  function onServerConfig(cfg) {
    const c = sanitizeServerConfig(cfg);
    state.config = c;
    // If the user is not currently changing settings locally, follow the host's active config.
    if (!configSendTimer) {
      if (c.fps !== state.settings.fps || c.max_width !== state.settings.max_width || c.quality !== state.settings.quality || c.auto_bitrate !== state.settings.auto_bitrate || c.encoder !== state.settings.encoder) {
        state.settings = { fps: c.fps, max_width: c.max_width, quality: c.quality, auto_bitrate: c.auto_bitrate, encoder: c.encoder };
        saveSettings();
        setSettingsForm(state.settings);
      }
    }
    updateStatsUi();
  }

// ------------------------------------------------------------
  // H.264 frame pipeline: WebCodecs (lowest latency) + MSE fallback
  // ------------------------------------------------------------
  function findAvcCodec(bytes) {
    for (let i = 0; i + 8 < bytes.length; i++) {
      if (bytes[i] === 0x61 && bytes[i + 1] === 0x76 && bytes[i + 2] === 0x63 && bytes[i + 3] === 0x43) {
        const profile = bytes[i + 5].toString(16).padStart(2, '0');
        const compat = bytes[i + 6].toString(16).padStart(2, '0');
        const level = bytes[i + 7].toString(16).padStart(2, '0');
        return `avc1.${profile}${compat}${level}`;
      }
    }
    return 'avc1.42C020';
  }

  // Extract the AVCDecoderConfigurationRecord payload from the fMP4 `avcC` box.
  // WebCodecs expects the raw record (version + profile + SPS/PPS), not the full init segment.
  function extractAvcConfig(bytes) {
    if (!bytes || bytes.length < 16) return null;
    const dv = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
    const isType = (i, a, b, c, d) => bytes[i] === a && bytes[i + 1] === b && bytes[i + 2] === c && bytes[i + 3] === d;
    for (let i = 4; i + 8 <= bytes.length; i++) {
      if (isType(i, 0x61, 0x76, 0x63, 0x43)) { // 'avcC'
        const boxStart = i - 4;
        const boxSize = dv.getUint32(boxStart, false);
        const start = i + 4;
        const end = boxSize >= 8 && boxStart + boxSize <= bytes.length ? boxStart + boxSize : bytes.length;
        if (end - start >= 7) return bytes.subarray(start, end);
      }
    }
    return null;
  }

  // Parse the single-sample moof+mdat fragment produced by the host and pull out the
  // AVCC access unit, its decode time (ticks at fps*1000) and byte range.
  function parseFragmentSample(payload) {
    const len = payload.byteLength;
    if (len < 24) return null;
    const dv = new DataView(payload.buffer, payload.byteOffset, len);
    const moofSize = dv.getUint32(0, false);
    if (moofSize < 16 || moofSize > len) return null;
    let decodeTicks = 0;
    let dataOffset = 0;
    let sampleSize = 0;
    let hasTfdt = false;
    let hasTrun = false;
    let off = 8;
    while (off + 8 <= moofSize) {
      const size = dv.getUint32(off, false);
      if (size < 8 || off + size > moofSize) break;
      if (payload[off + 4] === 0x74 && payload[off + 5] === 0x72 && payload[off + 6] === 0x61 && payload[off + 7] === 0x66) { // 'traf'
        let p = off + 8;
        const end = off + size;
        while (p + 8 <= end) {
          const cs = dv.getUint32(p, false);
          if (cs < 8 || p + cs > end) break;
          const t0 = payload[p + 4];
          const t1 = payload[p + 5];
          const t2 = payload[p + 6];
          const t3 = payload[p + 7];
          if (t0 === 0x74 && t1 === 0x66 && t2 === 0x64 && t3 === 0x74) { // 'tfdt'
            const ver = payload[p + 8];
            decodeTicks = ver === 1
              ? Number(dv.getBigUint64(p + 12, false))
              : dv.getUint32(p + 12, false);
            hasTfdt = true;
          } else if (t0 === 0x74 && t1 === 0x72 && t2 === 0x75 && t3 === 0x6e) { // 'trun'
            const ver = payload[p + 8];
            const flags = (payload[p + 9] << 16) | (payload[p + 10] << 8) | payload[p + 11];
            let q = p + 12;
            const count = dv.getUint32(q, false);
            q += 4;
            if (flags & 0x1) { dataOffset = dv.getInt32(q, false); q += 4; }
            if (flags & 0x4) { q += 4; } // first-sample-flags
            if (count >= 1) {
              if (flags & 0x100) { q += 4; } // sample duration
              if (flags & 0x200) { sampleSize = dv.getUint32(q, false); }
              hasTrun = true;
            }
            void ver;
          }
          p += cs;
        }
      }
      off += size;
    }
    if (!hasTfdt || !hasTrun || sampleSize <= 0 || dataOffset <= 0 || dataOffset + sampleSize > len) return null;
    return { sample: payload.subarray(dataOffset, dataOffset + sampleSize), decodeTicks };
  }

  function configureVideoDecoder(dec, m) {
    const base = { codec: m.codec, description: m.avcc, optimizeForLatency: true, hardwareAcceleration: 'prefer-hardware' };
    for (const cfg of [base, { codec: m.codec, description: m.avcc, optimizeForLatency: true }, { codec: m.codec, description: m.avcc }]) {
      try { dec.configure(cfg); return true; } catch (_) { /* try next */ }
    }
    return false;
  }

  function resetDecoderState(m) {
    m.awaitingKey = true;
    m.queueHighSince = 0;
    m.decoderStartedAt = nowMs();
    m.lastHandleAt = 0;
    m.rapidCount = 0;
    m.tsByTicks = new Map();
  }

  function startWebCodecsDecoder(m) {
    try {
      const dec = new VideoDecoder({
        output: (frame) => onWebCodecsFrame(m, frame),
        error: (err) => onWebCodecsError(m, err),
      });
      if (!configureVideoDecoder(dec, m)) {
        try { dec.close(); } catch (_) { /* ignore */ }
        return false;
      }
      m.decoder = dec;
      resetDecoderState(m);
      return true;
    } catch (_) {
      return false;
    }
  }

  function recordMediaLatency(hostTsMs) {
    if (state.clockOffsetMs == null || typeof hostTsMs !== 'number') return;
    const raw = Date.now() - hostTsMs - state.clockOffsetMs;
    if (!Number.isFinite(raw) || raw < -50 || raw > 3000) return;
    const v = Math.max(0, raw);
    state.mediaLatencyMs = state.mediaLatencyMs == null ? v : state.mediaLatencyMs * 0.8 + v * 0.2;
  }

  function onWebCodecsFrame(m, frame) {
    if (media !== m) {
      try { frame.close(); } catch (_) { /* ignore */ }
      return;
    }
    try {
      if (m.tsByTicks && typeof frame.timestamp === 'number') {
        const ticks = Math.round((frame.timestamp * Math.max(1, m.fps)) / 1000);
        const srcTs = m.tsByTicks.get(ticks);
        if (srcTs != null) {
          m.tsByTicks.delete(ticks);
          recordMediaLatency(srcTs);
        }
      }
      const fw = frame.displayWidth || m.width;
      const fh = frame.displayHeight || m.height;
      const canvas = els.canvas;
      if (canvas) {
        if (canvas.width !== fw || canvas.height !== fh) {
          canvas.width = fw;
          canvas.height = fh;
        }
        const ctx = m.ctx || (m.ctx = canvas.getContext('2d', { alpha: false, desynchronized: true }));
        if (ctx) ctx.drawImage(frame, 0, 0, fw, fh);
      }
      if (m.width !== fw || m.height !== fh) {
        m.width = fw;
        m.height = fh;
        syncVideoGeometry(m);
      }
      if (!m.firstFrame || !state.streamReady) {
        m.firstFrame = true;
        state.streamReady = true;
        document.body.classList.add('has-frame');
        syncVideoGeometry(m);
        perf.windowStart = 0;
        updateStatusOverlay();
        refreshUi();
      }
      perf.presentedInWindow++;
      perf.totalFrames++;
      perf.lastFrameAt = nowMs();
    } finally {
      try { frame.close(); } catch (_) { /* ignore */ }
    }
  }

  function onWebCodecsError(m, err) {
    if (media !== m) return;
    const msg = err && err.message ? err.message : String(err);
    console.warn('[LumaPlay] WebCodecs decoder error:', msg);
    if (!m.firstFrame) {
      fallbackToMse(m, msg);
      return;
    }
    resetWebCodecsDecoder(m, `decoder error: ${msg}`);
  }

  function fallbackToMse(m, reason) {
    webCodecsDisabled = true;
    document.body.classList.remove('wc-mode');
    try { if (m.decoder && m.decoder.state !== 'closed') m.decoder.close(); } catch (_) { /* ignore */ }
    m.decoder = null;
    scheduleMediaResync(m, `WebCodecs 不可用，回退 MSE：${reason}`);
  }

  function resetWebCodecsDecoder(m, reason, report = true) {
    if (media !== m) return;
    // Prefer reset() + configure() on the existing VideoDecoder: it drops the stale
    // decode queue immediately while keeping GPU decoder resources warm.
    let reused = false;
    const dec = m.decoder;
    if (dec && dec.state === 'configured') {
      try {
        dec.reset();
        reused = configureVideoDecoder(dec, m);
      } catch (_) {
        reused = false;
      }
    }
    if (!reused) {
      try { if (dec && dec.state !== 'closed') dec.close(); } catch (_) { /* ignore */ }
      m.decoder = null;
      if (!startWebCodecsDecoder(m)) {
        fallbackToMse(m, 'decoder recreate failed');
        return;
      }
    } else {
      resetDecoderState(m);
    }
    perf.resyncCount = (perf.resyncCount || 0) + 1;
    sendJson({ type: 'keyframe' });
    if (report) sendFeedback(true);
    console.warn('[LumaPlay] WebCodecs resync:', reason);
  }

  function syncVideoGeometry(m) {
    const v = els.video;
    if (!v) return;
    const vw = v.videoWidth || (m && m.width) || 0;
    const vh = v.videoHeight || (m && m.height) || 0;
    if (vw > 0 && vh > 0 && els.canvas) {
      if (els.canvas.width !== vw) els.canvas.width = vw;
      if (els.canvas.height !== vh) els.canvas.height = vh;
    }
    layoutStream();
  }

  function layoutStream() {
    const v = els.video;
    const frame = els.frame;
    const stage = els.stage;
    if (!v || !frame || !stage) return;
    const vw = v.videoWidth || (media && media.width) || 0;
    const vh = v.videoHeight || (media && media.height) || 0;
    const sw = stage.clientWidth;
    const sh = stage.clientHeight;
    if (!vw || !vh || !sw || !sh) return;
    const scale = Math.min(sw / vw, sh / vh);
    frame.style.width = `${Math.max(2, Math.floor(vw * scale))}px`;
    frame.style.height = `${Math.max(2, Math.floor(vh * scale))}px`;
  }

  function stopMediaSession() {
    if (resyncTimer) {
      clearTimeout(resyncTimer);
      resyncTimer = 0;
    }
    document.body.classList.remove('wc-mode');
    const m = media;
    media = null;
    if (m) {
      m.generation++;
      m.queue.length = 0;
      if (m.decoder) {
        try { if (m.decoder.state !== 'closed') m.decoder.close(); } catch (_) { /* ignore */ }
        m.decoder = null;
      }
      if (m.sb) {
        try { m.sb.removeEventListener('updateend', m.onUpdateEnd); } catch (_) { /* ignore */ }
        try { m.sb.removeEventListener('error', m.onSbError); } catch (_) { /* ignore */ }
      }
      if (m.ms) {
        try { if (m.ms.readyState === 'open') m.ms.endOfStream(); } catch (_) { /* ignore */ }
        try { m.ms.removeEventListener('sourceopen', m.onSourceOpen); } catch (_) { /* ignore */ }
      }
      if (m.url) {
        try { URL.revokeObjectURL(m.url); } catch (_) { /* ignore */ }
      }
    }
    const v = els.video;
    if (v) {
      try { v.pause(); } catch (_) { /* ignore */ }
      try { v.removeAttribute('src'); v.load(); } catch (_) { /* ignore */ }
    }
  }

  function clearPendingFrames() {
    stopMediaSession();
  }

  function scheduleMediaResync(m, reason) {
    if (media !== m) return;
    if (resyncTimer) return;
    console.warn('[LumaPlay] H.264 stream resync:', reason);
    resyncTimer = setTimeout(() => {
      resyncTimer = 0;
      if (media !== m) return;
      if (state.connected && state.screen === 'stream') {
        toast('视频流正在重新同步…', 1800);
        openSocket(true);
      }
    }, 160);
  }

  function parseBinaryMessage(buf) {
    if (!(buf instanceof ArrayBuffer) || buf.byteLength < 4) return;
    const dv = new DataView(buf);
    const magic = dv.getUint32(0, true);
    if (magic === MAGIC_AUDIO) {
      const count = (buf.byteLength - 4) >> 1;
      if (count > 0) handleAudioFrame(new Int16Array(buf, 4, count));
      return;
    }
    if (magic === MAGIC_AUDIO_OPUS) {
      if (buf.byteLength > 4) handleOpusPacket(new Uint8Array(buf, 4));
      return;
    }
    if (buf.byteLength < 16) return;
    if (magic === MAGIC_INIT) {
      if (buf.byteLength <= 16) return;
      const streamId = dv.getUint32(4, true);
      const width = dv.getUint16(8, true);
      const height = dv.getUint16(10, true);
      const fps = dv.getUint16(12, true);
      const bitrate = dv.getUint16(14, true) * 1000;
      handleStreamInit(streamId, width, height, fps, bitrate, new Uint8Array(buf, 16));
    } else if (magic === MAGIC_FRAME) {
      if (buf.byteLength <= 24) return;
      const streamId = dv.getUint32(4, true);
      const seq = dv.getUint32(8, true);
      const tsMs = Number(dv.getBigUint64(12, true));
      const flags = dv.getUint32(20, true);
      handleStreamFrame(streamId, seq, tsMs, (flags & 1) !== 0, new Uint8Array(buf, 24));
    }
  }

  function handleStreamInit(streamId, width, height, fps, bitrate, initBytes) {
    const codec = findAvcCodec(initBytes);
    state.mediaError = '';
    state.streamReady = false;
    document.body.classList.remove('has-frame', 'wc-mode');
    stopMediaSession();
    const gen = ++mediaGeneration;

    // Preferred path: WebCodecs VideoDecoder bypasses the MSE buffering pipeline, so a
    // decoded frame is painted on the canvas as soon as it leaves the decoder.
    if (!webCodecsDisabled) {
      const avcc = extractAvcConfig(initBytes);
      if (avcc) {
        const m = {
          mode: 'webcodecs',
          generation: gen,
          streamId, width, height, fps, bitrate, codec,
          initBytes, avcc, decoder: null, ctx: null,
          ms: null, sb: null, queue: [], op: null, appending: false,
          lastSeq: 0, firstFrame: false, ended: false, awaitingKey: true,
          onUpdateEnd: null, onSbError: null, onSourceOpen: null,
        };
        if (startWebCodecsDecoder(m)) {
          media = m;
          document.body.classList.add('wc-mode');
          const v = els.video;
          if (v) {
            try { v.pause(); v.removeAttribute('src'); v.load(); } catch (_) { /* ignore */ }
          }
          syncVideoGeometry(m);
          refreshUi();
          return;
        }
        webCodecsDisabled = true;
      }
    }
    startMseSession(gen, streamId, width, height, fps, bitrate, codec, initBytes);
  }

  function startMseSession(gen, streamId, width, height, fps, bitrate, codec, initBytes) {
    const MS = window.MediaSource || window.ManagedMediaSource;
    if (!MS) {
      state.mediaError = '当前浏览器不支持 Media Source Extensions，无法播放 H.264 串流。请使用最新版 Chrome / Edge / Safari。';
      updateStatusOverlay();
      return;
    }
    const mime = `video/mp4; codecs="${codec}"`;
    if (typeof MS.isTypeSupported === 'function' && !MS.isTypeSupported(mime)) {
      state.mediaError = `当前浏览器不支持 H.264 MSE 解码（${codec}）。请更新 Chrome / Edge，或改用 Safari / Chrome。`;
      updateStatusOverlay();
      return;
    }
    state.mediaError = '';
    state.streamReady = false;
    document.body.classList.remove('has-frame');
    stopMediaSession();
    const ms = new MS();
    const m = {
      mode: 'mse',
      generation: gen,
      streamId, width, height, fps, bitrate, codec, mime, ms,
      url: URL.createObjectURL(ms),
      sb: null, queue: [], op: null, appending: false,
      lastSeq: 0, firstFrame: false, ended: false,
      onUpdateEnd: null, onSbError: null, onSourceOpen: null,
    };
    media = m;
    m.onSourceOpen = () => {
      if (media !== m) return;
      try {
        const sb = ms.addSourceBuffer(mime);
        sb.mode = 'segments';
        m.sb = sb;
        m.onUpdateEnd = () => onSourceBufferUpdateEnd(m);
        m.onSbError = () => scheduleMediaResync(m, 'SourceBuffer error event');
        sb.addEventListener('updateend', m.onUpdateEnd);
        sb.addEventListener('error', m.onSbError);
        m.queue.unshift({ type: 'init', data: initBytes, size: 0 });
        pumpMedia(m);
      } catch (err) {
        scheduleMediaResync(m, `addSourceBuffer failed: ${err && err.message}`);
      }
    };
    ms.addEventListener('sourceopen', m.onSourceOpen, { once: true });
    const v = els.video;
    v.muted = true;
    v.playsInline = true;
    v.autoplay = true;
    v.src = m.url;
    syncVideoGeometry(m);
    refreshUi();
  }

  function handleStreamFrame(streamId, seq, tsMs, keyframe, payload) {
    const m = media;
    if (!m || m.streamId !== streamId) return;
    if (seq <= m.lastSeq) return;
    m.lastSeq = seq;
    if (m.mode === 'webcodecs') {
      if (!m.decoder) return;
      const bytes = payload.byteLength + 24;
      perf.bytesInWindow += bytes;
      // After a reset we wait for a fresh IDR; deltas would reference a cleared DPB.
      if (m.awaitingKey && !keyframe) return;
      // A stalled main thread (page load, GC, tab switch) delivers its buffered
      // WebSocket frames in one tight burst. Jump to the live edge with a fresh IDR
      // instead of feeding dozens of stale frames to the decoder.
      const handleNow = nowMs();
      if (handleNow - (m.lastHandleAt || 0) < 3) {
        m.rapidCount = (m.rapidCount || 0) + 1;
      } else {
        m.rapidCount = 0;
      }
      m.lastHandleAt = handleNow;
      if (m.rapidCount >= 8 && !m.awaitingKey) {
        m.rapidCount = 0;
        resetWebCodecsDecoder(m, `live-edge jump after burst (queue ${m.decoder ? m.decoder.decodeQueueSize : 0})`, false);
        return;
      }
      const frag = parseFragmentSample(payload);
      if (!frag) return;
      if (keyframe) m.awaitingKey = false;
      // A TCP burst (e.g. right after joining) can briefly queue several frames in the
      // decoder even though it drains faster than real time. Only resync when the queue
      // stays deep for a sustained period or grows far past a frame of slack.
      const q = m.decoder.decodeQueueSize;
      const warm = m.decoderStartedAt && nowMs() - m.decoderStartedAt < 1500;
      if (warm) {
        // Let a freshly created decoder drain the join burst instead of resetting it:
        // resetting restarts GPU warm-up and would feed back into more backlog.
        m.queueHighSince = 0;
      } else if (q >= 36) {
        resetWebCodecsDecoder(m, `decode queue backlog (${q})`);
        m.queueHighSince = 0;
        if (!keyframe) return;
        m.awaitingKey = false;
      } else if (q >= 8) {
        const tNow = nowMs();
        if (!m.queueHighSince) {
          m.queueHighSince = tNow;
        } else if (tNow - m.queueHighSince >= 200) {
          resetWebCodecsDecoder(m, `decode queue backlog (${q})`);
          m.queueHighSince = 0;
          if (!keyframe) return;
          m.awaitingKey = false;
        }
      } else {
        m.queueHighSince = 0;
      }
      if (m.tsByTicks) {
        m.tsByTicks.set(frag.decodeTicks, tsMs);
        if (m.tsByTicks.size > 240) m.tsByTicks.delete(m.tsByTicks.keys().next().value);
      }
      try {
        const chunk = new EncodedVideoChunk({
          type: keyframe ? 'key' : 'delta',
          timestamp: Math.round((frag.decodeTicks * 1000) / Math.max(1, m.fps)),
          duration: Math.round(1e6 / Math.max(1, m.fps)),
          data: frag.sample,
        });
        m.decoder.decode(chunk);
        perf.framesInWindow++;
      } catch (err) {
        resetWebCodecsDecoder(m, `decode failed: ${err && err.message}`);
      }
      return;
    }
    if (m.queue.length > 480) {
      scheduleMediaResync(m, 'append queue backlog');
      return;
    }
    if (!m.frameTsList) m.frameTsList = [];
    m.frameTsList.push(tsMs);
    m.queue.push({ type: 'frame', seq, tsMs, keyframe, data: payload, size: payload.byteLength });
    pumpMedia(m);
  }

  function pumpMedia(m) {
    if (!m || media !== m || !m.sb || m.appending || !m.queue.length || m.ended) return;
    const item = m.queue.shift();
    m.appending = true;
    m.op = item;
    try {
      m.sb.appendBuffer(item.data);
    } catch (err) {
      m.appending = false;
      m.op = null;
      if (err && err.name === 'QuotaExceededError') {
        m.queue.unshift(item);
        trimBuffer(m, true);
        return;
      }
      scheduleMediaResync(m, `appendBuffer failed: ${err && err.message}`);
    }
  }

  function onSourceBufferUpdateEnd(m) {
    if (media !== m) return;
    m.appending = false;
    const op = m.op;
    m.op = null;
    if (op && op.type === 'frame') onFrameAppended(m, op);
    pumpMedia(m);
  }

  function onFrameAppended(m, item) {
    if (media !== m) return;
    const t = nowMs();
    const first = !m.firstFrame || !state.streamReady;
    if (first) {
      m.firstFrame = true;
      state.streamReady = true;
      document.body.classList.add('has-frame');
      syncVideoGeometry(m);
      perf.windowStart = 0;
      updateStatusOverlay();
      refreshUi();
      startVideoPlayback(m);
    }
    // Keep MSE pinned to the live edge even after frames were skipped during a resync.
    chaseLiveEdge();
    perf.framesInWindow++;
    perf.bytesInWindow += (item.size || 0) + 24;
    perf.decodeMsInWindow += 0;
    perf.lastFrameAt = t;
    perf.totalFrames++;
  }

  function startVideoPlayback(m) {
    const v = els.video;
    if (!v || media !== m) return;
    v.muted = true;
    const p = v.play();
    if (p && typeof p.catch === 'function') {
      p.catch(() => {
        if (media !== m) return;
        setTimeout(() => {
          if (media === m) {
            const retry = v.play();
            if (retry && typeof retry.catch === 'function') retry.catch(() => {});
          }
        }, 220);
      });
    }
    chaseLiveEdge();
  }

  function chaseLiveEdge() {
    const v = els.video;
    const m = media;
    if (!v || !m || m.mode === 'webcodecs' || !state.streamReady) return;
    if (v.readyState < 2) return;
    const b = v.buffered;
    if (!b.length) return;
    const start = b.start(0);
    const end = b.end(b.length - 1);
    const ct = v.currentTime;
    const target = Math.max(start, end - 0.06);
    if (ct < start - 0.02 || ct > end - 0.004) {
      try { v.currentTime = target; } catch (_) { /* ignore */ }
      return;
    }
    // Keep playback at the live edge so MSE buffering never accumulates latency.
    if (end - ct > 0.20) {
      try { v.currentTime = target; } catch (_) { /* ignore */ }
    }
  }

  function trimBuffer(m, aggressive = false) {
    if (!m || media !== m || m.mode === 'webcodecs' || !m.sb || m.appending || m.ended) return;
    if (m.queue.length > 0 && !aggressive) return;
    if (m.ms.readyState !== 'open') return;
    const v = els.video;
    if (!v) return;
    const b = v.buffered;
    if (!b.length) return;
    const start = b.start(0);
    const ct = v.currentTime;
    let removeEnd = ct - 1.2;
    if (aggressive) removeEnd = Math.max(start, b.end(b.length - 1) - 0.5);
    if (removeEnd - start < 0.8) return;
    m.appending = true;
    m.op = { type: 'remove' };
    try {
      m.sb.remove(start, removeEnd);
    } catch (_) {
      m.appending = false;
      m.op = null;
      return;
    }
    if (aggressive) {
      // If a previous queue item existed, retry it after the remove completes.
    }
  }

  function bindVideoFrameStats() {
    const v = els.video;
    if (!v || !hasVideoFrameCallback || videoFrameHookBound) return;
    videoFrameHookBound = true;
    const onFrame = (_now, metadata) => {
      if (state.screen === 'stream' && state.streamReady) {
        perf.presentedInWindow++;
        const m = media;
        if (m && m.mode === 'mse' && m.frameTsList && metadata && Number.isFinite(metadata.mediaTime)) {
          const idx = Math.round(metadata.mediaTime * m.fps);
          const srcTs = m.frameTsList[idx];
          if (srcTs != null) recordMediaLatency(srcTs);
        }
      }
      try { v.requestVideoFrameCallback(onFrame); } catch (_) { /* ignore */ }
    };
    try { v.requestVideoFrameCallback(onFrame); } catch (_) { videoFrameHookBound = false; }
  }

  function resetPerf() {
    perf.windowStart = 0;
    perf.framesInWindow = 0;
    perf.presentedInWindow = 0;
    perf.bytesInWindow = 0;
    perf.decodeMsInWindow = 0;
    perf.fpsDisplay = 0;
    perf.mbpsDisplay = 0;
    perf.decodeDisplay = 0;
    perf.lastFrameAt = 0;
    state.latencyMs = null;
    state.rttSamples = [];
    state.mediaLatencyMs = null;
    perf.feedbackAt = 0;
  }

  function tickStats() {
    if (state.screen === 'stream' && state.connected) {
      const t = nowMs();
      chaseLiveEdge();
      if (state.streamReady) sendFeedback(false);
      const v = els.video;
      const usingWebCodecs = !!(media && media.mode === 'webcodecs');
      if (!usingWebCodecs && state.streamReady && v && v.paused && media && media.ms && media.ms.readyState === 'open') {
        try {
          const p = v.play();
          if (p && typeof p.catch === 'function') p.catch(() => {});
        } catch (_) { /* ignore */ }
      }
      if (media && !usingWebCodecs) trimBuffer(media);
      if (!perf.windowStart) perf.windowStart = t;
      const dt = (t - perf.windowStart) / 1000;
      if (dt >= 0.45) {
        perf.fpsDisplay = usingWebCodecs
          ? perf.presentedInWindow / dt
          : (hasVideoFrameCallback ? perf.presentedInWindow / dt : perf.framesInWindow / dt);
        perf.mbpsDisplay = (perf.bytesInWindow * 8) / dt / 1e6;
        perf.decodeDisplay = 0;
        perf.framesInWindow = 0;
        perf.presentedInWindow = 0;
        perf.bytesInWindow = 0;
        perf.decodeMsInWindow = 0;
        perf.windowStart = t;
      }
    }
    updateStatsUi();
  }

  // ------------------------------------------------------------
  // Audio playback (WebAudio AudioWorklet with ScriptProcessor fallback,
  // raw PCM from host WASAPI loopback, browser-local volume via GainNode)
  // ------------------------------------------------------------
  function audioGainValue() {
    const a = state.audio;
    return a.muted ? 0 : clamp(Number(a.volume) || 0, 0, 100) / 100;
  }

  function applyAudioGain() {
    const a = state.audio;
    if (!a.gain || !a.ctx) return;
    const value = audioGainValue();
    try {
      if (typeof a.gain.gain.setTargetAtTime === 'function' && a.ctx.state === 'running') {
        a.gain.gain.setTargetAtTime(value, a.ctx.currentTime, 0.012);
      } else {
        a.gain.gain.value = value;
      }
    } catch (_) {
      try { a.gain.gain.value = value; } catch (_) { /* ignore */ }
    }
  }

  function publishAudioStats(player, d) {
    if (!d || d.type !== 'stats' || state.audio.player !== player) return;
    const rate = (state.audio.ctx && state.audio.ctx.sampleRate) || state.audio.sampleRate || 48000;
    state.audio.bufferMs = +((d.bufferedFrames || 0) / rate * 1000).toFixed(1);
    state.audio.targetMs = +(((d.targetFrames || 0) / rate) * 1000).toFixed(1);
    state.audio.started = !!d.started;
    state.audio.underruns = d.underruns || 0;
    state.audio.droppedFrames = d.droppedFrames || 0;
    state.audio.playedFrames = d.playedFrames || 0;
  }

  // Fallback player: same adaptive jitter buffer as the AudioWorklet, driven from
  // ScriptProcessorNode.onaudioprocess. Works on plain HTTP LAN origins (where
  // AudioWorklet is hidden because it is restricted to secure contexts), older
  // Safari / iOS and browsers without AudioWorklet.
  function createScriptPcmPlayer(ctx, sampleRate, onStats) {
    const perMs = sampleRate / 1000;
    const st = {
      chunks: [],
      offset: 0,
      bufferedFrames: 0,
      targetFrames: Math.round(AUDIO_SCRIPT_TARGET_MS * perMs),
      padFrames: Math.round(AUDIO_SCRIPT_PAD_MS * perMs),
      minTargetFrames: Math.round(AUDIO_SCRIPT_MIN_TARGET_MS * perMs),
      maxTargetFrames: Math.round(AUDIO_SCRIPT_MAX_TARGET_MS * perMs),
      maxFrames: 0,
      started: false,
      starvedAt: 0,
      pendingUnderrun: false,
      underruns: 0,
      droppedFrames: 0,
      playedFrames: 0,
      lastReportFrames: 0,
      stableFrames: 0,
    };
    st.maxFrames = st.targetFrames + st.padFrames;
    let proc;
    try {
      proc = ctx.createScriptProcessor(AUDIO_SCRIPT_BUFFER_SIZE, 1, 2);
    } catch (_) {
      proc = ctx.createScriptProcessor(AUDIO_SCRIPT_BUFFER_SIZE, 1, 1);
    }
    let silent = null;
    if (typeof ctx.createConstantSource === 'function') {
      try {
        silent = ctx.createConstantSource();
        silent.offset.value = 0;
        silent.connect(proc);
        silent.start();
      } catch (_) {
        silent = null;
      }
    }
    function clearQueue() {
      st.chunks.length = 0;
      st.offset = 0;
      st.bufferedFrames = 0;
      st.started = false;
      st.starvedAt = 0;
      st.pendingUnderrun = false;
      st.stableFrames = 0;
    }
    function push(samples) {
      if (!samples || !samples.length) return;
      if (st.pendingUnderrun) {
        st.pendingUnderrun = false;
        if (ctx.currentTime - st.starvedAt <= 0.12) {
          st.underruns++;
          st.targetFrames = Math.min(st.maxTargetFrames, st.targetFrames + Math.round(sampleRate * 0.015));
          st.maxFrames = st.targetFrames + st.padFrames;
        }
      }
      st.chunks.push(samples);
      st.bufferedFrames += samples.length / 2;
      while (st.bufferedFrames > st.maxFrames && st.chunks.length > 1) {
        const old = st.chunks.shift();
        const oldFrames = old.length / 2;
        st.bufferedFrames -= oldFrames;
        st.droppedFrames += oldFrames;
      }
    }
    proc.onaudioprocess = (ev) => {
      const out = ev.outputBuffer;
      const frames = out.length;
      const out0 = out.getChannelData(0);
      const out1 = out.numberOfChannels > 1 ? out.getChannelData(1) : null;
      if (!st.started && st.bufferedFrames >= st.targetFrames) st.started = true;
      if (!st.started) {
        out0.fill(0);
        if (out1) out1.fill(0);
      } else {
        let written = 0;
        while (written < frames && st.chunks.length) {
          const cur = st.chunks[0];
          const total = cur.length / 2;
          const avail = total - st.offset;
          const take = Math.min(avail, frames - written);
          for (let i = 0; i < take; i++) {
            const base = (st.offset + i) * 2;
            const l = cur[base] || 0;
            const r = cur[base + 1] || 0;
            out0[written + i] = out1 ? l : (l + r) * 0.5;
            if (out1) out1[written + i] = r;
          }
          written += take;
          st.offset += take;
          st.bufferedFrames = Math.max(0, st.bufferedFrames - take);
          if (st.offset >= total) { st.chunks.shift(); st.offset = 0; }
        }
        if (written < frames) {
          st.started = false;
          st.starvedAt = ctx.currentTime;
          st.pendingUnderrun = true;
          st.stableFrames = 0;
          out0.fill(0, written);
          if (out1) out1.fill(0, written);
        } else {
          st.stableFrames += frames;
          if (st.stableFrames >= sampleRate * 15) {
            st.stableFrames = 0;
            if (st.targetFrames > st.minTargetFrames) {
              st.targetFrames = Math.max(st.minTargetFrames, st.targetFrames - Math.round(sampleRate * 0.005));
              st.maxFrames = st.targetFrames + st.padFrames;
            }
          }
        }
      }
      st.playedFrames += frames;
      if (st.playedFrames - st.lastReportFrames >= Math.max(1024, Math.round(sampleRate * 0.1))) {
        st.lastReportFrames = st.playedFrames;
        try {
          onStats({
            type: 'stats',
            bufferedFrames: st.bufferedFrames,
            targetFrames: st.targetFrames,
            started: st.started,
            underruns: st.underruns,
            droppedFrames: st.droppedFrames,
            playedFrames: st.playedFrames,
          });
        } catch (_) { /* ignore */ }
      }
    };
    return {
      kind: 'script',
      node: proc,
      push,
      clear: clearQueue,
      destroy() {
        try { proc.onaudioprocess = null; } catch (_) { /* ignore */ }
        if (silent) {
          try { silent.stop(); } catch (_) { /* ignore */ }
          try { silent.disconnect(); } catch (_) { /* ignore */ }
        }
        try { proc.disconnect(); } catch (_) { /* ignore */ }
      },
    };
  }

  function syncAudioUi() {
    if (!els.btnAudio) return;
    const a = state.audio;
    const running = !!(a.ctx && a.ctx.state === 'running');
    const volume = clampInt(a.volume == null ? 100 : a.volume, 0, 100);
    const audible = !a.muted && volume > 0;
    const on = a.available && audible;
    els.btnAudio.classList.toggle('on', on && running);
    els.btnAudio.classList.toggle('muted', !!a.muted || volume === 0 || !a.available);
    if (els.audioLabel) {
      let text = '音频';
      if (!a.available) text = a.initFailed ? '音频不可用' : '无音频';
      else if (a.muted) text = '已静音';
      else if (volume === 0) text = '音量为 0';
      else if (running) text = '音频开';
      else text = '点按启用音频';
      els.audioLabel.textContent = text;
    }
    if (els.audioVolume) {
      if (document.activeElement !== els.audioVolume && clampInt(els.audioVolume.value, 0, 100) !== volume) {
        els.audioVolume.value = String(volume);
      }
      els.audioVolume.disabled = !a.available || !!a.initFailed;
      els.audioVolume.setAttribute('aria-valuetext', `${volume}%`);
      els.audioVolume.title = `浏览器音量 ${volume}%（只影响本设备，不改变 Windows 主机音量）`;
    }
    if (els.audioVolumeVal) els.audioVolumeVal.textContent = `${volume}%`;
    let title;
    if (!a.available) {
      title = a.initFailed ? '当前浏览器不支持音频播放（缺少 WebAudio 支持）' : '主机未检测到可用的音频输出设备';
    } else if (a.muted) {
      title = `点击开启主机系统声音 · 浏览器音量 ${volume}%（不影响电脑音量）`;
    } else if (running) {
      const codecText = a.codec === 'opus' ? 'Opus 96 kbps' : `PCM ${a.sampleRate || 48000} Hz`;
      title = `点击静音 · 浏览器音量 ${volume}%（独立于电脑音量）· 主机 ${codecText}`;
    } else {
      title = '浏览器需要一次点击才能播放声音，点击画面或此按钮启用';
    }
    els.btnAudio.title = title;
    if (els.btnAudioUse) els.btnAudioUse.setAttribute('href', a.muted || volume === 0 || !a.available ? '#i-volume-off' : '#i-volume');
  }

  function setAudioVolume(value, persist = true) {
    const a = state.audio;
    a.volume = clampInt(value, 0, 100);
    if (persist) {
      try { localStorage.setItem(STORAGE.audioVolume, String(a.volume)); } catch (_) { /* ignore */ }
    }
    applyAudioGain();
    syncAudioUi();
  }

  // Called synchronously inside a user gesture (connect tap / screen tap) so browsers with
  // autoplay restrictions (iOS Safari, Chrome) unlock playback before audio_config arrives.
  function unlockAudioContext(ctx) {
    if (!ctx) return;
    try {
      if (typeof ctx.createBufferSource === 'function') {
        const buf = ctx.createBuffer(1, 1, ctx.sampleRate || 48000);
        const src = ctx.createBufferSource();
        src.buffer = buf;
        src.connect(ctx.destination);
        src.start(0);
      }
    } catch (_) { /* ignore */ }
    try {
      const p = ctx.resume();
      if (p && typeof p.then === 'function') p.then(() => { applyAudioGain(); syncAudioUi(); }).catch(() => {});
    } catch (_) { /* ignore */ }
  }

  function prewarmAudio() {
    try {
      const AudioCtor = window.AudioContext || window.webkitAudioContext;
      if (!AudioCtor) return;
      if (!state.audioWarmCtx || state.audioWarmCtx.state === 'closed') {
        try { state.audioWarmCtx = new AudioCtor({ sampleRate: 48000, latencyHint: 'interactive' }); }
        catch (_) {
          try { state.audioWarmCtx = new AudioCtor({ latencyHint: 'interactive' }); }
          catch (_) { state.audioWarmCtx = null; }
        }
      }
      unlockAudioContext(state.audioWarmCtx);
    } catch (_) { /* ignore */ }
  }

  function resumeAudio() {
    const a = state.audio;
    if (!a.ctx) {
      // Audio config has not arrived yet; unlock a context now while we still have the gesture.
      prewarmAudio();
      return;
    }
    if (a.ctx.state !== 'running') {
      // Safari may report 'interrupted' in addition to 'suspended'; both resume the same way.
      unlockAudioContext(a.ctx);
    }
  }

  function closeAudio() {
    audioGeneration++;
    const a = state.audio;
    const player = a.player;
    const ctx = a.ctx;
    const gain = a.gain;
    a.player = null;
    a.node = null;
    a.ctx = null;
    a.gain = null;
    a.engine = 'none';
    a.available = false;
    a.sampleRate = 0;
    a.initFailed = false;
    a.frames = 0;
    a.packets = 0;
    a.bytes = 0;
    a.bufferMs = 0;
    a.targetMs = AUDIO_TARGET_MS;
    a.started = false;
    a.underruns = 0;
    a.droppedFrames = 0;
    a.playedFrames = 0;
    stopOpusDecoder();
    a.codec = 'pcm';
    a.opusAvailable = false;
    a.opusRequested = false;
    a.opusTimestamp = 0;
    a.opusChunks = 0;
    a.opusBytes = 0;
    a.opusDecodedFrames = 0;
    a.opusErrors = 0;
    a.opusFallback = '';
    a.opusNegotiationSeq = (a.opusNegotiationSeq || 0) + 1;
    if (player) { try { player.destroy(); } catch (_) { /* ignore */ } }
    if (gain) { try { gain.disconnect(); } catch (_) { /* ignore */ } }
    if (ctx) {
      try {
        const p = ctx.close();
        if (p && typeof p.catch === 'function') p.catch(() => {});
      } catch (_) { /* ignore */ }
    }
    syncAudioUi();
  }

  // ------------------------------------------------------------
  // Opus audio (LMA2) — WebCodecs AudioDecoder when available (HTTPS/localhost),
  // otherwise the vendored WASM libopus decoder (works on plain-HTTP LAN origins).
  // Falls back to raw PCM (LMA1) if neither decoder can decode.
  // ------------------------------------------------------------
  function browserHasWebCodecsOpus() {
    return typeof window.AudioDecoder === 'function' && typeof window.EncodedAudioChunk === 'function';
  }

  function browserCanDecodeOpus() {
    if (browserHasWebCodecsOpus()) return true;
    return typeof WebAssembly === 'object' && typeof WebAssembly.instantiate === 'function';
  }

  let opusDecoderScriptPromise = null;
  function loadOpusDecoderCtor() {
    const lib = window['opus-decoder'];
    if (lib && typeof lib.OpusDecoder === 'function') return Promise.resolve(lib.OpusDecoder);
    if (!opusDecoderScriptPromise) {
      opusDecoderScriptPromise = new Promise((resolve, reject) => {
        const s = document.createElement('script');
        s.src = '/assets/opus-decoder.min.js';
        s.async = true;
        s.onload = () => {
          const l = window['opus-decoder'];
          if (l && typeof l.OpusDecoder === 'function') {
            resolve(l.OpusDecoder);
          } else {
            opusDecoderScriptPromise = null;
            reject(new Error('opus-decoder 脚本未导出 OpusDecoder'));
          }
        };
        s.onerror = () => {
          opusDecoderScriptPromise = null;
          try { s.remove(); } catch (_) { /* ignore */ }
          reject(new Error('无法加载 /assets/opus-decoder.min.js'));
        };
        (document.head || document.documentElement).appendChild(s);
      });
    }
    return opusDecoderScriptPromise;
  }

  function buildOpusHead(channels) {
    const head = new Uint8Array(19);
    head.set([0x4f, 0x70, 0x75, 0x73, 0x48, 0x65, 0x61, 0x64], 0); // "OpusHead"
    head[8] = 1; // version
    head[9] = channels === 1 ? 1 : 2;
    const dv = new DataView(head.buffer);
    dv.setUint16(10, 0, true); // pre-skip
    dv.setUint32(12, 48000, true); // input sample rate (Opus is always 48 kHz)
    dv.setInt16(16, 0, true); // output gain
    head[18] = 0; // channel mapping family 0 (mono/stereo)
    return head;
  }

  function stopOpusDecoder() {
    const dec = state.audio.opusDecoder;
    state.audio.opusDecoder = null;
    if (dec) { try { dec.close(); } catch (_) { /* ignore */ } }
  }

  function pushDecodedAudio(floats) {
    const a = state.audio;
    if (!a.ctx || !a.player || a.muted) return;
    if (a.ctx.state !== 'running') return;
    try { a.player.push(floats); } catch (_) { /* ignore */ }
  }

  /// Interleaves decoded planar float channels (mono duplicated) and feeds the PCM player.
  function emitOpusPlanes(a, planes, frames) {
    if (!frames || !planes || !planes.length) return;
    const left = planes[0];
    const right = planes.length > 1 ? planes[1] : planes[0];
    const out = new Float32Array(frames * 2);
    for (let i = 0, j = 0; i < frames; i++) { out[j++] = left[i]; out[j++] = right[i]; }
    a.opusDecodedFrames += frames;
    pushDecodedAudio(out);
  }

  function createWebCodecsOpusDecoder(a, sampleRate, channels) {
    const outChannels = channels === 1 ? 1 : 2;
    let inner = null;
    const wrapper = {
      kind: 'webcodecs',
      state: 'configured',
      get decodeQueueSize() { return inner ? inner.decodeQueueSize : 0; },
      decodePacket(packet, timestampUs) {
        inner.decode(new window.EncodedAudioChunk({ type: 'key', timestamp: timestampUs, duration: 10000, data: packet }));
      },
      close() {
        wrapper.state = 'closed';
        try { inner.close(); } catch (_) { /* ignore */ }
      },
    };
    inner = new window.AudioDecoder({
      output: (audioData) => {
        try {
          if (a.opusDecoder !== wrapper) return;
          const frames = audioData.numberOfFrames;
          if (!frames) return;
          const srcCh = audioData.numberOfChannels || outChannels;
          const planes = [];
          for (let c = 0; c < Math.min(2, srcCh); c++) {
            const plane = new Float32Array(frames);
            audioData.copyTo(plane, { planeIndex: c, format: 'f32-planar' });
            planes.push(plane);
          }
          emitOpusPlanes(a, planes, frames);
        } catch (_) {
          a.opusErrors++;
        } finally {
          try { audioData.close(); } catch (_) { /* ignore */ }
        }
      },
      error: (err) => {
        if (a.opusDecoder !== wrapper) return;
        a.opusErrors++;
        console.warn('[LumaPlay] Opus 解码器错误，回退到 PCM:',
          err && err.message ? err.message : err);
        fallbackToPcm('decoder_error');
      },
    });
    inner.configure({
      codec: 'opus',
      sampleRate,
      numberOfChannels: outChannels,
      description: buildOpusHead(outChannels),
    });
    return wrapper;
  }

  async function createWasmOpusDecoder(a) {
    const Ctor = await loadOpusDecoderCtor();
    const inner = new Ctor();
    await inner.ready;
    const wrapper = {
      kind: 'wasm',
      state: 'configured',
      decodeQueueSize: 0,
      decodePacket(packet) {
        const r = inner.decodeFrame(packet);
        if (r && r.samplesDecoded > 0 && r.channelData && r.channelData.length) {
          emitOpusPlanes(a, r.channelData, r.samplesDecoded);
        }
      },
      close() {
        wrapper.state = 'closed';
        try { inner.free(); } catch (_) { /* ignore */ }
      },
    };
    return wrapper;
  }

  async function startOpusDecoder(sampleRate, channels) {
    const a = state.audio;
    stopOpusDecoder();
    a.opusTimestamp = 0;
    try {
      if (browserHasWebCodecsOpus()) return createWebCodecsOpusDecoder(a, sampleRate, channels);
      return await createWasmOpusDecoder(a);
    } catch (e) {
      console.warn('[LumaPlay] 初始化 Opus 解码器失败:',
        e && e.message ? e.message : e);
      return null;
    }
  }

  function fallbackToPcm(reason) {
    const a = state.audio;
    if (a.codec !== 'opus' && a.opusFallback) return;
    a.opusNegotiationSeq = (a.opusNegotiationSeq || 0) + 1;
    a.codec = 'pcm';
    a.opusFallback = reason || 'fallback';
    a.opusRequested = true;
    stopOpusDecoder();
    a.opusTimestamp = 0;
    try { if (a.player) a.player.clear(); } catch (_) { /* ignore */ }
    if (state.connected) sendJson({ type: 'audio_codec', codec: 'pcm' });
    syncAudioUi();
  }

  async function applyAudioCodec(cfg, sampleRate, channels) {
    const a = state.audio;
    const token = (a.opusNegotiationSeq = (a.opusNegotiationSeq || 0) + 1);
    a.opusAvailable = !!cfg.opus_available;
    const wantOpus = cfg.codec === 'opus' || cfg.format === 'opus';
    if (wantOpus) {
      if (!browserCanDecodeOpus()) { fallbackToPcm('decoder_unavailable'); return; }
      if (!a.opusDecoder || a.opusDecoder.state === 'closed') {
        const gen = audioGeneration;
        const dec = await startOpusDecoder(sampleRate, channels);
        // A newer audio_config, reconnect or fallback superseded this decoder init.
        if (token !== a.opusNegotiationSeq || gen !== audioGeneration || !state.connected) {
          if (dec) { try { dec.close(); } catch (_) { /* ignore */ } }
          return;
        }
        if (!dec) { fallbackToPcm('decoder_init_failed'); return; }
        a.opusDecoder = dec;
      }
      a.codec = 'opus';
      a.opusFallback = '';
      syncAudioUi();
      return;
    }
    a.codec = 'pcm';
    stopOpusDecoder();
    // Host currently encodes PCM (endpoint loopback or encoder disabled): allow a new
    // negotiation once Opus becomes available again, unless this client already decided
    // the decoder cannot handle Opus (kept via opusFallback / opusRequested).
    if (!a.opusAvailable && !a.opusFallback) a.opusRequested = false;
    if (!a.opusRequested && audioCodecPref !== 'pcm' && a.opusAvailable && browserCanDecodeOpus()) {
      a.opusRequested = true;
      sendJson({ type: 'audio_codec', codec: 'opus' });
    }
    syncAudioUi();
  }

  function handleOpusPacket(packet) {
    const a = state.audio;
    a.opusChunks++;
    a.opusBytes += packet.length;
    const ts = a.opusTimestamp;
    a.opusTimestamp += 10000; // 10 ms in microseconds
    const dec = a.opusDecoder;
    if (a.codec !== 'opus' || !dec || dec.state !== 'configured') return;
    if (!a.ctx || !a.player || a.muted || a.ctx.state !== 'running') return;
    try {
      dec.decodePacket(packet, ts);
    } catch (e) {
      a.opusErrors++;
      if (a.opusErrors === 1) {
        console.warn('[LumaPlay] Opus 解码失败:', e && e.message ? e.message : e);
      }
    }
  }

  async function setupAudio(cfg) {
    if (!cfg || !state.connected) return;
    const sampleRate = Number(cfg.sample_rate) || 48000;
    const channels = Number(cfg.channels) || 2;
    const a = state.audio;
    if (a.ctx && a.player && a.sampleRate === sampleRate) {
      a.available = true;
      a.initFailed = false;
      await applyAudioCodec(cfg, sampleRate, channels);
      return;
    }
    const AudioCtor = window.AudioContext || window.webkitAudioContext;
    if (!AudioCtor) {
      a.available = false;
      a.initFailed = true;
      a.engine = 'none';
      syncAudioUi();
      return;
    }
    const gen = ++audioGeneration;
    if (a.player) { try { a.player.destroy(); } catch (_) { /* ignore */ } a.player = null; }
    a.node = null;
    if (a.gain) { try { a.gain.disconnect(); } catch (_) { /* ignore */ } a.gain = null; }
    if (a.ctx) { try { const p = a.ctx.close(); if (p && p.catch) p.catch(() => {}); } catch (_) { /* ignore */ } a.ctx = null; }
    let ctx = null;
    let gain = null;
    let player = null;
    try {
      const warm = state.audioWarmCtx;
      if (warm && warm.state !== 'closed' && Math.abs((warm.sampleRate || 0) - sampleRate) < 1) {
        ctx = warm;
        state.audioWarmCtx = null;
      } else {
        if (warm) {
          try { if (warm.state !== 'closed') { const p = warm.close(); if (p && p.catch) p.catch(() => {}); } } catch (_) { /* ignore */ }
          state.audioWarmCtx = null;
        }
        try {
          ctx = new AudioCtor({ sampleRate, latencyHint: 'interactive' });
        } catch (_) {
          ctx = new AudioCtor({ latencyHint: 'interactive' });
        }
      }
      gain = ctx.createGain();
      gain.gain.value = audioGainValue();
      gain.connect(ctx.destination);

      // AudioWorklet is only exposed in secure contexts (HTTPS / localhost) and not
      // in older browsers. Try it first, then transparently fall back to ScriptProcessor.
      const workletUsable = !!(ctx.audioWorklet && typeof ctx.audioWorklet.addModule === 'function'
        && typeof window.AudioWorkletNode === 'function');
      if (workletUsable) {
        try {
          const blob = new Blob([AUDIO_WORKLET_SRC], { type: 'application/javascript' });
          const url = URL.createObjectURL(blob);
          try {
            await ctx.audioWorklet.addModule(url);
          } finally {
            try { URL.revokeObjectURL(url); } catch (_) { /* ignore */ }
          }
          if (gen !== audioGeneration || !state.connected) {
            try { const p = ctx.close(); if (p && p.catch) p.catch(() => {}); } catch (_) { /* ignore */ }
            try { gain.disconnect(); } catch (_) { /* ignore */ }
            return;
          }
          const node = new window.AudioWorkletNode(ctx, 'luma-pcm-player', {
            numberOfInputs: 0,
            numberOfOutputs: 1,
            outputChannelCount: [2],
          });
          node.port.postMessage({
            type: 'config',
            channels: 2,
            sampleRate: ctx.sampleRate,
            targetMs: AUDIO_TARGET_MS,
            padMs: AUDIO_PAD_MS,
            minTargetMs: AUDIO_MIN_TARGET_MS,
            maxTargetMs: AUDIO_MAX_TARGET_MS,
          });
          node.connect(gain);
          const wp = {
            kind: 'worklet',
            node,
            push(samples) { node.port.postMessage({ type: 'pcm', samples }, [samples.buffer]); },
            clear() { try { node.port.postMessage({ type: 'clear' }); } catch (_) { /* ignore */ } },
            destroy() {
              try { node.port.onmessage = null; } catch (_) { /* ignore */ }
              try { node.port.postMessage({ type: 'clear' }); } catch (_) { /* ignore */ }
              try { node.disconnect(); } catch (_) { /* ignore */ }
            },
          };
          node.port.onmessage = (ev) => publishAudioStats(wp, ev.data);
          player = wp;
        } catch (workletErr) {
          console.warn('[LumaPlay] AudioWorklet 不可用，回退到 ScriptProcessor 音频播放:',
            workletErr && workletErr.message ? workletErr.message : workletErr);
        }
      }
      if (!player) {
        player = createScriptPcmPlayer(ctx, ctx.sampleRate || sampleRate, (d) => publishAudioStats(player, d));
        player.node.connect(gain);
      }
      if (gen !== audioGeneration || !state.connected) {
        try { player.destroy(); } catch (_) { /* ignore */ }
        try { gain.disconnect(); } catch (_) { /* ignore */ }
        try { const p = ctx.close(); if (p && p.catch) p.catch(() => {}); } catch (_) { /* ignore */ }
        return;
      }
      a.ctx = ctx;
      a.player = player;
      a.node = player.node;
      a.gain = gain;
      a.engine = player.kind;
      a.sampleRate = sampleRate;
      a.channels = channels;
      a.available = true;
      a.initFailed = false;
      a.frames = 0;
      a.packets = 0;
      a.bytes = 0;
      a.bufferMs = 0;
      a.targetMs = player.kind === 'script' ? AUDIO_SCRIPT_TARGET_MS : AUDIO_TARGET_MS;
      a.started = false;
      a.underruns = 0;
      a.droppedFrames = 0;
      a.playedFrames = 0;
      a.opusChunks = 0;
      a.opusBytes = 0;
      a.opusDecodedFrames = 0;
      a.opusErrors = 0;
      a.opusFallback = '';
      ctx.onstatechange = () => {
        if (state.audio.ctx !== ctx) return;
        // Suspended contexts drop incoming packets; flush the queue so resume starts clean.
        if (ctx.state === 'running') {
          applyAudioGain();
        } else if (state.audio.player) {
          try { state.audio.player.clear(); } catch (_) { /* ignore */ }
        }
        syncAudioUi();
      };
      if (ctx.state === 'suspended') {
        try { const p = ctx.resume(); if (p && typeof p.then === 'function') p.then(syncAudioUi).catch(() => {}); } catch (_) { /* ignore */ }
      }
      await applyAudioCodec(cfg, sampleRate, channels);
    } catch (e) {
      if (player) { try { player.destroy(); } catch (_) { /* ignore */ } }
      if (gain) { try { gain.disconnect(); } catch (_) { /* ignore */ } }
      if (ctx) { try { const p = ctx.close(); if (p && p.catch) p.catch(() => {}); } catch (_) { /* ignore */ } }
      if (gen === audioGeneration) {
        a.ctx = null;
        a.player = null;
        a.node = null;
        a.gain = null;
        a.engine = 'none';
        a.available = false;
        a.initFailed = true;
        syncAudioUi();
      }
      console.warn('[LumaPlay] 音频初始化失败:', e && e.message ? e.message : e);
    }
  }

  function handleAudioFrame(samples) {
    const a = state.audio;
    // Ignore raw PCM already in flight after this socket switched to Opus.
    if (a.codec === 'opus') return;
    a.packets++;
    a.bytes += samples.length * 2;
    a.frames += samples.length / 2;
    if (!a.ctx || !a.player || a.muted) return;
    if (a.ctx.state !== 'running') return;
    const n = samples.length;
    const floats = new Float32Array(n);
    if (IS_LITTLE_ENDIAN) {
      for (let i = 0; i < n; i++) floats[i] = samples[i] / 32768;
    } else {
      const dv = new DataView(samples.buffer, samples.byteOffset, samples.byteLength);
      for (let i = 0; i < n; i++) floats[i] = dv.getInt16(i * 2, true) / 32768;
    }
    try {
      a.player.push(floats);
    } catch (_) { /* ignore */ }
  }

  function toggleAudioMute() {
    const a = state.audio;
    if (!a.ctx || !a.player) {
      toast(a.initFailed ? '当前浏览器不支持音频播放（缺少 WebAudio 支持）。' : '主机未提供音频流（未检测到音频输出设备）。', 2400);
      return;
    }
    a.muted = !a.muted;
    try { localStorage.setItem(STORAGE.audioMuted, a.muted ? '1' : '0'); } catch (_) { /* ignore */ }
    try { a.player.clear(); } catch (_) { /* ignore */ }
    applyAudioGain();
    if (!a.muted) resumeAudio();
    syncAudioUi();
    toast(a.muted ? '音频已静音（浏览器端）' : `音频已开启 · 浏览器音量 ${clampInt(a.volume, 0, 100)}%`, 1400);
  }

  // ------------------------------------------------------------
  // Input: keyboard / mouse / pointer lock
  // ------------------------------------------------------------
  const inputEncoder = typeof TextEncoder !== 'undefined' ? new TextEncoder() : null;

  function recordKey(code, down) {
    if (!inputEncoder || !code) return null;
    const raw = inputEncoder.encode(code);
    if (!raw.length || raw.length > 48) return null;
    const out = new Uint8Array(3 + raw.length);
    out[0] = INPUT_TAG.KEY;
    out[1] = down ? 1 : 0;
    out[2] = raw.length;
    out.set(raw, 3);
    return out;
  }
  function recordMouseRel(dx, dy) {
    const out = new Uint8Array(9);
    const v = new DataView(out.buffer);
    out[0] = INPUT_TAG.MOUSE_REL;
    v.setFloat32(1, dx, true);
    v.setFloat32(5, dy, true);
    return out;
  }
  function recordMouseAbs(x, y) {
    const out = new Uint8Array(5);
    const v = new DataView(out.buffer);
    out[0] = INPUT_TAG.MOUSE_ABS;
    v.setUint16(1, Math.round(clamp(x, 0, 1) * 65535), true);
    v.setUint16(3, Math.round(clamp(y, 0, 1) * 65535), true);
    return out;
  }
  function recordMouseButton(btn, down) {
    return new Uint8Array([INPUT_TAG.MOUSE_BUTTON, btn & 255, down ? 1 : 0]);
  }
  function recordWheel(dx, dy) {
    const out = new Uint8Array(5);
    const v = new DataView(out.buffer);
    out[0] = INPUT_TAG.WHEEL;
    v.setInt16(1, Math.round(clamp(dx, -32768, 32767)), true);
    v.setInt16(3, Math.round(clamp(dy, -32768, 32767)), true);
    return out;
  }
  function recordGamepadDisconnected(slot = 1) {
    return new Uint8Array([INPUT_TAG.GAMEPAD_SLOTTED, slot & 0xff, 0]);
  }
  function recordGamepad(pad, slot = 1) {
    const out = new Uint8Array(32);
    const v = new DataView(out.buffer);
    out[0] = INPUT_TAG.GAMEPAD_SLOTTED;
    out[1] = slot & 0xff;
    out[2] = 1;
    let o = 3;
    for (let i = 0; i < 4; i++) {
      v.setInt16(o, Math.round(clamp(Number(pad.axes[i]) || 0, -1, 1) * 32767), true);
      o += 2;
    }
    for (let i = 0; i < 2; i++) {
      v.setUint16(o, Math.round(clamp(Number(pad.triggers[i]) || 0, 0, 1) * 65535), true);
      o += 2;
    }
    for (let i = 0; i < 17; i++) out[o++] = Math.round(clamp(Number(pad.buttons[i]) || 0, 0, 1) * 255);
    return out;
  }

  function resetInputLocal() {
    state.input.enabled = false;
    state.input.pointerLocked = false;
    state.input.touchRelative = false;
    resetVirtualPadLocal();
    resetTouchpadLocal();
    state.input.keysDown.clear();
    state.input.buttonsDown.clear();
    state.input.relX = 0;
    state.input.relY = 0;
    state.input.absDirty = false;
    state.input.lastAbsX = -1;
    state.input.lastAbsY = -1;
    state.input.pendingSince = 0;
    state.input.outbox.length = 0;
    if (state.input.flushTimer) {
      clearTimeout(state.input.flushTimer);
      state.input.flushTimer = 0;
    }
  }

  function releaseInputLocal() {
    state.input.touchRelative = false;
    resetVirtualPadLocal();
    resetTouchpadLocal();
    state.input.keysDown.clear();
    state.input.buttonsDown.clear();
    state.input.relX = 0;
    state.input.relY = 0;
    state.input.absDirty = false;
    state.input.pendingSince = 0;
    state.input.outbox.length = 0;
    if (state.input.flushTimer) {
      clearTimeout(state.input.flushTimer);
      state.input.flushTimer = 0;
    }
  }

  function releaseInputs() {
    releaseInputLocal();
    if (state.connected) sendReleaseAll();
  }

  function releasePointerLock() {
    try {
      if (document.pointerLockElement) document.exitPointerLock();
    } catch (_) { /* ignore */ }
  }

  function fullscreenSupported() {
    const root = document.documentElement;
    return !!(root.requestFullscreen || root.webkitRequestFullscreen || root.webkitEnterFullscreen);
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
    if (document.fullscreenElement || document.webkitFullscreenElement) { exitFullscreenSafe(); return; }
    if (!fullscreenSupported()) {
      toast('当前浏览器不支持网页全屏（如 iPhone Safari）：请横屏游玩，或「添加到主屏幕」获得沉浸显示。', 3200);
      return;
    }
    requestFullscreenSafe();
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
    if (state.spectate) return false;
    if (isTypingTarget(document.activeElement)) return false;
    if (state.input.pointerLocked) return true;
    if (state.touchUi) {
      // Hardware keyboards on tablets / phones (and the remote soft-keyboard bar)
      if (panelsOpen()) return false;
      return true;
    }
    if (state.mouseMode !== 'desktop') return false;
    if (panelsOpen()) return false;
    const ae = document.activeElement;
    return ae === els.canvas || ae === document.body || ae === null;
  }

  function activateControl(useFullscreen) {
    if (state.spectate) { toast('观战模式：只接收画面与声音，不发送键鼠 / 手柄输入'); return; }
    if (state.screen !== 'stream' || !state.connected || state.reconnecting || !state.streamReady) return;
    resumeAudio();
    if (state.capture.state !== 'running') return;
    closePanels(true);
    if (state.touchUi) {
      // Touch devices cannot use Pointer Lock: enable the on-screen controls directly.
      if (useFullscreen) {
        if (fullscreenSupported()) requestFullscreenSafe();
        else if (!touchRuntime.fullscreenHintShown) {
          touchRuntime.fullscreenHintShown = true;
          toast('当前浏览器不支持网页全屏（如 iPhone Safari）：横屏游玩，或「添加到主屏幕」获得沉浸显示。', 3200);
        }
      }
      closeMobileDock();
      blurMobileKeyboard();
      state.input.enabled = true;
      state.input.pointerLocked = false;
      state.input.touchRelative = state.touchMode === 'trackpad';
      resetVirtualPadLocal();
      resetTouchpadLocal();
      sendInputRecord({ kind: 'focus' }, INPUT_FOCUS_BYTES);
      refreshUi();
      if (!touchRuntime.touchHintShown) {
        touchRuntime.touchHintShown = true;
        const portrait = window.innerHeight > window.innerWidth;
        toast(state.touchMode === 'gamepad'
          ? (portrait ? '触控手柄已启用 · 横屏游玩视野更佳，右上角菜单可切换触控板' : '触控手柄已启用 · 右上角菜单可切换触控板或打开画质设置')
          : '触控板已启用 · 单指滑动 · 轻点左键 · 双指右键 / 滚动', 3000);
      }
      return;
    }
    if (state.mouseMode === 'locked') {
      requestPointerLockSafe();
      if (useFullscreen) requestFullscreenSafe();
    } else {
      if (useFullscreen) requestFullscreenSafe();
      state.input.enabled = true;
      try { els.canvas.focus({ preventScroll: true }); } catch (_) { /* ignore */ }
      sendInputRecord({ kind: 'focus' }, INPUT_FOCUS_BYTES);
      refreshUi();
    }
  }

  function deactivateControl() {
    if (document.pointerLockElement) {
      try { document.exitPointerLock(); } catch (_) { /* ignore */ }
    }
    state.input.enabled = false;
    state.input.pointerLocked = false;
    state.input.touchRelative = false;
    blurMobileKeyboard();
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

  function syncTouchModeUi() {
    if (els.touchModeButtons) {
      els.touchModeButtons.forEach((b) => b.classList.toggle('active', b.dataset.touchMode === state.touchMode));
    }
    if (state.touchUi) document.body.dataset.touchMode = state.touchMode;
    else delete document.body.dataset.touchMode;
  }

  function setMobileDock(open) {
    if (!state.touchUi) return;
    state.mobileDockOpen = !!open;
    document.body.classList.toggle('mobile-dock-open', state.mobileDockOpen);
    if (els.btnMobileMenu) {
      els.btnMobileMenu.classList.toggle('active', state.mobileDockOpen);
      els.btnMobileMenu.setAttribute('aria-expanded', state.mobileDockOpen ? 'true' : 'false');
    }
    if (state.mobileDockOpen) closePanels(true);
  }

  function toggleMobileDock() {
    if (!state.touchUi) return;
    setMobileDock(!state.mobileDockOpen);
  }

  function closeMobileDock() {
    if (state.mobileDockOpen || document.body.classList.contains('mobile-dock-open')) setMobileDock(false);
  }

  function setTouchMode(mode) {
    if (mode !== 'gamepad' && mode !== 'trackpad') return;
    if (!state.touchUi || state.touchMode === mode) return;
    const wasEnabled = state.input.enabled;
    if (wasEnabled) {
      releaseInputLocal();
      if (state.connected) sendReleaseAll();
    }
    blurMobileKeyboard();
    state.touchMode = mode;
    try { localStorage.setItem(STORAGE.touchMode, mode); } catch (_) { /* ignore */ }
    state.input.touchRelative = wasEnabled && mode === 'trackpad';
    syncTouchModeUi();
    refreshUi();
    closeMobileDock();
    toast(mode === 'gamepad'
      ? '已切换为「触控手柄」：双摇杆 + 十字键 + ABXY'
      : '已切换为「触控板」：单指移动 · 轻点左键 · 双指右键 / 滚动', 2200);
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
      sendInputRecord({ kind: 'focus' }, INPUT_FOCUS_BYTES);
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
      return false;
    }
    if (!state.input.absDirty && !force) return false;
    const x = state.input.absX;
    const y = state.input.absY;
    state.input.absDirty = false;
    if (!force && Math.abs(x - state.input.lastAbsX) < 0.0004 && Math.abs(y - state.input.lastAbsY) < 0.0004) return false;
    state.input.lastAbsX = x;
    state.input.lastAbsY = y;
    const qx = Math.round(x * 10000) / 10000;
    const qy = Math.round(y * 10000) / 10000;
    return sendInputRecord({ kind: 'mouse_move', x: qx, y: qy }, recordMouseAbs(x, y));
  }

  function mousePending() {
    const inp = state.input;
    if (!state.connected || !inp.enabled) return false;
    if (inp.pointerLocked || inp.touchRelative) return Math.abs(inp.relX) > 0.01 || Math.abs(inp.relY) > 0.01;
    if (state.mouseMode === 'desktop') return inp.absDirty;
    return false;
  }

  function noteMouseFlush(sent) {
    if (!sent) return;
    const inp = state.input;
    const now = nowMs();
    const delay = inp.pendingSince ? Math.max(0, now - inp.pendingSince) : 0;
    inp.lastQueueMs = delay;
    inp.queueMs = inp.queueMs ? inp.queueMs * 0.8 + delay * 0.2 : delay;
    inp.pendingSince = 0;
    inp.lastFlushAt = now;
    inp.mousePackets++;
  }

  function flushMouse() {
    const inp = state.input;
    if (inp.flushTimer) {
      clearTimeout(inp.flushTimer);
      inp.flushTimer = 0;
    }
    if (!state.connected || !inp.enabled) {
      inp.relX = 0;
      inp.relY = 0;
      inp.absDirty = false;
      inp.pendingSince = 0;
      return;
    }
    let sent = false;
    if (inp.pointerLocked || inp.touchRelative) {
      const dx = inp.relX;
      const dy = inp.relY;
      inp.relX = 0;
      inp.relY = 0;
      if (Math.abs(dx) > 0.01 || Math.abs(dy) > 0.01) {
        sent = sendInputRecord(
          { kind: 'mouse_rel', dx: Math.round(dx * 100) / 100, dy: Math.round(dy * 100) / 100 },
          recordMouseRel(dx, dy),
        );
      }
    } else if (state.mouseMode === 'desktop') {
      sent = flushAbsMouse(false);
    }
    if (sent) noteMouseFlush(true);
    else if (!mousePending()) inp.pendingSince = 0;
  }

  // Send mouse motion after at most 4 ms (immediately when the previous flush is older),
  // instead of holding it until the next requestAnimationFrame.
  function scheduleMouseFlush() {
    const inp = state.input;
    if (!mousePending()) return;
    const now = nowMs();
    if (!inp.pendingSince) inp.pendingSince = now;
    if (inp.flushTimer) return;
    const since = now - (inp.lastFlushAt || 0);
    if (since >= INPUT_FLUSH_INTERVAL_MS) {
      flushMouse();
      return;
    }
    inp.flushTimer = setTimeout(() => {
      inp.flushTimer = 0;
      if (state.screen === 'stream') flushMouse();
    }, Math.max(1, Math.ceil(INPUT_FLUSH_INTERVAL_MS - since)));
  }

  function onCanvasMouseDown(ev) {
    if (state.spectate) { resumeAudio(); return; }
    if (state.screen !== 'stream' || !state.connected || state.reconnecting) return;
    if (panelsOpen()) {
      closePanels(true);
      ev.preventDefault();
      return;
    }
    if (!state.input.enabled) {
      ev.preventDefault();
      activateControl(false);
      return;
    }
    if (state.touchUi) {
      // Touch input is handled by the virtual gamepad / trackpad layers.
      ev.preventDefault();
      return;
    }
    if (state.mouseMode === 'desktop') {
      const p = canvasCoords(ev);
      if (p) {
        state.input.absX = p.x;
        state.input.absY = p.y;
        state.input.absDirty = true;
        state.input.pendingSince = nowMs();
        flushMouse();
      }
    } else if (!state.input.pointerLocked) {
      return;
    }
    ev.preventDefault();
    const btn = typeof ev.button === 'number' ? ev.button : 0;
    if (state.input.buttonsDown.has(btn)) return;
    state.input.buttonsDown.add(btn);
    sendInputRecord({ kind: 'mouse_button', button: btn, action: 'down' }, recordMouseButton(btn, true));
  }

  function onWindowMouseUp(ev) {
    if (state.screen !== 'stream') return;
    const btn = typeof ev.button === 'number' ? ev.button : 0;
    if (!state.input.buttonsDown.has(btn)) return;
    state.input.buttonsDown.delete(btn);
    sendInputRecord({ kind: 'mouse_button', button: btn, action: 'up' }, recordMouseButton(btn, false));
  }

  function processMouseMove(ev) {
    if (state.screen !== 'stream' || !state.connected || !state.input.enabled) return;
    if (state.touchUi) return;
    if (state.input.pointerLocked) {
      const mx = Number(ev.movementX) || 0;
      const my = Number(ev.movementY) || 0;
      if (mx || my) {
        state.input.relX += mx * state.sensitivity;
        state.input.relY += my * state.sensitivity;
        scheduleMouseFlush();
      }
      return;
    }
    if (state.mouseMode === 'desktop' && ev.target === els.canvas) {
      const p = canvasCoords(ev);
      if (p) {
        state.input.absX = p.x;
        state.input.absY = p.y;
        state.input.absDirty = true;
        scheduleMouseFlush();
      }
    }
  }

  function onRawPointerMove(ev) {
    if (ev.pointerType && ev.pointerType !== 'mouse') return;
    state.input.lastRawPointerAt = nowMs();
    state.input.rawPointerEvents++;
    processMouseMove(ev);
  }

  function onDocumentMouseMove(ev) {
    if (HAS_RAW_POINTER && state.input.lastRawPointerAt && nowMs() - state.input.lastRawPointerAt < 80) return;
    processMouseMove(ev);
  }

  function onCanvasWheel(ev) {
    if (state.screen !== 'stream' || !state.connected || !state.input.enabled) return;
    if (!state.input.pointerLocked && state.mouseMode !== 'desktop') return;
    ev.preventDefault();
    let dx = Number(ev.deltaX) || 0;
    let dy = Number(ev.deltaY) || 0;
    if (ev.deltaMode === 1) { dx *= 16; dy *= 16; }
    else if (ev.deltaMode === 2) { dx *= 120; dy *= 120; }
    const wx = Math.round(clamp(dx, -1200, 1200));
    const wy = Math.round(clamp(dy, -1200, 1200));
    sendInputRecord({ kind: 'wheel', dx: wx, dy: wy }, recordWheel(wx, wy));
  }

  function onKeyDown(ev) {
    if (state.screen !== 'stream') return;
    if (ev.code === 'Escape' && panelsOpen()) {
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
    sendInputRecord(
      { kind: 'key', code: ev.code, action: 'down', key: typeof ev.key === 'string' && ev.key.length <= 24 ? ev.key : '' },
      recordKey(ev.code, true),
    );
  }

  function onKeyUp(ev) {
    if (state.screen !== 'stream') return;
    if (!state.input.keysDown.has(ev.code)) return;
    ev.preventDefault();
    ev.stopPropagation();
    state.input.keysDown.delete(ev.code);
    sendInputRecord({ kind: 'key', code: ev.code, action: 'up' }, recordKey(ev.code, false));
  }

  // ------------------------------------------------------------
  // Mobile touch controls: virtual gamepad, touchpad, soft keyboard
  // ------------------------------------------------------------
  function touchInputActive() {
    return state.touchUi && state.touchMode === 'gamepad' && state.input.enabled
      && state.screen === 'stream' && state.connected && !state.reconnecting;
  }
  function touchTrackpadActive() {
    return state.touchUi && state.touchMode === 'trackpad' && state.input.enabled
      && state.screen === 'stream' && state.connected && !state.reconnecting;
  }

  // --- virtual gamepad (reuses the standard 17-button / 4-axis / 2-trigger layout) ---
  function virtualPadApply() {
    if (!touchInputActive()) return;
    const vp = state.virtualPad;
    const prevEngaged = vp.engaged;
    vp.holding = vp.buttons.some((v) => v > 0.5)
      || Math.abs(vp.axes[0]) > 0.02 || Math.abs(vp.axes[1]) > 0.02
      || Math.abs(vp.axes[2]) > 0.02 || Math.abs(vp.axes[3]) > 0.02;
    const pad = {
      connected: true, id: VIRTUAL_PAD_ID,
      axes: vp.axes.slice(), buttons: vp.buttons.slice(), triggers: vp.triggers.slice(),
    };
    state.pad = pad;
    vp.engaged = true;
    state.input.virtualPadPackets = (state.input.virtualPadPackets || 0) + 1;
    sendGamepadSnapshot(pad, nowMs());
    if (!prevEngaged) refreshPadUi();
  }

  function resetVirtualPadLocal() {
    const vp = state.virtualPad;
    const hadVirtual = !!(state.pad && state.pad.id === VIRTUAL_PAD_ID);
    vp.holding = false;
    vp.engaged = false;
    vp.axes[0] = 0; vp.axes[1] = 0; vp.axes[2] = 0; vp.axes[3] = 0;
    for (let i = 0; i < 17; i++) vp.buttons[i] = 0;
    vp.triggers[0] = 0; vp.triggers[1] = 0;
    vp.buttonPointers.clear();
    touchRuntime.sticks.forEach((s) => {
      s.el.classList.remove('active');
      if (s.knob) s.knob.style.transform = 'translate(0px, 0px)';
    });
    if (els.vgButtons) els.vgButtons.forEach((b) => b.classList.remove('pressed'));
    if (hadVirtual) {
      state.pad = { connected: false, id: '', axes: [0, 0, 0, 0], buttons: new Array(17).fill(0), triggers: [0, 0] };
      state.padLastSent = 0;
      if (els.gamepadChip) refreshPadUi();
    }
  }

  function applyVirtualButton(idx, value, el) {
    if (!touchInputActive()) return;
    const vp = state.virtualPad;
    vp.buttons[idx] = value;
    if (idx === 6) vp.triggers[0] = value;
    if (idx === 7) vp.triggers[1] = value;
    if (el) el.classList.toggle('pressed', value > 0.5);
    virtualPadApply();
  }

  function onVirtualButtonDown(ev) {
    if (!touchInputActive()) return;
    const el = ev.currentTarget;
    const idx = parseInt(el.dataset.vbtn, 10);
    if (!Number.isInteger(idx) || idx < 0 || idx > 16) return;
    ev.preventDefault();
    ev.stopPropagation();
    const vp = state.virtualPad;
    if (vp.buttonPointers.has(idx)) return;
    vp.buttonPointers.set(idx, ev.pointerId);
    try { el.setPointerCapture(ev.pointerId); } catch (_) { /* ignore */ }
    applyVirtualButton(idx, 1, el);
  }

  function onVirtualButtonUp(ev) {
    const el = ev.currentTarget;
    const idx = parseInt(el.dataset.vbtn, 10);
    const vp = state.virtualPad;
    if (!Number.isInteger(idx) || vp.buttonPointers.get(idx) !== ev.pointerId) return;
    ev.preventDefault();
    vp.buttonPointers.delete(idx);
    applyVirtualButton(idx, 0, el);
  }

  function bindVirtualStick(el, axisIndex) {
    if (!el) return;
    const knob = el.querySelector('.vg-stick-knob');
    let activePointer = null;
    const move = (ev) => {
      if (activePointer !== ev.pointerId || !touchInputActive()) return;
      ev.preventDefault();
      const rect = el.getBoundingClientRect();
      if (rect.width <= 0 || rect.height <= 0) return;
      const cx = rect.left + rect.width / 2;
      const cy = rect.top + rect.height / 2;
      const max = rect.width * 0.30;
      let dx = ev.clientX - cx;
      let dy = ev.clientY - cy;
      const mag = Math.hypot(dx, dy);
      if (mag > max) { dx = (dx / mag) * max; dy = (dy / mag) * max; }
      const nx = dx / max;
      const ny = dy / max;
      const vp = state.virtualPad;
      vp.axes[axisIndex] = Math.abs(nx) < 0.06 ? 0 : clamp(nx, -1, 1);
      vp.axes[axisIndex + 1] = Math.abs(ny) < 0.06 ? 0 : clamp(ny, -1, 1);
      if (knob) knob.style.transform = `translate(${dx.toFixed(1)}px, ${dy.toFixed(1)}px)`;
      virtualPadApply();
    };
    const up = (ev) => {
      if (activePointer !== ev.pointerId) return;
      activePointer = null;
      const vp = state.virtualPad;
      vp.axes[axisIndex] = 0;
      vp.axes[axisIndex + 1] = 0;
      if (knob) knob.style.transform = 'translate(0px, 0px)';
      el.classList.remove('active');
      virtualPadApply();
    };
    el.addEventListener('pointerdown', (ev) => {
      if (!touchInputActive() || activePointer !== null) return;
      ev.preventDefault();
      ev.stopPropagation();
      activePointer = ev.pointerId;
      try { el.setPointerCapture(ev.pointerId); } catch (_) { /* ignore */ }
      el.classList.add('active');
      move(ev);
    });
    el.addEventListener('pointermove', move);
    el.addEventListener('pointerup', up);
    el.addEventListener('pointercancel', up);
    el.addEventListener('lostpointercapture', up);
    el.addEventListener('contextmenu', (ev) => ev.preventDefault());
    touchRuntime.sticks.push({ el, knob, axisIndex });
  }

  // --- touch trackpad (relative mouse + tap click + two-finger right click / scroll) ---
  function resetTouchpadLocal() {
    touchRuntime.tpPointers.clear();
    touchRuntime.tpGesture = { startT: 0, moved: false, maxFingers: 0 };
    touchRuntime.tpWheelAcc = 0;
    touchRuntime.holdButtons.forEach((h) => h.reset());
  }

  function sendTouchClick(btn) {
    if (!state.connected || !state.input.enabled) return;
    sendInputRecord({ kind: 'mouse_button', button: btn, action: 'down' }, recordMouseButton(btn, true));
    sendInputRecord({ kind: 'mouse_button', button: btn, action: 'up' }, recordMouseButton(btn, false));
    state.input.touchClicks = (state.input.touchClicks || 0) + 1;
  }

  function onTpPointerDown(ev) {
    if (!touchTrackpadActive()) return;
    ev.preventDefault();
    ev.stopPropagation();
    if (state.mobileDockOpen) { closeMobileDock(); return; }
    if (document.activeElement === els.mobileKeyInput) blurMobileKeyboard();
    try { els.tpSurface.setPointerCapture(ev.pointerId); } catch (_) { /* ignore */ }
    const tp = touchRuntime.tpPointers;
    if (!tp.size) touchRuntime.tpGesture = { startT: nowMs(), moved: false, maxFingers: 0 };
    tp.set(ev.pointerId, { x: ev.clientX, y: ev.clientY, startX: ev.clientX, startY: ev.clientY });
    touchRuntime.tpGesture.maxFingers = Math.max(touchRuntime.tpGesture.maxFingers, tp.size);
  }

  function onTpPointerMove(ev) {
    if (!touchTrackpadActive()) return;
    const tp = touchRuntime.tpPointers;
    const p = tp.get(ev.pointerId);
    if (!p) return;
    ev.preventDefault();
    const dx = ev.clientX - p.x;
    const dy = ev.clientY - p.y;
    p.x = ev.clientX;
    p.y = ev.clientY;
    const g = touchRuntime.tpGesture;
    if (Math.hypot(ev.clientX - p.startX, ev.clientY - p.startY) > TP_TAP_MOVE) g.moved = true;
    if (tp.size >= 2) {
      // Two-finger scroll: finger up -> wheel down (natural scrolling on the host)
      touchRuntime.tpWheelAcc -= dy * 1.2;
      let guard = 0;
      while (Math.abs(touchRuntime.tpWheelAcc) >= TP_WHEEL_STEP && guard++ < 4) {
        const sign = Math.sign(touchRuntime.tpWheelAcc);
        const wy = sign * 120;
        touchRuntime.tpWheelAcc -= sign * TP_WHEEL_STEP;
        sendInputRecord({ kind: 'wheel', dx: 0, dy: wy }, recordWheel(0, wy));
      }
      return;
    }
    if (dx || dy) {
      const sens = (state.sensitivity || 1) * TP_MOVE_SCALE;
      state.input.relX += dx * sens;
      state.input.relY += dy * sens;
      state.input.touchRelative = true;
      state.input.touchMoves = (state.input.touchMoves || 0) + 1;
      scheduleMouseFlush();
    }
  }

  function tpPointerEnd(ev, cancelled) {
    const tp = touchRuntime.tpPointers;
    if (!tp.has(ev.pointerId)) return;
    if (!touchTrackpadActive()) {
      tp.delete(ev.pointerId);
      if (!tp.size) touchRuntime.tpGesture = { startT: 0, moved: false, maxFingers: 0 };
      return;
    }
    ev.preventDefault();
    tp.delete(ev.pointerId);
    if (!tp.size) {
      const g = touchRuntime.tpGesture;
      const dur = nowMs() - g.startT;
      if (!cancelled && !g.moved && dur <= TP_TAP_MS) {
        sendTouchClick(g.maxFingers >= 2 ? 2 : 0);
      }
      touchRuntime.tpWheelAcc = 0;
      touchRuntime.tpGesture = { startT: 0, moved: false, maxFingers: 0 };
    }
  }
  function onTpPointerUp(ev) { tpPointerEnd(ev, false); }
  function onTpPointerCancel(ev) { tpPointerEnd(ev, true); }

  function bindTouchMouseHold(el, btn) {
    if (!el) return;
    let pointerId = null;
    const down = (ev) => {
      if (!touchTrackpadActive() || pointerId !== null) return;
      ev.preventDefault();
      ev.stopPropagation();
      pointerId = ev.pointerId;
      try { el.setPointerCapture(ev.pointerId); } catch (_) { /* ignore */ }
      el.classList.add('pressed');
      state.input.buttonsDown.add(btn);
      sendInputRecord({ kind: 'mouse_button', button: btn, action: 'down' }, recordMouseButton(btn, true));
    };
    const up = (ev) => {
      if (pointerId !== ev.pointerId) return;
      pointerId = null;
      el.classList.remove('pressed');
      state.input.buttonsDown.delete(btn);
      if (state.connected && state.input.enabled) {
        sendInputRecord({ kind: 'mouse_button', button: btn, action: 'up' }, recordMouseButton(btn, false));
      }
    };
    el.addEventListener('pointerdown', down);
    el.addEventListener('pointerup', up);
    el.addEventListener('pointercancel', up);
    el.addEventListener('lostpointercapture', up);
    el.addEventListener('contextmenu', (ev) => ev.preventDefault());
    touchRuntime.holdButtons.push({
      el,
      reset: () => { pointerId = null; el.classList.remove('pressed'); },
    });
  }

  // --- soft keyboard bridge: hidden textarea -> scan-code key taps ---
  const ASCII_KEY_DIRECT = {
    '-': 'Minus', '=': 'Equal', '[': 'BracketLeft', ']': 'BracketRight', '\\': 'Backslash',
    ';': 'Semicolon', "'": 'Quote', '`': 'Backquote', ',': 'Comma', '.': 'Period', '/': 'Slash',
  };
  const ASCII_KEY_SHIFTED = {
    '!': 'Digit1', '@': 'Digit2', '#': 'Digit3', '$': 'Digit4', '%': 'Digit5', '^': 'Digit6',
    '&': 'Digit7', '*': 'Digit8', '(': 'Digit9', ')': 'Digit0', '_': 'Minus', '+': 'Equal',
    '{': 'BracketLeft', '}': 'BracketRight', '|': 'Backslash', ':': 'Semicolon', '"': 'Quote',
    '~': 'Backquote', '<': 'Comma', '>': 'Period', '?': 'Slash',
  };
  function asciiKeyForChar(ch) {
    if (ch === '\n' || ch === '\r') return { code: 'Enter', shift: false };
    if (ch === '\t') return { code: 'Tab', shift: false };
    if (ch === ' ') return { code: 'Space', shift: false };
    if (ch >= 'a' && ch <= 'z') return { code: `Key${ch.toUpperCase()}`, shift: false };
    if (ch >= 'A' && ch <= 'Z') return { code: `Key${ch}`, shift: true };
    if (ch >= '0' && ch <= '9') return { code: `Digit${ch}`, shift: false };
    if (ASCII_KEY_SHIFTED[ch]) return { code: ASCII_KEY_SHIFTED[ch], shift: true };
    if (ASCII_KEY_DIRECT[ch]) return { code: ASCII_KEY_DIRECT[ch], shift: false };
    return null;
  }
  function sendKeyTap(code, shift) {
    if (!code) return;
    if (shift) sendInputRecord({ kind: 'key', code: 'ShiftLeft', action: 'down' }, recordKey('ShiftLeft', true));
    sendInputRecord({ kind: 'key', code, action: 'down' }, recordKey(code, true));
    sendInputRecord({ kind: 'key', code, action: 'up' }, recordKey(code, false));
    if (shift) sendInputRecord({ kind: 'key', code: 'ShiftLeft', action: 'up' }, recordKey('ShiftLeft', false));
    state.input.touchKeys = (state.input.touchKeys || 0) + 1;
  }
  function onMobileKeyInput() {
    const el = els.mobileKeyInput;
    if (!el || touchRuntime.composing) return;
    const prev = touchRuntime.mobileKeysLast || '';
    const next = el.value || '';
    if (next.length > 120) {
      el.value = '';
      touchRuntime.mobileKeysLast = '';
      return;
    }
    let prefix = 0;
    const maxPrefix = Math.min(prev.length, next.length);
    while (prefix < maxPrefix && prev.charCodeAt(prefix) === next.charCodeAt(prefix)) prefix++;
    let suffix = 0;
    const maxSuffix = Math.min(prev.length - prefix, next.length - prefix);
    while (suffix < maxSuffix
      && prev.charCodeAt(prev.length - 1 - suffix) === next.charCodeAt(next.length - 1 - suffix)) suffix++;
    const deleted = prev.length - prefix - suffix;
    const inserted = next.slice(prefix, next.length - suffix);
    for (let i = 0; i < deleted; i++) sendKeyTap('Backspace', false);
    for (const ch of inserted) {
      const k = asciiKeyForChar(ch);
      if (k) sendKeyTap(k.code, k.shift);
    }
    touchRuntime.mobileKeysLast = next;
  }
  function focusMobileKeyboard() {
    const el = els.mobileKeyInput;
    if (!el || !state.touchUi) return;
    touchRuntime.mobileKeysLast = '';
    el.value = '';
    try { el.focus({ preventScroll: true }); } catch (_) { try { el.focus(); } catch (_) { /* ignore */ } }
    if (els.tpBtnKeyboard) els.tpBtnKeyboard.classList.add('is-on');
    toast('已打开手机键盘：输入会发送到 Windows 主机（英文、数字与常用符号）', 2600);
  }
  function blurMobileKeyboard() {
    const el = els.mobileKeyInput;
    if (el) {
      try { el.blur(); } catch (_) { /* ignore */ }
      el.value = '';
    }
    touchRuntime.mobileKeysLast = '';
    if (els.tpBtnKeyboard) els.tpBtnKeyboard.classList.remove('is-on');
  }
  function toggleMobileKeyboard() {
    const el = els.mobileKeyInput;
    if (!el) return;
    if (document.activeElement === el) blurMobileKeyboard();
    else focusMobileKeyboard();
  }

  // ------------------------------------------------------------
// Gamepad bridge (Gamepad API → host) + rumble feedback
// ------------------------------------------------------------
  const rumbleRuntime = { lastSentAt: 0, lastLeft: 0, lastRight: 0, packets: 0, active: false };

  function handleRumbleMessage(msg) {
    const tune = state.gamepadTune || { rumble: true };
    const left = clamp(Number(msg.left) || 0, 0, 1);
    const right = clamp(Number(msg.right) || 0, 0, 1);
    const slot = Number(msg.slot) || 0;
    state.rumble = { left, right, slot };
    if (tune.rumble === false) return;
    if (left < 0.01 && right < 0.01 && !rumbleRuntime.active) return;
    const now = nowMs();
    if (now - rumbleRuntime.lastSentAt < 45) return;
    rumbleRuntime.lastSentAt = now;
    rumbleRuntime.lastLeft = left;
    rumbleRuntime.lastRight = right;
    rumbleRuntime.slot = slot;
    rumbleRuntime.packets++;
    rumbleRuntime.active = left >= 0.01 || right >= 0.01;
    // Route vibration only to the controller that owns this slot. Legacy hosts without a
    // slot field (slot === 0) still broadcast to all connected gamepads.
    const claims = state.gamepadClaims || {};
    const targetIndexes = new Set();
    let slotIsClaimed = false;
    for (const [key, c] of Object.entries(claims)) {
      if (!c || !c.slot) continue;
      if (slot > 0 && Number(c.slot) !== slot) continue;
      slotIsClaimed = true;
      const idx = Number(key);
      if (idx !== VIRTUAL_PAD_INDEX) targetIndexes.add(idx);
    }
    let pads = [];
    try { pads = navigator.getGamepads ? Array.from(navigator.getGamepads() || []) : []; } catch (_) { pads = []; }
    let delivered = false;
    for (const pad of pads) {
      if (!pad || !pad.connected || !pad.vibrationActuator) continue;
      const idx = Number.isInteger(pad.index) ? pad.index : pads.indexOf(pad);
      if (slot > 0 && slotIsClaimed && !targetIndexes.has(idx)) continue;
      const actuator = pad.vibrationActuator;
      if (typeof actuator.playEffect !== 'function') continue;
      try {
        const p = actuator.playEffect('dual-rumble', {
          startDelay: 0,
          duration: rumbleRuntime.active ? 140 : 20,
          strongMagnitude: left,
          weakMagnitude: right,
        });
        if (p && typeof p.catch === 'function') p.catch(() => {});
        delivered = true;
      } catch (_) { /* ignore */ }
    }
    // Mobile browsers: a short haptic tick when the game asks for strong rumble.
    if (!delivered && state.touchUi && typeof navigator.vibrate === 'function' && left + right > 0.55 && now - (rumbleRuntime.lastVibrateAt || 0) > 90) {
      rumbleRuntime.lastVibrateAt = now;
      try { navigator.vibrate(Math.round(12 + 34 * Math.max(left, right))); } catch (_) { /* ignore */ }
    }
  }

  // --- Multi-player gamepad slots (P1–P4) ---
  function primaryPhysicalPadIndex() {
    let best = null;
    for (const [key, p] of Object.entries(state.pads || {})) {
      const idx = Number(key);
      if (idx === VIRTUAL_PAD_INDEX || !p || !p.connected) continue;
      if (best == null || idx < best) best = idx;
    }
    return best;
  }

  function desiredSlotForPad(padIndex) {
    const pref = state.gamepadSlotPref;
    if (pref === 'auto') return null;
    const wanted = Number(pref);
    if (!Number.isInteger(wanted) || wanted < 1 || wanted > GAMEPAD_MAX_SLOTS) return null;
    const primary = primaryPhysicalPadIndex();
    if (padIndex === VIRTUAL_PAD_INDEX) return primary == null ? wanted : null;
    return padIndex === primary ? wanted : null;
  }

  function requestGamepadSlot(padIndex, label, force = false) {
    if (state.spectate || !state.connected || !state.clientId) return null;
    const now = nowMs();
    const existing = state.gamepadClaims[padIndex] || {};
    if (!force && existing.pending && now - (existing.sentAt || 0) < 1600) return existing;
    const desired = desiredSlotForPad(padIndex);
    const claim = Object.assign({}, existing, {
      pad: padIndex,
      requested: desired,
      pending: true,
      sentAt: now,
      label: String(label || '手柄').slice(0, 48),
    });
    state.gamepadClaims[padIndex] = claim;
    const ok = sendJson({ type: 'gamepad_claim', pad: padIndex, slot: desired, label: claim.label });
    if (!ok) claim.pending = false;
    renderGamepadSlots();
    return claim;
  }

  function ensureGamepadClaim(padIndex, label, t) {
    const c = state.gamepadClaims[padIndex];
    if (c && c.slot) {
      if (c.label !== String(label || '手柄').slice(0, 48)) requestGamepadSlot(padIndex, label, false);
      return c;
    }
    if (c && c.pending && t - (c.sentAt || 0) < 1600) return c;
    if (c && !c.slot && c.error && t < (c.retryAt || 0)) return c;
    if (state.spectate || !state.connected || !state.clientId) return c || null;
    return requestGamepadSlot(padIndex, label, true);
  }

  function releaseGamepadClaim(padIndex, notifyHost = true) {
    const c = state.gamepadClaims[padIndex];
    if (!c) return;
    if (notifyHost && c.slot) sendJson({ type: 'gamepad_release', pad: padIndex });
    delete state.gamepadClaims[padIndex];
    renderGamepadSlots();
  }

  function handleGamepadSlotMessage(msg) {
    const pad = Number(msg.pad) || 0;
    const c = state.gamepadClaims[pad] || (state.gamepadClaims[pad] = { pad });
    const requested = c.requested;
    c.pending = false;
    c.requested = null;
    if (Array.isArray(msg.slots)) state.gamepadSlots = msg.slots;
    if (msg.ok) {
      const prevSlot = Number(c.slot) || 0;
      c.slot = Number(msg.slot) || null;
      c.error = '';
      if (c.slot !== prevSlot) {
        if (state.pads && state.pads[pad]) state.pads[pad].lastSent = 0;
        if (pad === VIRTUAL_PAD_INDEX) state.padLastSent = 0;
      }
    } else {
      c.error = msg.error || '手柄槽位申请失败';
      c.retryAt = nowMs() + 4000;
      if (msg.slot) c.slot = Number(msg.slot);
      if (requested != null) {
        // Explicit slot was denied (occupied): fall back to the slot we actually own.
        const revert = c.slot ? String(c.slot) : 'auto';
        state.gamepadSlotPref = revert === 'auto' ? 'auto' : Number(revert);
        saveGamepadSlotPref();
      }
      toast(c.error, 3200);
    }
    refreshPadUi();
    renderGamepadSlots();
  }

  function setGamepadSlotPref(value) {
    const next = value === 'auto' ? 'auto' : clampInt(value, 1, GAMEPAD_MAX_SLOTS);
    state.gamepadSlotPref = next;
    saveGamepadSlotPref();
    const keys = new Set(Object.keys(state.gamepadClaims || {}).map(Number));
    for (const [k, p] of Object.entries(state.pads || {})) {
      if (p && p.connected) keys.add(Number(k));
    }
    if (state.virtualPad && (state.virtualPad.holding || state.virtualPad.engaged)) keys.add(VIRTUAL_PAD_INDEX);
    for (const padIndex of keys) {
      const p = state.pads && state.pads[padIndex];
      const label = padIndex === VIRTUAL_PAD_INDEX ? VIRTUAL_PAD_ID : ((p && p.id) || '手柄');
      if (!state.gamepadClaims[padIndex]) state.gamepadClaims[padIndex] = { pad: padIndex, slot: null, label };
      requestGamepadSlot(padIndex, label, true);
    }
    renderGamepadSlots();
    refreshPadUi();
  }

  function slotForPad(padIndex) {
    const c = state.gamepadClaims && state.gamepadClaims[padIndex];
    return c && Number(c.slot) >= 1 && Number(c.slot) <= GAMEPAD_MAX_SLOTS ? Number(c.slot) : 0;
  }

  function sendGamepadSnapshot(pad, t, padIndex, slot) {
    const resolvedSlot = Number(slot) || 1;
    state.input.gamepadPackets++;
    if (padIndex === VIRTUAL_PAD_INDEX) state.padLastSent = t;
    if (state.pads && state.pads[padIndex]) state.pads[padIndex].lastSent = t;
    sendInputRecord(
      { kind: 'gamepad', connected: true, slot: resolvedSlot, axes: pad.axes, buttons: pad.buttons, triggers: pad.triggers, id: pad.id },
      recordGamepad(pad, resolvedSlot),
    );
  }

  function sendGamepadDisconnected(padIndex, slot) {
    const resolvedSlot = Number(slot) || 1;
    sendInputRecord(
      { kind: 'gamepad', connected: false, slot: resolvedSlot },
      recordGamepadDisconnected(resolvedSlot),
    );
  }

  function shapePhysicalPad(raw, tune) {
    const dz = clamp(Number(tune.deadzone) || 0, 0, 0.45);
    const gain = clamp(Number(tune.sensitivity) || 1, 0.4, 2.5);
    const shapeAxis = (value, axisIdx) => {
      const v = Number(value);
      if (!Number.isFinite(v)) return 0;
      const a = Math.abs(v);
      if (a <= dz) return 0;
      let out = Math.sign(v) * clamp((a - dz) / (1 - dz), 0, 1) * gain;
      if (tune.invertY && (axisIdx === 1 || axisIdx === 3)) out = -out;
      return clamp(out, -1, 1);
    };
    const axes = [0, 1, 2, 3].map((i) => shapeAxis(raw.axes && raw.axes[i], i));
    const buttons = new Array(17).fill(0);
    const src = raw.buttons || [];
    for (let i = 0; i < 17; i++) {
      const b = src[i];
      let v = 0;
      if (b && typeof b === 'object') v = b.value != null ? Number(b.value) : (b.pressed ? 1 : 0);
      else if (b != null) v = Number(b);
      buttons[i] = Number.isFinite(v) ? clamp(v, 0, 1) : 0;
    }
    return {
      connected: true,
      id: raw.id || '标准手柄',
      axes,
      buttons,
      triggers: [buttons[6], buttons[7]],
    };
  }

  function physicalPadChanged(prev, next) {
    if (!prev || !prev.connected || prev.id !== next.id) return true;
    for (let i = 0; i < 4; i++) {
      if (Math.abs((next.axes[i] || 0) - (prev.axes[i] || 0)) > 0.015) return true;
    }
    for (let i = 0; i < 17; i++) {
      if (Math.abs((next.buttons[i] || 0) - (prev.buttons[i] || 0)) > 0.015) return true;
    }
    return false;
  }

  function disconnectPhysicalPad(idx) {
    const pads = state.pads || (state.pads = {});
    const prev = pads[idx];
    const slot = slotForPad(idx);
    if (prev && prev.connected && slot) sendGamepadDisconnected(idx, slot);
    if (prev) {
      pads[idx] = { connected: false, id: '', axes: [0, 0, 0, 0], buttons: new Array(17).fill(0), triggers: [0, 0], lastSent: 0 };
    }
    if (state.gamepadClaims[idx]) releaseGamepadClaim(idx, true);
    if (state.pad && state.pad.connected && state.pad.id === (prev && prev.id)) {
      const nextPrimary = primaryPhysicalPadIndex();
      state.pad = nextPrimary != null ? pads[nextPrimary] : { connected: false, id: '', axes: [0, 0, 0, 0], buttons: new Array(17).fill(0), triggers: [0, 0] };
      state.padLastSent = 0;
    }
    refreshPadUi();
    renderGamepadSlots();
  }

  // Changed snapshots are sent on the poll that detects them (up to 250 Hz on the 4 ms
  // timer, 32 bytes per slotted LUI1 gamepad record); unchanged state is refreshed at 20 Hz
  // so the host's stale-input housekeeping never neutralises a resting controller.
  // Every connected physical gamepad gets its own host slot (P1–P4), enabling local co-op
  // across multiple browsers and multiple controllers on one browser.
  function pollGamepad(now) {
    if (state.screen !== 'stream' || !state.connected || state.reconnecting || state.spectate) return;
    const t = (typeof now === 'number' && now > 0) ? now : nowMs();
    const vp = state.virtualPad;
    if (vp.holding || (vp.engaged && touchInputActive())) {
      const virtual = {
        connected: true, id: VIRTUAL_PAD_ID,
        axes: vp.axes.slice(), buttons: vp.buttons.slice(), triggers: vp.triggers.slice(),
      };
      const prevPad = state.pad;
      state.pad = virtual;
      if (!prevPad || !prevPad.connected || prevPad.id !== VIRTUAL_PAD_ID) refreshPadUi();
      const claim = ensureGamepadClaim(VIRTUAL_PAD_INDEX, VIRTUAL_PAD_ID, t);
      if (!claim || !claim.slot) return;
      if (!state.padLastSent || t - state.padLastSent >= GAMEPAD_KEEPALIVE_MS) {
        sendGamepadSnapshot(virtual, t, VIRTUAL_PAD_INDEX, claim.slot);
      }
      return;
    }
    if (typeof navigator.getGamepads !== 'function') return;
    let list = [];
    try { list = navigator.getGamepads() || []; } catch (_) { return; }
    const pads = state.pads || (state.pads = {});
    const connectedNow = new Map();
    for (let i = 0; i < list.length; i++) {
      const p = list[i];
      if (!p || !p.connected) continue;
      const idx = Number.isInteger(p.index) ? p.index : i;
      if (idx < 0 || idx === VIRTUAL_PAD_INDEX || idx > VIRTUAL_PAD_INDEX) continue;
      connectedNow.set(idx, p);
    }
    for (const key of Object.keys(pads)) {
      const idx = Number(key);
      if (idx === VIRTUAL_PAD_INDEX) continue;
      if (!connectedNow.has(idx) && pads[idx] && pads[idx].connected) disconnectPhysicalPad(idx);
    }
    const tune = state.gamepadTune || { deadzone: 0.08, sensitivity: 1, invertY: false };
    let primaryIdx = null;
    for (const [idx, raw] of connectedNow.entries()) {
      const label = raw.id || '标准手柄';
      const next = shapePhysicalPad(raw, tune);
      const prev = pads[idx];
      const changed = physicalPadChanged(prev, next);
      pads[idx] = prev ? Object.assign(prev, next) : Object.assign({ lastSent: 0 }, next);
      if (primaryIdx == null || idx < primaryIdx) primaryIdx = idx;
      const claim = ensureGamepadClaim(idx, label, t);
      if (!claim || !claim.slot) continue;
      const entry = pads[idx];
      if (changed || !entry.lastSent || t - entry.lastSent >= GAMEPAD_KEEPALIVE_MS) {
        sendGamepadSnapshot(next, t, idx, claim.slot);
      }
    }
    const primary = primaryIdx != null ? pads[primaryIdx] : null;
    const prevPrimary = state.pad;
    if (primary) {
      const same = prevPrimary && prevPrimary.connected && prevPrimary.id === primary.id && prevPrimary.axes === primary.axes;
      state.pad = primary;
      state.padLastSent = primary.lastSent || 0;
      if (!same) refreshPadUi();
    } else if (prevPrimary && prevPrimary.connected) {
      state.pad = { connected: false, id: '', axes: [0, 0, 0, 0], buttons: new Array(17).fill(0), triggers: [0, 0] };
      state.padLastSent = 0;
      refreshPadUi();
    }
    if (state.padUiCount !== connectedNow.size) {
      state.padUiCount = connectedNow.size;
      refreshPadUi();
    }
  }

  // ------------------------------------------------------------
  // Host hub: library, targets, security, recording, clipboard & gamepad tuning
  // ------------------------------------------------------------
  function escHtml(s) {
    return String(s == null ? '' : s).replace(/[&<>"']/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));
  }
  function fmtBytes(n) {
    n = Number(n) || 0;
    if (n >= 1024 * 1024) return `${(n / 1024 / 1024).toFixed(1)} MB`;
    if (n >= 1024) return `${(n / 1024).toFixed(0)} KB`;
    return `${n} B`;
  }
  function fmtDuration(ms) {
    const s = Math.max(0, Math.floor((Number(ms) || 0) / 1000));
    const m = Math.floor(s / 60);
    return `${String(m).padStart(2, '0')}:${String(s % 60).padStart(2, '0')}`;
  }
  function withKey(path) {
    return `${path}${path.includes('?') ? '&' : '?'}key=${encodeURIComponent(state.key)}`;
  }
  async function apiFetch(path, opts = {}) {
    const res = await fetch(withKey(path), Object.assign({ cache: 'no-store' }, opts));
    let data = null;
    try { data = await res.json(); } catch (_) { /* ignore */ }
    if (!res.ok || (data && data.ok === false)) {
      const err = new Error((data && data.error) || `请求失败（HTTP ${res.status}）`);
      err.status = res.status;
      throw err;
    }
    return data || {};
  }
  function apiPost(path, body) {
    return apiFetch(path, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(body || {}),
    });
  }
  function loadGamepadTune() {
    const def = { deadzone: 0.08, sensitivity: 1, invertY: false, rumble: true };
    try {
      const raw = JSON.parse(localStorage.getItem(STORAGE.gamepad) || 'null');
      if (raw && typeof raw === 'object') {
        return {
          deadzone: clamp(Number(raw.deadzone) || 0, 0, 0.45),
          sensitivity: clamp(Number(raw.sensitivity) || 1, 0.4, 2.5),
          invertY: !!raw.invertY,
          rumble: raw.rumble !== false,
        };
      }
    } catch (_) { /* ignore */ }
    return def;
  }
  function saveGamepadTune() {
    try { localStorage.setItem(STORAGE.gamepad, JSON.stringify(state.gamepadTune)); } catch (_) { /* ignore */ }
  }
  function renderGamepadTune() {
    const t = state.gamepadTune;
    if (els.hubGpDz) { els.hubGpDz.value = String(t.deadzone); els.hubGpDzVal.textContent = t.deadzone.toFixed(2); }
    if (els.hubGpSens) { els.hubGpSens.value = String(t.sensitivity); els.hubGpSensVal.textContent = `${t.sensitivity.toFixed(2)}×`; }
    if (els.hubGpInv) els.hubGpInv.checked = !!t.invertY;
    if (els.hubGpRumble) els.hubGpRumble.checked = t.rumble !== false;
  }

  function loadGamepadSlotPref() {
    try {
      const saved = localStorage.getItem(STORAGE.gamepadSlot);
      if (saved === 'auto') return 'auto';
      const n = Number(saved);
      if (Number.isInteger(n) && n >= 1 && n <= GAMEPAD_MAX_SLOTS) return n;
    } catch (_) { /* ignore */ }
    return 'auto';
  }
  function saveGamepadSlotPref() {
    try { localStorage.setItem(STORAGE.gamepadSlot, String(state.gamepadSlotPref)); } catch (_) { /* ignore */ }
  }
  function renderGamepadSlots() {
    if (els.hubGpSlot) els.hubGpSlot.value = String(state.gamepadSlotPref);
    const activeSlots = [];
    for (const c of Object.values(state.gamepadClaims || {})) {
      if (c && c.slot && !c.pending) activeSlots.push(Number(c.slot));
    }
    const unique = Array.from(new Set(activeSlots)).sort((a, b) => a - b);
    if (els.hubGpSlotHint) {
      const pref = state.gamepadSlotPref === 'auto' ? '自动分配' : `P${state.gamepadSlotPref}`;
      els.hubGpSlotHint.textContent = unique.length ? `当前 ${unique.map((n) => `P${n}`).join(' / ')}` : `偏好 ${pref}`;
    }
    if (!els.hubGpSlots) return;
    const slots = Array.isArray(state.gamepadSlots) ? state.gamepadSlots : [];
    if (!slots.length) {
      els.hubGpSlots.innerHTML = '<div class="gp-slot gp-slot-empty">连接主机后显示 P1–P4 槽位</div>';
      return;
    }
    const mySlots = new Set();
    for (const c of Object.values(state.gamepadClaims || {})) {
      if (c && c.slot) mySlots.add(Number(c.slot));
    }
    els.hubGpSlots.innerHTML = slots.map((s) => {
      const n = Number(s.slot) || 0;
      const occupied = !!s.occupied;
      const active = !!s.active;
      const mine = mySlots.has(n);
      const label = occupied ? (s.label || '已占用') : '空闲';
      const shortLabel = label.length > 11 ? `${label.slice(0, 11)}…` : label;
      let sub = '等待玩家';
      if (s.error) sub = '设备异常';
      else if (occupied) sub = `${active ? '活跃' : '待命'} · ${Number(s.packets) || 0} 包${s.attached ? ' · 虚拟手柄' : ''}`;
      return `<div class="gp-slot${occupied ? ' is-occupied' : ''}${active ? ' is-active' : ''}${mine ? ' is-mine' : ''}" title="${escHtml(s.error || label)}">
        <b>P${n}${mine ? ' <em>我</em>' : ''}</b>
        <span>${escHtml(shortLabel)}</span>
        <small>${escHtml(sub)}</small>
      </div>`;
    }).join('');
  }

  function loadTouchTune() {
    const read = (key, def) => {
      const v = parseFloat(localStorage.getItem(key));
      return Number.isFinite(v) ? v : def;
    };
    return {
      scale: clamp(read(STORAGE.touchScale, 1), 0.8, 1.1),
      opacity: clamp(read(STORAGE.touchOpacity, 1), 0.4, 1),
    };
  }
  function saveTouchTune() {
    try {
      localStorage.setItem(STORAGE.touchScale, String(state.touchTune.scale));
      localStorage.setItem(STORAGE.touchOpacity, String(state.touchTune.opacity));
    } catch (_) { /* ignore */ }
  }
  function applyTouchTune() {
    const s = document.documentElement.style;
    s.setProperty('--touch-scale', String(state.touchTune.scale));
    s.setProperty('--touch-opacity', String(state.touchTune.opacity));
  }
  function renderTouchTune() {
    const t = state.touchTune;
    if (els.hubTouchScale) { els.hubTouchScale.value = String(t.scale); els.hubTouchScaleVal.textContent = `${Math.round(t.scale * 100)}%`; }
    if (els.hubTouchOpacity) { els.hubTouchOpacity.value = String(t.opacity); els.hubTouchOpacityVal.textContent = `${Math.round(t.opacity * 100)}%`; }
  }

  function openGameEditor(id) {
    const g = (state.hub.games || []).find((x) => x.id === id);
    if (!g || !els.hubGameEditor) { toast('没有找到该游戏，请刷新列表'); return; }
    state.hub.editingId = id;
    const p = g.profile || {};
    if (els.hubGeTitle) els.hubGeTitle.textContent = g.name || '';
    if (els.hubGeName) els.hubGeName.value = g.name || '';
    if (els.hubGeArgs) els.hubGeArgs.value = g.args || '';
    if (els.hubGeCwd) els.hubGeCwd.value = g.working_dir || '';
    if (els.hubGeFps) els.hubGeFps.value = p.fps != null ? String(p.fps) : '';
    if (els.hubGeWidth) {
      const w = p.max_width != null ? String(p.max_width) : '';
      const has = Array.from(els.hubGeWidth.options).some((o) => o.value === w);
      if (w && !has) {
        const opt = document.createElement('option');
        opt.value = w; opt.textContent = `${w} px（当前自定义）`;
        els.hubGeWidth.appendChild(opt);
      }
      els.hubGeWidth.value = w;
    }
    if (els.hubGeQuality) els.hubGeQuality.value = p.quality != null ? String(p.quality) : '';
    if (els.hubGeAbr) els.hubGeAbr.value = p.auto_bitrate === true ? 'on' : p.auto_bitrate === false ? 'off' : '';
    if (els.hubGeAutocap) els.hubGeAutocap.checked = g.auto_capture !== false;
    if (els.hubGeAdmin) els.hubGeAdmin.checked = !!g.run_as_admin;
    if (els.hubGeCover) els.hubGeCover.value = '';
    els.hubGameEditor.hidden = false;
    renderHubGames();
    try { els.hubGameEditor.scrollIntoView({ block: 'nearest', behavior: 'smooth' }); } catch (_) { /* ignore */ }
  }

  function closeGameEditor() {
    state.hub.editingId = null;
    if (els.hubGameEditor) els.hubGameEditor.hidden = true;
    renderHubGames();
  }

  function openHub() {
    renderHub();
    renderGamepadTune();
    renderTouchTune();
    refreshHub().catch(() => {});
  }

  let hubRefreshSeq = 0;
  async function refreshHub() {
    const seq = ++hubRefreshSeq;
    const get = (p) => apiFetch(p).catch(() => null);
    const [clients, games, targets, rec, host, wol] = await Promise.all([
      get('/api/clients'), get('/api/games'), get('/api/targets'), get('/api/recording'), get('/api/host/startup'), get('/api/wol'),
    ]);
    // A newer refresh (e.g. after saving the editor or changing a cover) superseded this one.
    if (seq !== hubRefreshSeq) return;
    if (clients) {
      state.hub.clients = clients.clients || [];
      state.hub.history = clients.history || [];
      state.hub.summary = clients.summary || null;
    }
    if (games) state.hub.games = games.games || [];
    if (targets) state.hub.targets = targets;
    if (rec) { state.hub.recording = rec.recording || null; state.hub.recordings = rec.items || []; }
    if (host) state.hub.startup = host;
    if (wol) state.hub.wol = wol;
    renderHub();
  }

  // Lightweight poll (only /api/clients) while the Hub drawer is open: live RTT/FPS/input
  // channel state and the connection history stay current without enumerating windows.
  let hubClientsSeq = 0;
  async function refreshHubClients() {
    const seq = ++hubClientsSeq;
    try {
      const clients = await apiFetch('/api/clients');
      if (seq !== hubClientsSeq) return;
      state.hub.clients = clients.clients || [];
      state.hub.history = clients.history || [];
      state.hub.summary = clients.summary || null;
      renderHubClients();
    } catch (_) { /* keep last known state */ }
  }

  function renderHub() {
    renderHubRecordingStatus();
    renderHubRecordings();
    renderHubClients();
    renderHubGames();
    renderHubTargets();
    renderHubHost();
    renderHubWol();
  }

  function renderHubWol() {
    const info = state.hub.wol;
    if (els.hubWolAdapters) {
      const adapters = (info && info.adapters) || [];
      if (!adapters.length) {
        els.hubWolAdapters.innerHTML = '<div class="hub-note">未枚举到本机 IPv4 网卡，可手动填写广播地址（如 255.255.255.255）。</div>';
      } else {
        els.hubWolAdapters.innerHTML = adapters.map((a) => {
          const bcast = (a.broadcast && a.broadcast[0]) || '';
          const label = escHtml(a.description || a.name || '网卡');
          return `<button type="button" class="hub-wol-adapter" data-hub="wol-pick" data-broadcast="${escHtml(bcast)}" title="点击填入该网卡的子网广播地址">` +
            `<b>${label}</b>` +
            `<span class="hub-wol-mac">${escHtml(a.mac || '')}</span>` +
            `<span>${escHtml((a.ipv4 || []).join(', ') || '无 IPv4')}</span>` +
            `<span class="hub-wol-bcast">广播 ${escHtml(bcast || '—')}</span>` +
            `</button>`;
        }).join('');
      }
    }
    if (info && !state.hub.wolSeeded) {
      state.hub.wolSeeded = true;
      if (els.hubWolPort && info.default_port) els.hubWolPort.value = String(info.default_port);
      if (els.hubWolBroadcast && !els.hubWolBroadcast.value && info.default_broadcast) {
        els.hubWolBroadcast.value = info.default_broadcast;
      }
    }
    if (els.hubWolResult) els.hubWolResult.textContent = state.hub.wolResult || '';
    if (els.hubWolLast) {
      const last = info && info.last;
      els.hubWolLast.textContent = last
        ? `上次唤醒：${last.mac || ''} → ${last.broadcast || ''}:${last.port || 9} · ${last.packets_sent || 0} 包 × ${last.packet_bytes || 0} 字节${last.secure_on ? ' · SecureOn' : ''}${last.at_ms ? ' · ' + fmtClock(last.at_ms) : ''}`
        : '';
    }
  }

  function fmtClock(ms) {
    const n = Number(ms);
    if (!n) return '—';
    try { return new Date(n).toLocaleTimeString('zh-CN', { hour12: false }); }
    catch (_) { return new Date(n).toLocaleTimeString(); }
  }

  // Canonical server end-reason codes -> human readable Chinese label.
  function describeEndReason(reason) {
    switch (String(reason || '')) {
      case 'client_close': return '浏览器正常关闭';
      case 'client_disconnect': return '浏览器主动断开';
      case 'kicked': return '主机移出';
      case 'kick_all': return '主机断开全部';
      case 'host_shutdown':
      case 'server_shutdown': return '主机停止 / 重启';
      case 'connection_lost': return '连接突然丢失（无关闭帧）';
      case 'read_error': return '读取错误（网络重置 / 超时）';
      case 'write_error': return '发送失败（链路断开）';
      case 'write_timeout': return '发送阻塞超时（>10 秒）';
      case 'idle_timeout': return '心跳超时（半开连接）';
      case 'handshake_error': return '握手阶段发送失败';
      case 'handshake_timeout': return '握手阶段发送超时';
      case 'writer_event_closed': return '内部事件通道关闭';
      default: return reason ? String(reason) : '未知原因';
    }
  }

  function endReasonTone(reason) {
    const r = String(reason || '');
    if (r === 'client_close' || r === 'client_disconnect') return 'live';
    if (r === 'kicked' || r === 'kick_all' || r === 'host_shutdown' || r === 'server_shutdown') return 'warn';
    return 'bad';
  }

  function renderHubHost() {
    if (!els.hubHostState) return;
    const h = state.hub.startup;
    if (!h) { els.hubHostState.textContent = '正在读取主机托管状态…'; return; }
    els.hubHostState.textContent = `开机自启：${h.enabled ? '已开启' : '未开启'} · 串流时保持主机唤醒：${h.keep_awake ? '已生效' : '待连接'}`;
    if (els.hubStartupBtn) els.hubStartupBtn.textContent = h.enabled ? '关闭开机自启' : '开启开机自启';
  }

  function renderHubRecordingStatus() {
    if (!els.hubRecStatus) return;
    const r = state.hub.recording || {};
    if (r.recording) {
      els.hubRecStatus.textContent = r.preparing
        ? '准备录制：等待下一个关键帧…'
        : `● 录制中 ${fmtDuration(r.duration_ms)} · ${fmtBytes(r.bytes)} · ${r.frames || 0} 帧`;
      els.hubRecStatus.classList.add('rec-live');
    } else {
      const err = r.last_error ? ` · ${r.last_error}` : '';
      els.hubRecStatus.textContent = `待机 · 可回放最近 ${Math.max(0, Math.round((r.replay_ms || 0) / 1000))} 秒${err}`;
      els.hubRecStatus.classList.remove('rec-live');
    }
    if (els.hubRecStart) els.hubRecStart.disabled = !!r.recording;
    if (els.hubRecStop) els.hubRecStop.disabled = !r.recording;
  }

  function renderHubRecordings() {
    if (!els.hubRecList) return;
    const items = state.hub.recordings || [];
    if (!items.length) {
      els.hubRecList.innerHTML = '<p class="hub-empty">还没有录制或回放文件。点击「保存最近 30 秒」立即生成一段 fMP4 回放。</p>';
      return;
    }
    els.hubRecList.innerHTML = items.map((it) => {
      const when = it.modified_ms ? new Date(it.modified_ms).toLocaleString() : '';
      const href = withKey(`/api/recordings/${encodeURIComponent(it.name)}`);
      return `<div class="hub-row">
        <div class="hub-row-main"><b>${escHtml(it.name)}</b><span>${escHtml(when)} · ${fmtBytes(it.bytes)}</span></div>
        <div class="hub-row-actions">
          <a class="mini-btn" href="${href}" target="_blank" rel="noopener">播放</a>
          <a class="mini-btn" href="${href}" download="${escHtml(it.name)}">下载</a>
          <button class="mini-btn danger" type="button" data-hub="rec-delete" data-name="${escHtml(it.name)}">删除</button>
        </div>
      </div>`;
    }).join('');
  }

  function renderHubClients() {
    if (!els.hubClients) return;
    const list = state.hub.clients || [];
    if (els.hubClientCount) els.hubClientCount.textContent = `${list.length} 个浏览器在线`;
    if (els.hubClientSummary) {
      const s = state.hub.summary;
      if (!s) {
        els.hubClientSummary.textContent = '';
        els.hubClientSummary.className = 'hub-note hub-summary';
      } else {
        const recent = Number(s.recent_disconnects) || 0;
        const abnormal = Number(s.recent_abnormal) || 0;
        const reconn = Number(s.recent_reconnects) || 0;
        const total = Number(s.history_total) || 0;
        els.hubClientSummary.className = `hub-note hub-summary${abnormal >= 3 ? ' warn' : ''}`;
        els.hubClientSummary.textContent = `近 10 分钟断开 ${recent} 次（异常 ${abnormal} · 自动重连 ${reconn}）· 历史记录 ${total} 条`;
      }
    }
    if (!list.length) {
      els.hubClients.innerHTML = '<p class="hub-empty">当前没有已连接的浏览器。</p>';
    } else {
      els.hubClients.innerHTML = list.map((c) => {
        const ua = String(c.user_agent || '').replace(/\s+/g, ' ');
        const shortUa = ua.length > 72 ? `${ua.slice(0, 72)}…` : ua || '未知浏览器';
        const m = c.metrics || {};
        const tags = [];
        if (c.spectate) tags.push('<span class="hub-tag">观战</span>');
        if (Number(c.reconnect_count) > 0) tags.push(`<span class="hub-tag warn" title="近 10 分钟内同一浏览器标签页的连接次数">近 10 分钟重连 ${Number(c.reconnect_count)} 次</span>`);
        if (!c.spectate) {
          if (c.input_connected) tags.push('<span class="hub-tag live" title="独立低延迟输入 WebSocket 在线">输入通道正常</span>');
          else tags.push('<span class="hub-tag warn" title="专用输入通道断开，正在使用主连接发送输入">输入回退主通道</span>');
        }
        if (Number(c.idle_ms) > 9000) tags.push(`<span class="hub-tag bad">${Math.max(1, Math.round(Number(c.idle_ms) / 1000))} 秒无数据</span>`);
        const parts = [];
        if (m.rtt_ms != null) parts.push(`RTT ${Math.round(m.rtt_ms)} ms`);
        if (m.fps != null) parts.push(`${Math.round(m.fps)} fps`);
        if (m.bitrate_mbps != null) parts.push(formatMbps(Number(m.bitrate_mbps)));
        parts.push(`已发 ${fmtBytes(Number(c.bytes_sent) || 0)} / ${Number(c.frames_sent) || 0} 帧`);
        if (Number(c.input_packets) > 0) parts.push(`输入包 ${Number(c.input_packets)}`);
        if (Number(c.input_drops) > 0) parts.push(`输入中断 ${Number(c.input_drops)} 次`);
        const dur = Number(c.duration_ms) || Math.max(0, Date.now() - Number(c.connected_at_ms || 0));
        return `<div class="hub-row hub-client-row">
          <div class="hub-row-main">
            <b>${escHtml(c.ip)} ${tags.join(' ')}</b>
            <span title="${escHtml(ua)}">${escHtml(shortUa)}</span>
            <span class="hub-line">已连接 ${escHtml(fmtDuration(dur))} · ${escHtml(parts.join(' · '))}</span>
            <span class="hub-line">会话 #${Number(c.id) || 0} · 连接于 ${escHtml(fmtClock(c.connected_at_ms))}${m.mode ? ` · 解码 ${escHtml(String(m.mode))}` : ''}${m.queue != null ? ` · 队列 ${Number(m.queue)}` : ''}</span>
          </div>
          <div class="hub-row-actions"><button class="mini-btn danger" type="button" data-hub="client-kick" data-id="${c.id}">断开</button></div>
        </div>`;
      }).join('');
    }
    renderHubClientHistory();
  }

  function renderHubClientHistory() {
    if (!els.hubClientHistory) return;
    const items = (state.hub.history || []).slice(0, 25);
    if (!items.length) {
      els.hubClientHistory.innerHTML = '<p class="hub-empty">还没有断开记录。客户端连接 / 断开后会在这里留下原因、在线时长与客户端侧观察。</p>';
      return;
    }
    els.hubClientHistory.innerHTML = items.map((r) => {
      const tone = endReasonTone(r.end_reason);
      const tags = [];
      if (r.spectate) tags.push('<span class="hub-tag">观战</span>');
      if (Number(r.reconnect_count) > 0) tags.push(`<span class="hub-tag warn">10 分钟内重连 ${Number(r.reconnect_count)} 次</span>`);
      if (Number(r.input_drops) > 0) tags.push(`<span class="hub-tag bad" title="${escHtml(String(r.input_last_drop || ''))}">输入通道中断 ${Number(r.input_drops)} 次</span>`);
      const rep = r.client_report;
      let detailLine = '';
      if (rep) {
        const repBits = [];
        if (rep.code != null) repBits.push(`关闭码 ${rep.code}（${describeCloseCode(rep.code)}）`);
        if (rep.was_clean === false) repBits.push('非正常关闭');
        if (rep.last_rx_age_ms != null) repBits.push(`断开前 ${Math.round(Number(rep.last_rx_age_ms) / 1000)}s 无主机数据`);
        if (rep.hidden) repBits.push('页面在后台');
        if (rep.online === false) repBits.push('浏览器离线');
        if (rep.effective_type) repBits.push(`网络 ${rep.effective_type}`);
        if (rep.local) repBits.push('本地心跳触发重连');
        detailLine += `<span class="hub-line">客户端观察：${escHtml(repBits.join(' · '))}</span>`;
      }
      const m = r.metrics || {};
      const mBits = [];
      if (m.rtt_ms != null) mBits.push(`RTT ${Math.round(m.rtt_ms)} ms`);
      if (m.fps != null) mBits.push(`${Math.round(m.fps)} fps`);
      if (m.bitrate_mbps != null) mBits.push(formatMbps(Number(m.bitrate_mbps)));
      if (Number(r.frames_sent) > 0) mBits.push(`${Number(r.frames_sent)} 帧 / ${fmtBytes(Number(r.bytes_sent) || 0)}`);
      if (mBits.length) detailLine += `<span class="hub-line">断开时：${escHtml(mBits.join(' · '))}</span>`;
      if (Number(r.input_drops) > 0 && r.input_last_drop) detailLine += `<span class="hub-line">输入通道原因：${escHtml(String(r.input_last_drop).slice(0, 100))}</span>`;
      const ua = String(r.user_agent || '').replace(/\s+/g, ' ');
      const shortUa = ua.length > 84 ? `${ua.slice(0, 84)}…` : ua || '未知浏览器';
      const detail = r.end_detail ? ` · ${String(r.end_detail).slice(0, 110)}` : '';
      return `<div class="hub-row history-row">
        <div class="hub-row-main">
          <b>${escHtml(r.ip || '未知地址')} <span class="hub-tag ${tone}">${escHtml(describeEndReason(r.end_reason))}</span> ${tags.join(' ')}</b>
          <span title="${escHtml(ua)}">${escHtml(shortUa)} · ${escHtml(fmtClock(r.disconnected_at_ms))} 断开${escHtml(detail)}</span>
          <span class="hub-line">在线 ${escHtml(fmtDuration(Number(r.duration_ms) || 0))} · 连接于 ${escHtml(fmtClock(r.connected_at_ms))} · 会话 #${Number(r.id) || 0}</span>
          ${detailLine}
        </div>
      </div>`;
    }).join('');
  }

  function renderHubGames() {
    if (!els.hubGames) return;
    const games = state.hub.games || [];
    if (!games.length) {
      els.hubGames.innerHTML = '<p class="hub-empty">游戏库为空。在下方输入 Windows 主机上的 .exe / 快捷方式路径即可添加。</p>';
      return;
    }
    const running = state.running;
    const isPaused = !!(state.pause && state.pause.paused && running && state.pause.game_id === running.game_id);
    els.hubGames.innerHTML = games.map((g) => {
      const isRunning = !!(running && running.game_id === g.id);
      const paused = isRunning && isPaused;
      const bust = state.hub.coverBust && state.hub.coverBust[g.id] ? `?v=${state.hub.coverBust[g.id]}` : '';
      const cover = g.cover ? `<img class="hub-cover" src="${withKey(`/api/games/${encodeURIComponent(g.id)}/cover${bust}`)}" alt="">` : `<div class="hub-cover hub-cover-fallback">${escHtml((g.name || '?').slice(0, 1).toUpperCase())}</div>`;
      const parts = [];
      if (g.profile) {
        if (g.profile.fps != null) parts.push(`${g.profile.fps} FPS`);
        if (g.profile.max_width != null) parts.push(g.profile.max_width === 0 ? '原始分辨率' : `${g.profile.max_width}px`);
        if (g.profile.quality != null) parts.push(`画质 ${g.profile.quality}`);
        if (g.profile.auto_bitrate === false) parts.push('固定码率');
        else if (g.profile.auto_bitrate === true) parts.push('ABR');
      }
      const prof = parts.length ? `<span class="hub-tag">${escHtml(parts.join(' · '))}</span>` : '';
      const editing = state.hub.editingId === g.id;
      return `<div class="hub-game ${isRunning ? 'is-running' : ''} ${editing ? 'is-editing' : ''}">
        ${cover}
        <div class="hub-row-main">
          <b>${escHtml(g.name)} ${isRunning ? (paused ? '<span class="hub-tag warn">已暂停</span>' : '<span class="hub-tag live">运行中</span>') : ''} ${g.run_as_admin ? '<span class="hub-tag">管理员</span>' : ''} ${prof}</b>
          <span title="${escHtml(g.path)}">${escHtml(g.path)}</span>
        </div>
        <div class="hub-row-actions">
          ${isRunning
            ? `${paused ? '<button class="mini-btn primary" type="button" data-hub="game-resume">继续</button>' : ''}<button class="mini-btn danger" type="button" data-hub="game-stop">停止</button>`
            : `<button class="mini-btn primary" type="button" data-hub="game-launch" data-id="${escHtml(g.id)}">启动</button>`}
          <button class="mini-btn" type="button" data-hub="game-edit" data-id="${escHtml(g.id)}">${editing ? '编辑中' : '配置'}</button>
        </div>
      </div>`;
    }).join('');
  }

  function renderHubTargets() {
    if (!els.hubTargets) return;
    const data = state.hub.targets;
    if (!data) { els.hubTargets.innerHTML = '<p class="hub-empty">正在读取采集目标…</p>'; return; }
    const cur = state.target || data.current;
    const isCur = (kind, key, val) => !!(cur && cur.kind === kind && cur[key] === val);
    const monitors = (data.monitors || []).map((m) => {
      const active = isCur('monitor', 'device', m.device);
      return `<button type="button" class="hub-target ${active ? 'active' : ''}" data-hub="target-monitor" data-device="${escHtml(m.device)}">
        <b>${active ? '● ' : ''}${escHtml(m.label)}</b><span>显示器 · ${escHtml(m.device)}</span>
      </button>`;
    }).join('');
    const windows = (data.windows || []).slice(0, 60).map((w) => {
      const active = isCur('window', 'hwnd', w.hwnd);
      return `<button type="button" class="hub-target ${active ? 'active' : ''}" data-hub="target-window" data-hwnd="${w.hwnd}" data-pid="${w.pid}" data-title="${escHtml(w.title)}">
        <b>${active ? '● ' : ''}${escHtml(w.title)}</b><span>${escHtml(w.process_name || '窗口')} · ${w.width}×${w.height}</span>
      </button>`;
    }).join('');
    els.hubTargets.innerHTML = `<div class="hub-target-group"><h5>显示器</h5>${monitors || '<p class="hub-empty">未发现显示器</p>'}</div>
      <div class="hub-target-group"><h5>窗口（${(data.windows || []).length}）</h5>${windows || '<p class="hub-empty">没有可采集的窗口</p>'}</div>`;
  }

  async function hubAction(act, btn) {
    try {
      if (act === 'rec-start') { await apiPost('/api/recording/start'); toast('已开始录制，等待关键帧写入'); }
      else if (act === 'rec-stop') { const r = await apiPost('/api/recording/stop'); toast(r.recording && r.recording.last_saved ? `录制已保存：${r.recording.last_saved}` : '录制已停止'); }
      else if (act === 'rec-replay') { const r = await apiPost('/api/recording/replay'); toast(`已保存最近 30 秒回放：${r.name}`, 3200); }
      else if (act === 'rec-delete') { await apiFetch(`/api/recordings/${encodeURIComponent(btn.dataset.name)}`, { method: 'DELETE' }); toast('已删除录制文件'); }
      else if (act === 'rec-refresh' || act === 'targets-refresh' || act === 'hub-refresh') { await refreshHub(); return; }
      else if (act === 'client-kick') { await apiPost(`/api/clients/${encodeURIComponent(btn.dataset.id)}/disconnect`); toast('已断开该浏览器'); await refreshHubClients(); }
      else if (act === 'clients-kick-all') { await apiPost('/api/clients/disconnect'); toast('已断开全部浏览器连接', 2800); await refreshHubClients(); }
      else if (act === 'clients-history-clear') {
        await apiPost('/api/clients/history/clear');
        state.hub.history = [];
        toast('已清空客户端连接记录');
        await refreshHubClients();
      }
      else if (act === 'pair-rotate') {
        const r = await apiPost('/api/pairing/rotate');
        if (r.key) {
          state.key = r.key;
          try { localStorage.setItem(STORAGE.lastKey, r.key); } catch (_) { /* ignore */ }
          try { history.replaceState(null, '', `?key=${encodeURIComponent(r.key)}`); } catch (_) { /* ignore */ }
          if (els.hubPairResult) {
            els.hubPairResult.hidden = false;
            els.hubPairResult.innerHTML = `新配对码：<b>${escHtml(r.key)}</b><br>新链接：<code>${escHtml(r.url || '')}</code>`;
          }
          toast('已生成新的配对码与连接链接', 3000);
        }
      }
      else if (act === 'startup-toggle') {
        const next = !(state.hub.startup && state.hub.startup.enabled);
        const r = await apiPost('/api/host/startup', { enabled: next });
        state.hub.startup = Object.assign({ keep_awake: false }, state.hub.startup, { enabled: !!r.enabled });
        toast(r.enabled ? '已开启开机自启（当前用户登录后自动运行）' : '已关闭开机自启');
      }
      else if (act === 'monitor-off') { await apiPost('/api/host/monitor-off'); toast('已发送关闭显示器指令；移动鼠标或按任意键可唤醒', 3200); }
      else if (act === 'wol-refresh') { await refreshHub(); toast('已刷新本机网卡与广播地址'); }
      else if (act === 'wol-pick') {
        const bcast = btn.dataset.broadcast || '';
        if (bcast && els.hubWolBroadcast) {
          els.hubWolBroadcast.value = bcast;
          toast(`已填入子网广播地址 ${bcast}`, 2000);
        } else {
          toast('该网卡没有可用的 IPv4 广播地址', 2200);
        }
      }
      else if (act === 'wol-send') {
        const mac = String((els.hubWolMac && els.hubWolMac.value) || '').trim();
        if (!mac) {
          toast('请填写目标电脑的 MAC 地址（例如 AA:BB:CC:DD:EE:FF）', 2800);
          if (els.hubWolMac) els.hubWolMac.focus();
          return;
        }
        const broadcast = String((els.hubWolBroadcast && els.hubWolBroadcast.value) || '').trim() || '255.255.255.255';
        const portRaw = String((els.hubWolPort && els.hubWolPort.value) || '').trim();
        const payload = {
          mac,
          broadcast,
          port: portRaw === '' ? 9 : Number(portRaw),
          password: String((els.hubWolPassword && els.hubWolPassword.value) || '').trim(),
        };
        try {
          const r = await apiPost('/api/wol', payload);
          state.hub.wolResult = `已向 ${r.mac} 发送 ${r.packets_sent} 个魔术包（${r.broadcast}:${r.port}，${r.packet_bytes} 字节/包${r.secure_on ? '，含 SecureOn 密码' : ''}）`;
          if (els.hubWolResult) els.hubWolResult.textContent = state.hub.wolResult;
          toast('网络唤醒魔术包已发送', 2600);
          refreshHub().catch(() => {});
        } catch (e) {
          state.hub.wolResult = `发送失败：${e.message || '未知错误'}`;
          if (els.hubWolResult) els.hubWolResult.textContent = state.hub.wolResult;
          toast(state.hub.wolResult, 3600);
        }
      }
      else if (act === 'target-monitor') {
        await apiPost('/api/target', { kind: 'monitor', device: btn.dataset.device });
        toast('已切换采集目标到显示器');
      }
      else if (act === 'target-window') {
        await apiPost('/api/target', { kind: 'window', hwnd: Number(btn.dataset.hwnd), pid: Number(btn.dataset.pid), title: btn.dataset.title || '' });
        toast('已切换采集目标到窗口');
      }
      else if (act === 'game-launch') {
        await apiPost(`/api/games/${encodeURIComponent(btn.dataset.id)}/launch`);
        toast('已向 Windows 主机发送启动指令', 2800);
        setTimeout(() => { refreshHub().catch(() => {}); }, 900);
        return;
      }
      else if (act === 'game-stop') { await apiPost('/api/games/current/stop'); toast('已请求停止正在运行的游戏'); setTimeout(() => { refreshHub().catch(() => {}); }, 900); }
      else if (act === 'game-resume') { await apiPost('/api/games/current/resume'); toast('游戏已继续运行'); setTimeout(() => { refreshHub().catch(() => {}); }, 500); }
      else if (act === 'game-admin') {
        const g = (state.hub.games || []).find((x) => x.id === btn.dataset.id);
        if (!g) return;
        await apiFetch(`/api/games/${encodeURIComponent(g.id)}`, {
          method: 'PATCH', headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ run_as_admin: !g.run_as_admin }),
        });
        toast(!g.run_as_admin ? '已设为以管理员身份启动（每次启动会弹出 UAC）' : '已取消管理员启动');
      }
      else if (act === 'game-edit') { openGameEditor(btn.dataset.id); return; }
      else if (act === 'game-edit-cancel') { closeGameEditor(); return; }
      else if (act === 'game-cover-pick') {
        if (!state.hub.editingId) return;
        if (els.hubGeCover) els.hubGeCover.click();
        return;
      }
      else if (act === 'game-cover-clear') {
        const id = state.hub.editingId;
        if (!id) { toast('请先点击游戏卡片上的「配置」'); return; }
        await apiFetch(`/api/games/${encodeURIComponent(id)}/cover`, { method: 'DELETE' });
        hubRefreshSeq++;
        const g = (state.hub.games || []).find((x) => x.id === id);
        if (g) g.cover = null;
        renderHubGames();
        toast('已恢复默认封面');
      }
      else if (act === 'game-save') {
        const id = state.hub.editingId;
        if (!id) { toast('请先点击游戏卡片上的「配置」'); return; }
        const numOrNull = (el, min, max) => {
          const raw = el ? String(el.value || '').trim() : '';
          if (raw === '') return null;
          const n = Number(raw);
          return Number.isFinite(n) ? clampInt(n, min, max) : null;
        };
        const fps = numOrNull(els.hubGeFps, 15, 120);
        const quality = numOrNull(els.hubGeQuality, 40, 95);
        const widthRaw = els.hubGeWidth ? String(els.hubGeWidth.value || '') : '';
        const maxWidth = widthRaw === '' ? null : Number(widthRaw);
        const abrRaw = els.hubGeAbr ? String(els.hubGeAbr.value || '') : '';
        const autoBitrate = abrRaw === 'on' ? true : abrRaw === 'off' ? false : null;
        const hasProfile = fps != null || maxWidth != null || quality != null || autoBitrate != null;
        const payload = {
          name: (els.hubGeName && els.hubGeName.value || '').trim(),
          args: els.hubGeArgs ? els.hubGeArgs.value || '' : '',
          working_dir: (els.hubGeCwd && els.hubGeCwd.value || '').trim(),
          auto_capture: els.hubGeAutocap ? !!els.hubGeAutocap.checked : true,
          run_as_admin: els.hubGeAdmin ? !!els.hubGeAdmin.checked : false,
          profile: hasProfile ? { fps, max_width: maxWidth, quality, auto_bitrate: autoBitrate } : null,
        };
        const res = await apiFetch(`/api/games/${encodeURIComponent(id)}`, {
          method: 'PATCH', headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify(payload),
        });
        const savedName = res && res.game ? res.game.name : payload.name;
        if (res && res.game) {
          const i = (state.hub.games || []).findIndex((x) => x.id === id);
          if (i >= 0) state.hub.games[i] = res.game;
        }
        toast(`已保存「${savedName}」的设置`, 2800);
        state.hub.editingId = null;
        if (els.hubGameEditor) els.hubGameEditor.hidden = true;
        renderHubGames();
      }
      else if (act === 'game-add') {
        const path = (els.hubGamePath && els.hubGamePath.value || '').trim();
        const name = (els.hubGameName && els.hubGameName.value || '').trim();
        if (!path) { toast('请填写 Windows 主机上的游戏路径，例如 D:\\Games\\Game\\game.exe'); return; }
        const r = await apiPost('/api/games', { path, name: name || undefined });
        toast(r.added ? `已添加游戏：${r.game.name}` : `游戏已在库中：${r.game.name}`);
        if (els.hubGamePath) els.hubGamePath.value = '';
        if (els.hubGameName) els.hubGameName.value = '';
      }
      else if (act === 'text-send' || act === 'clip-write') {
        const text = (els.hubText && els.hubText.value) || '';
        if (!text) { toast('请先输入要发送的文字'); return; }
        if (act === 'text-send') { await apiPost('/api/text', { text }); toast('已把文字输入到主机当前焦点窗口'); }
        else { await apiPost('/api/clipboard', { text }); toast('已写入主机 Windows 剪贴板'); }
      }
      else if (act === 'clip-read') {
        const r = await apiFetch('/api/clipboard');
        if (els.hubText) els.hubText.value = r.text || '';
        toast('已读取主机剪贴板');
      }
      else if (act === 'text-clear') { if (els.hubText) els.hubText.value = ''; return; }
    } catch (e) {
      toast(e.message || '操作失败', 3200);
      return;
    }
    if (act.startsWith('rec-') || act.startsWith('target-') || act.startsWith('game-') || act.startsWith('client') || act.startsWith('startup')) {
      refreshHub().catch(() => {});
    }
  }

  function bindHubEvents() {
    if (!els.panelHub) return;
    els.panelHub.addEventListener('click', (ev) => {
      const btn = ev.target && ev.target.closest ? ev.target.closest('[data-hub]') : null;
      if (!btn) return;
      ev.preventDefault();
      hubAction(btn.dataset.hub, btn);
    });
    const tuneInput = (el, apply) => {
      if (!el) return;
      el.addEventListener('input', () => { apply(el); saveGamepadTune(); renderGamepadTune(); });
      el.addEventListener('change', () => { apply(el); saveGamepadTune(); renderGamepadTune(); });
    };
    tuneInput(els.hubGpDz, (el) => { state.gamepadTune.deadzone = clamp(parseFloat(el.value) || 0, 0, 0.45); });
    tuneInput(els.hubGpSens, (el) => { state.gamepadTune.sensitivity = clamp(parseFloat(el.value) || 1, 0.4, 2.5); });
    tuneInput(els.hubGpInv, (el) => { state.gamepadTune.invertY = !!el.checked; });
    tuneInput(els.hubGpRumble, (el) => { state.gamepadTune.rumble = !!el.checked; });
    if (els.hubGpSlot) {
      els.hubGpSlot.addEventListener('change', () => setGamepadSlotPref(els.hubGpSlot.value));
    }

    if (els.hubGeCover) {
      els.hubGeCover.addEventListener('change', async () => {
        const file = els.hubGeCover.files && els.hubGeCover.files[0];
        els.hubGeCover.value = '';
        const id = state.hub.editingId;
        if (!file || !id) return;
        if (file.size > 10 * 1024 * 1024) { toast('图片过大（上限 10 MB）', 3200); return; }
        try {
          await apiFetch(`/api/games/${encodeURIComponent(id)}/cover`, {
            method: 'POST',
            headers: { 'Content-Type': file.type || 'application/octet-stream' },
            body: file,
          });
          state.hub.coverBust[id] = Date.now();
          hubRefreshSeq++;
          toast('封面已更新（已裁切为 960×600）', 2800);
          await refreshHub();
        } catch (e) {
          toast(e.message || '上传封面失败', 3400);
        }
      });
    }
    const onTouchTune = () => {
      state.touchTune.scale = clamp(parseFloat(els.hubTouchScale && els.hubTouchScale.value) || 1, 0.8, 1.1);
      state.touchTune.opacity = clamp(parseFloat(els.hubTouchOpacity && els.hubTouchOpacity.value) || 1, 0.4, 1);
      applyTouchTune();
      saveTouchTune();
      renderTouchTune();
    };
    [els.hubTouchScale, els.hubTouchOpacity].forEach((el) => {
      if (!el) return;
      el.addEventListener('input', onTouchTune);
      el.addEventListener('change', onTouchTune);
    });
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
    els.setFps.value = String(clampInt(s.fps, 15, 120));
    els.setQuality.value = String(clampInt(s.quality, 40, 95));
    if (els.setAutoBitrate) els.setAutoBitrate.checked = s.auto_bitrate !== false;
    if (els.setEncoder) els.setEncoder.value = sanitizeEncoder(s.encoder);
    if (els.valEncoder) els.valEncoder.textContent = ({ auto: '自动', nvenc: 'NVENC', amf: 'AMF', mft: 'MFT' })[sanitizeEncoder(s.encoder)];
    updateSettingsLabels();
  }

  function readSettingsForm() {
    return {
      fps: clampInt(els.setFps.value, 15, 120),
      max_width: sanitizeWidth(els.setWidth.value),
      quality: clampInt(els.setQuality.value, 40, 95),
      auto_bitrate: els.setAutoBitrate ? !!els.setAutoBitrate.checked : true,
      encoder: els.setEncoder ? sanitizeEncoder(els.setEncoder.value) : 'auto',
    };
  }

  function configPayload() {
    const s = state.settings;
    return { type: 'config', fps: s.fps, max_width: s.max_width, quality: s.quality, auto_bitrate: s.auto_bitrate !== false, encoder: sanitizeEncoder(s.encoder) };
  }

  function scheduleConfigSend() {
    state.settings = readSettingsForm();
    saveSettings();
    updateSettingsLabels();
    if (els.valEncoder) els.valEncoder.textContent = ({ auto: '自动', nvenc: 'NVENC', amf: 'AMF', mft: 'MFT' })[state.settings.encoder];
    clearTimeout(configSendTimer);
    configSendTimer = setTimeout(() => {
      configSendTimer = 0;
      sendJson(configPayload());
    }, 180);
    updateStatsUi();
  }

  function applyPreset(name) {
    const p = PRESETS[name];
    if (!p) return;
    const keepEncoder = state.settings.encoder || 'auto';
    state.settings = { fps: p.fps, max_width: p.max_width, quality: p.quality, auto_bitrate: true, encoder: keepEncoder };
    saveSettings();
    setSettingsForm(state.settings);
    clearTimeout(configSendTimer);
    configSendTimer = 0;
    sendJson(configPayload());
    updateStatsUi();
  }

  function stopMixerPolling() {
    if (state.mixer.timer) {
      clearInterval(state.mixer.timer);
      state.mixer.timer = 0;
    }
  }

  function openMixer() {
    if (!els.mixerSources) return;
    refreshMixer();
    stopMixerPolling();
    state.mixer.timer = setInterval(() => {
      if (state.panels.mixer && !document.hidden) refreshMixer();
    }, 1000);
  }

  async function refreshMixer() {
    if (!state.connected) return;
    try {
      const data = await apiFetch('/api/audio');
      state.mixer.data = data;
      renderMixer(data);
    } catch (_) { /* keep the last snapshot */ }
  }

  function makeMixerRow(src) {
    const row = document.createElement('div');
    row.className = 'mixer-row';
    row.dataset.pid = String(src.pid);
    const head = document.createElement('div');
    head.className = 'mixer-row-head';
    const name = document.createElement('b');
    const meta = document.createElement('span');
    meta.className = 'mixer-meta';
    const stateEl = document.createElement('span');
    stateEl.className = 'mixer-state';
    head.append(name, meta, stateEl);
    const ctl = document.createElement('div');
    ctl.className = 'mixer-row-ctl';
    const muteBtn = document.createElement('button');
    muteBtn.type = 'button';
    muteBtn.className = 'mixer-mute';
    muteBtn.dataset.mixerMute = String(src.pid);
    const range = document.createElement('input');
    range.type = 'range';
    range.className = 'volume-slider mixer-range';
    range.min = '0';
    range.max = '200';
    range.step = '5';
    range.dataset.mixerGain = String(src.pid);
    const val = document.createElement('span');
    val.className = 'volume-val mixer-gain-val';
    const meter = document.createElement('span');
    meter.className = 'mixer-meter';
    const bar = document.createElement('i');
    meter.append(bar);
    ctl.append(muteBtn, range, val, meter);
    row.append(head, ctl);
    return row;
  }

  function updateMixerRow(row, src) {
    const name = row.querySelector('.mixer-row-head b');
    const meta = row.querySelector('.mixer-meta');
    const stateEl = row.querySelector('.mixer-state');
    const muteBtn = row.querySelector('.mixer-mute');
    const range = row.querySelector('.mixer-range');
    const val = row.querySelector('.mixer-gain-val');
    const bar = row.querySelector('.mixer-meter i');
    const gainPct = Math.round((Number(src.gain != null ? src.gain : 1)) * 100);
    if (name) name.textContent = src.name || `PID ${src.pid}`;
    if (meta) meta.textContent = `PID ${src.pid}`;
    if (stateEl) stateEl.textContent = src.alive ? (src.packets ? '采集中' : '已连接') : '重连中';
    if (muteBtn) {
      muteBtn.textContent = src.muted ? '取消静音' : '静音';
      muteBtn.classList.toggle('active', !!src.muted);
      muteBtn.setAttribute('aria-pressed', src.muted ? 'true' : 'false');
    }
    if (range) {
      range.disabled = false;
      range.setAttribute('aria-label', `${src.name || '进程'} 分轨音量`);
      if (document.activeElement !== range) range.value = String(clampInt(gainPct, 0, 200));
    }
    if (val) val.textContent = `${document.activeElement === range ? clampInt(range.value, 0, 200) : gainPct}%`;
    if (bar) bar.style.width = `${Math.min(100, Math.max(0, Math.round((Number(src.peak) || 0) * 100)))}%`;
  }

  function renderMixer(data) {
    if (!els.mixerSources || !els.mixerHostInfo) return;
    const d = data || {};
    const ep = d.host_endpoint || {};
    els.mixerHostInfo.textContent = '';
    const line1 = document.createElement('div');
    line1.className = 'mixer-info-line';
    if (!d.available) line1.textContent = '主机暂未提供音频流（未检测到音频输出设备）。';
    else if (d.mode === 'process') line1.textContent = `模式：进程级音频分轨 · ${d.sample_rate || 48000} Hz 立体声（先采集再静音，Windows 静音也能听）`;
    else line1.textContent = `模式：默认输出设备回环 · ${d.sample_rate || 48000} Hz（旧版 Windows 回退，可能受主机静音影响）`;
    const line2 = document.createElement('div');
    line2.className = 'mixer-info-line ' + ((ep.muted || Number(ep.volume) === 0) ? 'warn' : 'ok');
    if (ep.muted || Number(ep.volume) === 0) line2.textContent = 'Windows 默认输出当前已静音 / 音量为 0：不影响进程分轨，浏览器仍可独立收听。';
    else line2.textContent = `Windows 默认输出音量 ${Math.round((Number(ep.volume != null ? ep.volume : 1)) * 100)}%：与浏览器音量互不影响。`;
    els.mixerHostInfo.append(line1, line2);

    const sources = Array.isArray(d.sources) ? d.sources : [];
    const sig = sources.map((s) => `${s.pid}:${s.name}`).join('|');
    const editing = els.mixerSources.contains(document.activeElement);
    if (sig !== state.mixer.lastSig && !editing) {
      els.mixerSources.textContent = '';
      for (const src of sources) els.mixerSources.append(makeMixerRow(src));
      state.mixer.lastSig = sig;
    }
    const rows = new Map();
    for (const row of els.mixerSources.querySelectorAll('.mixer-row')) rows.set(Number(row.dataset.pid), row);
    for (const src of sources) {
      let row = rows.get(Number(src.pid));
      if (!row) {
        row = makeMixerRow(src);
        els.mixerSources.append(row);
      }
      updateMixerRow(row, src);
    }
    for (const [pid, row] of rows) {
      if (!sources.some((s) => Number(s.pid) === pid)) row.remove();
    }
    let empty = els.mixerSources.querySelector('.mixer-empty');
    if (!sources.length && !editing) {
      if (!empty) {
        empty = document.createElement('p');
        empty.className = 'mixer-empty';
        empty.textContent = '暂无正在输出音频的程序。启动游戏、播放音乐或视频后，这里会自动出现对应的分轨。';
        els.mixerSources.append(empty);
      }
    } else if (empty) {
      empty.remove();
    }
  }

  async function sendMixerControl(body) {
    try {
      const data = await apiPost('/api/audio', body);
      state.mixer.data = data;
      renderMixer(data);
    } catch (e) {
      toast((e && e.message) || '调整声道失败', 2000);
      refreshMixer();
    }
  }

  function bindMixerEvents() {
    if (els.btnMixer) els.btnMixer.addEventListener('click', () => togglePanel('mixer'));
    if (els.btnMixerRefresh) els.btnMixerRefresh.addEventListener('click', () => { refreshMixer(); });
    if (els.btnMixerReset) els.btnMixerReset.addEventListener('click', () => { sendMixerControl({ reset: true }); });
    if (!els.mixerSources) return;
    els.mixerSources.addEventListener('input', (ev) => {
      const inp = ev.target && ev.target.closest ? ev.target.closest('input[data-mixer-gain]') : null;
      if (!inp) return;
      const pid = Number(inp.dataset.mixerGain);
      const gain = clampInt(inp.value, 0, 200) / 100;
      const val = inp.parentElement ? inp.parentElement.querySelector('.mixer-gain-val') : null;
      if (val) val.textContent = `${Math.round(gain * 100)}%`;
      clearTimeout(state.mixer.sending[pid]);
      state.mixer.sending[pid] = setTimeout(() => {
        delete state.mixer.sending[pid];
        sendMixerControl({ pid, gain });
      }, 160);
    });
    els.mixerSources.addEventListener('change', (ev) => {
      const inp = ev.target && ev.target.closest ? ev.target.closest('input[data-mixer-gain]') : null;
      if (!inp) return;
      const pid = Number(inp.dataset.mixerGain);
      if (state.mixer.sending[pid]) {
        clearTimeout(state.mixer.sending[pid]);
        delete state.mixer.sending[pid];
      }
      sendMixerControl({ pid, gain: clampInt(inp.value, 0, 200) / 100 });
    });
    els.mixerSources.addEventListener('click', (ev) => {
      const btn = ev.target && ev.target.closest ? ev.target.closest('[data-mixer-mute]') : null;
      if (!btn) return;
      const pid = Number(btn.dataset.mixerMute);
      const src = ((state.mixer.data && state.mixer.data.sources) || []).find((s) => Number(s.pid) === pid);
      if (!src) return;
      sendMixerControl({ pid, muted: !src.muted });
    });
  }

  function panelsOpen() {
    return !!(state.panels.settings || state.panels.help || state.panels.hub || state.panels.mixer);
  }

  function syncPanelButtons() {
    if (els.btnSettings) els.btnSettings.classList.toggle('active', state.panels.settings);
    if (els.btnHelp) els.btnHelp.classList.toggle('active', state.panels.help);
    if (els.btnHub) els.btnHub.classList.toggle('active', state.panels.hub);
    if (els.btnMixer) els.btnMixer.classList.toggle('active', state.panels.mixer);
    // Touch controls must not stay tappable under / beside an open bottom sheet.
    document.body.classList.toggle('panel-open', panelsOpen());
  }

  function togglePanel(name) {
    if (state.screen !== 'stream') return;
    const next = !state.panels[name];
    if (state.touchUi) closeMobileDock();
    closePanels(true);
    if (next) {
      state.panels[name] = true;
      els.panelSettings.hidden = name !== 'settings';
      els.panelHelp.hidden = name !== 'help';
      if (els.panelHub) els.panelHub.hidden = name !== 'hub';
      if (els.panelMixer) els.panelMixer.hidden = name !== 'mixer';
      if (name === 'hub') openHub();
      if (name === 'mixer') openMixer();
    }
    syncPanelButtons();
    if (!next) {
      if (state.input.enabled && !state.touchUi && state.mouseMode === 'desktop' && !state.reconnecting) {
        try { els.canvas.focus({ preventScroll: true }); } catch (_) { /* ignore */ }
      }
    }
  }

  function closePanels(keepFocusControl = false) {
    const had = panelsOpen();
    state.panels.settings = false;
    state.panels.help = false;
    state.panels.hub = false;
    state.panels.mixer = false;
    stopMixerPolling();
    if (els.panelSettings) els.panelSettings.hidden = true;
    if (els.panelHelp) els.panelHelp.hidden = true;
    if (els.panelHub) els.panelHub.hidden = true;
    if (els.panelMixer) els.panelMixer.hidden = true;
    if (els.btnSettings) syncPanelButtons();
    if (had && !keepFocusControl && !state.touchUi && state.screen === 'stream' && state.input.enabled && state.mouseMode === 'desktop' && !state.reconnecting) {
      try { els.canvas.focus({ preventScroll: true }); } catch (_) { /* ignore */ }
    }
  }

  function updateStatsUi() {
    if (!els.statLatency) return;
    const hostProcMs = (Number(state.capture.readback_ms) || 0) + (Number(state.capture.encode_ms) || 0);
    const e2eLatency = state.mediaLatencyMs != null ? state.mediaLatencyMs + hostProcMs : null;
    if (e2eLatency != null) {
      els.statLatency.textContent = `${Math.max(0, Math.round(e2eLatency))} ms`;
      els.statLatency.title = `端到端串流延迟：采集回读+编码约 ${hostProcMs.toFixed(1)} ms，网络+浏览器解码显示约 ${state.mediaLatencyMs.toFixed(1)} ms`;
    } else {
      els.statLatency.textContent = state.latencyMs != null ? `${Math.max(0, Math.round(state.latencyMs))} ms` : '—';
      els.statLatency.title = '局域网往返延迟（RTT）';
    }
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
      const adaptiveScale = Number(c.adaptive_scale);
      const congestionEvents = Number(c.congestion_events) || 0;
      const kbps = Number(c.bitrate_kbps) || 0;
      const conv = c.convert === 'gpu-zero-copy'
        ? ` · GPU 零拷贝 ${String(c.encoder_backend || '').toUpperCase()}`
        : c.convert === 'gpu' ? ' · GPU 缩放/NV12' : (c.encoder_backend ? ` · ${String(c.encoder_backend).toUpperCase()}` : '');
      const dec = state.streamReady && media && media.mode === 'webcodecs' ? ' · WebCodecs 直解' : '';
      const adaptiveNote = Number.isFinite(adaptiveScale) && adaptiveScale > 0 && adaptiveScale < 0.995
        ? ` · 自适应拥塞降码率 ${Math.round(adaptiveScale * 100)}%`
        : '';
      els.setNote.textContent = `H.264 低延迟串流${dec} · 主机编码约 ${enc.toFixed(1)} ms${conv}${kbps ? ` · 码率目标 ${kbps} kbps${adaptiveNote}` : ''} · 输出 ${c.width}×${c.height}（源 ${c.source_width}×${c.source_height}）`;
      if (streaming) {
        els.statBitrate.title = `视频码率${kbps ? ` · 主机目标 ${kbps} kbps` : ''}${adaptiveNote ? ` · 拥塞自适应 ${Math.round(adaptiveScale * 100)}%（累计 ${congestionEvents} 次）` : ''}`;
      }
    } else {
      const w = state.config.max_width === 0 ? '原始分辨率' : `${state.config.max_width} px`;
      els.setNote.textContent = `调整会立即应用到正在运行的串流。主机当前 ${w} · ${state.config.fps} FPS · 画质 ${state.config.quality}。`;
    }
  }

  function refreshPadUi() {
    if (!els.gamepadChip) return;
    const backend = (state.gamepadInfo && state.gamepadInfo.backend) || 'off';
    const pad = state.pad;
    const physicalConnected = [];
    for (const [key, p] of Object.entries(state.pads || {})) {
      if (Number(key) !== VIRTUAL_PAD_INDEX && p && p.connected) physicalConnected.push({ idx: Number(key), pad: p });
    }
    physicalConnected.sort((a, b) => a.idx - b.idx);
    const connected = !!pad.connected || physicalConnected.length > 0;
    const virtualActive = state.touchUi && state.touchMode === 'gamepad' && state.input.enabled;
    const backendLabel = backend === 'vigem' ? 'Xbox 虚拟手柄' : '键鼠映射';
    els.gamepadChip.classList.toggle('connected', (connected || virtualActive) && backend !== 'off');
    const primaryInfo = physicalConnected[0];
    const physicalSlot = primaryInfo ? slotForPad(primaryInfo.idx) : 0;
    const virtualSlot = slotForPad(VIRTUAL_PAD_INDEX);
    let text;
    if (backend === 'off') text = '手柄输入已关闭';
    else if (virtualActive) text = `触控手柄${virtualSlot ? ` · P${virtualSlot}` : ''} · ${backendLabel}`;
    else if (connected) {
      const primarySlot = physicalSlot || (pad.connected ? slotForPad(0) : 0);
      const extra = physicalConnected.length > 1 ? ` · ${physicalConnected.length} 个手柄` : '';
      text = `手柄 · ${primarySlot ? `P${primarySlot} · ` : '分配槽位… · '}${backendLabel}${extra}`;
    } else text = backend === 'vigem' ? '等待手柄 · ViGEm 就绪' : '未检测到手柄 · 键鼠映射';
    els.gamepadChip.title = virtualActive
      ? `屏幕虚拟手柄${virtualSlot ? `（P${virtualSlot}）` : ''}：双摇杆、十字键、ABXY、LB / RB、LT / RT、BACK / START`
      : (connected ? `浏览器已识别手柄：${pad.id}${physicalSlot ? ` · 槽位 P${physicalSlot}` : ''}` : '连接 USB / 蓝牙手柄后按任意键，或使用手机触控手柄');
    els.gamepadLabel.textContent = text;

    els.helpPadStatus.classList.toggle('connected', connected || virtualActive);
    if (virtualActive && !physicalConnected.length) {
      els.helpPadTitle.textContent = '触控手柄已启用';
      els.helpPadSub.textContent = `屏幕虚拟手柄${virtualSlot ? ` · P${virtualSlot}` : ''}：双摇杆、十字键、ABXY、LB/RB、LT/RT、BACK/START`;
    } else if (physicalConnected.length) {
      els.helpPadTitle.textContent = physicalConnected.length > 1 ? `已检测到 ${physicalConnected.length} 个手柄` : '已检测到手柄';
      els.helpPadSub.textContent = physicalConnected.map(({ idx, pad: p }) => {
        const slot = slotForPad(idx);
        const id = p.id || '标准手柄';
        const short = id.length > 44 ? `${id.slice(0, 44)}…` : id;
        return `${slot ? `P${slot}` : '分配中'} · ${short}`;
      }).join(' ｜ ');
    } else if (virtualActive) {
      els.helpPadTitle.textContent = '触控手柄已启用';
      els.helpPadSub.textContent = `屏幕虚拟手柄${virtualSlot ? ` · P${virtualSlot}` : ''}：双摇杆、十字键、ABXY、LB/RB、LT/RT、BACK/START`;
    } else {
      els.helpPadTitle.textContent = '未检测到手柄';
      els.helpPadSub.textContent = '通过 USB 或蓝牙连接手柄，然后按任意键；最多支持 4 个手柄槽位（P1–P4）';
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
    const paused = !!(state.running && state.pause && state.pause.paused && state.pause.game_id === state.running.game_id);
    if (state.running) {
      els.runningChip.hidden = false;
      els.runningChip.classList.toggle('paused', paused);
      els.runningName.textContent = `${paused ? '已暂停' : '正在运行'}：${state.running.name}`;
    } else {
      els.runningChip.hidden = true;
      els.runningChip.classList.remove('paused');
      els.runningName.textContent = '';
    }
  }

  function syncSpectateUi() {
    document.body.classList.toggle('is-spectating', !!state.spectate);
    if (els.spectateBadge) els.spectateBadge.hidden = !state.spectate;
    if (els.btnControl) els.btnControl.hidden = !!state.spectate;
  }

  function updateControlUi() {
    const touch = state.touchUi;
    if (els.btnControl) els.btnControl.hidden = !!state.spectate;
    const lockedMode = state.mouseMode === 'locked';
    els.modeButtons.forEach((b) => b.classList.toggle('active', b.dataset.mode === state.mouseMode));
    syncTouchModeUi();
    document.body.classList.toggle('pointer-locked', !!state.input.pointerLocked);
    document.body.classList.toggle('control-active', !!state.input.enabled);
    if (els.mobileControls) els.mobileControls.setAttribute('aria-hidden', (touch && state.input.enabled) ? 'false' : 'true');

    if (touch) {
      const padMode = state.touchMode === 'gamepad';
      els.overlayMode.textContent = padMode ? '触控手柄（虚拟 Xbox 手柄）' : '触控板（触控鼠标 + 软键盘）';
      els.controlTitle.textContent = state.input.enabled ? '触控控制已启用' : '点击画面开始触控游玩';
      els.controlSub.innerHTML = padMode
        ? '左侧摇杆移动、右侧摇杆视角，ABXY、十字键与 LB / RB / LT / RT 操作。右上角菜单可切换「触控板」或调整画质。'
        : '单指滑动移动鼠标，轻点左键，双指轻点右键，双指滑动滚轮；点右侧「键盘」呼出手机输入法向主机打字。';
      els.overlayPlay.querySelector('span').textContent = '开始游戏';
      els.overlayMini.textContent = '仅启用触控';
      if (els.controlIconUse) els.controlIconUse.setAttribute('href', padMode ? '#i-gamepad' : '#i-touch');
      if (state.input.enabled) {
        els.btnControl.classList.add('on');
        els.btnControl.classList.remove('accent');
        els.controlLabel.textContent = '停止触控';
      } else {
        els.btnControl.classList.remove('on');
        els.btnControl.classList.add('accent');
        els.controlLabel.textContent = '开始触控';
      }
      return;
    }

    if (els.controlIconUse) els.controlIconUse.setAttribute('href', '#i-mouse');
    els.overlayMode.textContent = lockedMode ? '鼠标锁定（相对位移）' : '桌面鼠标（直接点击）';
    els.controlTitle.textContent = lockedMode ? '点击画面开始控制' : '点击画面启用桌面控制';
    els.controlSub.innerHTML = lockedMode
      ? '鼠标将被锁定用于游戏，按 <kbd>Esc</kbd> 可随时释放。键盘、鼠标与手柄输入会直接发送到 Windows 主机。'
      : '鼠标指针会直接点击 Windows 桌面；键盘输入将发送到主机。适合启动器、2D 游戏与网页操作。';
    els.overlayPlay.querySelector('span').textContent = lockedMode ? '全屏开玩' : '全屏并启用';
    els.overlayMini.textContent = '仅启用控制';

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
    if (state.mediaError) {
      showStageStatus('error', '无法解码 H.264 串流', state.mediaError);
      els.controlOverlay.hidden = true;
      return;
    }
    const st = c.state || 'idle';
    let showControl = false;
    if (st === 'running') {
      if (!state.streamReady) {
        showStageStatus('loading', '正在接收主机画面…', '首帧即将到达 · 正在建立 H.264 低延迟串流');
      } else {
        els.stageStatus.hidden = true;
        showControl = !state.spectate && !state.input.enabled && state.connected && !state.reconnecting;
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
    syncAudioUi();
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
    if (els.btnMobileMenu) els.btnMobileMenu.addEventListener('click', toggleMobileDock);
    els.touchModeButtons.forEach((b) => b.addEventListener('click', () => setTouchMode(b.dataset.touchMode)));
    els.btnControl.addEventListener('click', toggleControl);
    if (els.btnAudio) els.btnAudio.addEventListener('click', toggleAudioMute);
    if (els.audioVolume) {
      const onVolumeInput = () => setAudioVolume(els.audioVolume.value, true);
      els.audioVolume.addEventListener('input', onVolumeInput);
      els.audioVolume.addEventListener('change', onVolumeInput);
    }
    els.overlayPlay.addEventListener('click', () => activateControl(true));
    els.overlayMini.addEventListener('click', () => activateControl(false));
    els.modeButtons.forEach((b) => b.addEventListener('click', () => setMouseMode(b.dataset.mode)));
    els.btnSettings.addEventListener('click', () => togglePanel('settings'));
    els.btnHelp.addEventListener('click', () => togglePanel('help'));
    if (els.btnHub) els.btnHub.addEventListener('click', () => togglePanel('hub'));
    bindMixerEvents();
    els.closePanelButtons.forEach((b) => b.addEventListener('click', () => closePanels()));
    bindHubEvents();

    // Mobile touch controls: virtual gamepad
    els.vgButtons.forEach((b) => {
      b.addEventListener('pointerdown', onVirtualButtonDown);
      b.addEventListener('pointerup', onVirtualButtonUp);
      b.addEventListener('pointercancel', onVirtualButtonUp);
      b.addEventListener('lostpointercapture', onVirtualButtonUp);
      b.addEventListener('contextmenu', (ev) => ev.preventDefault());
    });
    bindVirtualStick(els.vgStickLeft, 0);
    bindVirtualStick(els.vgStickRight, 2);

    // Mobile touch controls: trackpad + toolbar
    if (els.tpSurface) {
      els.tpSurface.addEventListener('pointerdown', onTpPointerDown);
      els.tpSurface.addEventListener('pointermove', onTpPointerMove);
      els.tpSurface.addEventListener('pointerup', onTpPointerUp);
      els.tpSurface.addEventListener('pointercancel', onTpPointerCancel);
      els.tpSurface.addEventListener('lostpointercapture', onTpPointerCancel);
      els.tpSurface.addEventListener('contextmenu', (ev) => ev.preventDefault());
    }
    bindTouchMouseHold(els.tpBtnLeft, 0);
    bindTouchMouseHold(els.tpBtnRight, 2);
    if (els.tpBtnKeyboard) els.tpBtnKeyboard.addEventListener('click', toggleMobileKeyboard);
    if (els.tpBtnEsc) {
      els.tpBtnEsc.addEventListener('pointerdown', (ev) => {
        if (!touchTrackpadActive()) return;
        ev.preventDefault();
        ev.stopPropagation();
        sendKeyTap('Escape', false);
      });
      els.tpBtnEsc.addEventListener('contextmenu', (ev) => ev.preventDefault());
    }

    // Mobile soft keyboard bridge
    if (els.mobileKeyInput) {
      els.mobileKeyInput.addEventListener('input', onMobileKeyInput);
      els.mobileKeyInput.addEventListener('compositionstart', () => { touchRuntime.composing = true; });
      els.mobileKeyInput.addEventListener('compositionend', () => {
        touchRuntime.composing = false;
        onMobileKeyInput();
      });
      els.mobileKeyInput.addEventListener('keydown', (ev) => {
        if (ev.key === 'Backspace' && !els.mobileKeyInput.value) {
          ev.preventDefault();
          sendKeyTap('Backspace', false);
        }
      });
      els.mobileKeyInput.addEventListener('blur', () => {
        touchRuntime.mobileKeysLast = '';
        els.mobileKeyInput.value = '';
        if (els.tpBtnKeyboard) els.tpBtnKeyboard.classList.remove('is-on');
      });
    }

    // Panels: clicking outside closes them
    document.addEventListener('mousedown', (ev) => {
      if (!panelsOpen()) return;
      const t = ev.target;
      if (t && t.closest && t.closest('#panel-settings, #panel-help, #panel-hub, #panel-mixer, #btn-settings, #btn-help, #btn-hub, #btn-mixer')) return;
      closePanels();
    }, true);
    // Mobile menu sheet: any press outside the sheet or its toggle closes it
    document.addEventListener('pointerdown', (ev) => {
      if (!state.mobileDockOpen) return;
      const t = ev.target;
      if (t && t.closest && t.closest('#dock-wrap, #btn-mobile-menu, #panel-settings, #panel-help, #panel-hub, #panel-mixer')) return;
      closeMobileDock();
    }, true);

    // Settings controls
    [els.setWidth, els.setFps, els.setQuality].forEach((el) => {
      el.addEventListener('input', scheduleConfigSend);
      el.addEventListener('change', scheduleConfigSend);
    });
    els.presetButtons.forEach((b) => b.addEventListener('click', () => applyPreset(b.dataset.preset)));
    if (els.setAutoBitrate) els.setAutoBitrate.addEventListener('change', scheduleConfigSend);
    if (els.setEncoder) els.setEncoder.addEventListener('change', scheduleConfigSend);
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
    if (HAS_RAW_POINTER) window.addEventListener('pointerrawupdate', onRawPointerMove, { capture: true, passive: true });
    window.addEventListener('mousemove', onDocumentMouseMove);
    window.addEventListener('resize', layoutStream);
    window.addEventListener('orientationchange', () => {
      setTimeout(layoutStream, 120);
      setTimeout(layoutStream, 460);
    });
    if (window.visualViewport) window.visualViewport.addEventListener('resize', layoutStream);
    document.addEventListener('gesturestart', (ev) => {
      if (state.screen === 'stream') ev.preventDefault();
    }, { passive: false });
    if (els.video) {
      els.video.addEventListener('loadedmetadata', () => { syncVideoGeometry(media); chaseLiveEdge(); });
      els.video.addEventListener('resize', () => syncVideoGeometry(media));
      els.video.addEventListener('timeupdate', chaseLiveEdge);
      els.video.addEventListener('error', () => {
        if (!media) return;
        const err = els.video.error;
        scheduleMediaResync(media, `video error ${err ? `${err.code}:${err.message || ''}` : ''}`);
      });
    }

    // Browsers require a user gesture before an AudioContext may start; resume on any
    // pointer press (capture phase so it fires even when overlays are clicked).
    window.addEventListener('pointerdown', () => { if (state.screen === 'stream') resumeAudio(); }, { capture: true, passive: true });
    window.addEventListener('keydown', () => { if (state.screen === 'stream') resumeAudio(); }, { capture: true, passive: true });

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
        if (state.connected) sendReleaseAll();
      }
    });
    document.addEventListener('visibilitychange', () => {
      if (document.hidden && state.screen === 'stream') {
        releaseInputLocal();
        if (state.connected) sendReleaseAll();
      } else if (!document.hidden && state.screen === 'stream' && state.connected) {
        requestWakeLock();
        // Timers are throttled in background tabs; immediately check whether the stream
        // or input socket went silent while we were hidden.
        checkStreamLiveness();
      }
      if (!document.hidden && state.reconnecting) scheduleReconnect(50);
    });
    window.addEventListener('pagehide', () => {
      if (state.connected) sendReleaseAll();
    });

    // Gamepad events (polling runs on both rAF and a 4 ms timer while streaming)
    window.addEventListener('gamepadconnected', (ev) => {
      const id = ev.gamepad && ev.gamepad.id ? ev.gamepad.id : '标准手柄';
      toast(`检测到手柄：${id}`, 2800);
      refreshPadUi();
    });
    window.addEventListener('gamepaddisconnected', (ev) => {
      const idx = ev.gamepad && Number.isInteger(ev.gamepad.index) ? ev.gamepad.index : null;
      if (idx != null) disconnectPhysicalPad(idx);
      else refreshPadUi();
      toast('手柄已断开');
    });
  }

  // ------------------------------------------------------------
  // Main loops & init
  // ------------------------------------------------------------
  let wakeLock = null;
  async function requestWakeLock() {
    if (!('wakeLock' in navigator) || wakeLock || document.hidden) return;
    if (state.screen !== 'stream' || !state.connected) return;
    try {
      wakeLock = await navigator.wakeLock.request('screen');
      wakeLock.addEventListener('release', () => { wakeLock = null; });
    } catch (_) { wakeLock = null; }
  }
  function releaseWakeLock() {
    if (!wakeLock) return;
    try { wakeLock.release(); } catch (_) { /* ignore */ }
    wakeLock = null;
  }
  function registerPwa() {
    if (!('serviceWorker' in navigator) || !window.isSecureContext) return;
    // Only the HTTPS / localhost shell is cacheable; LAN HTTP still works normally without an SW.
    window.addEventListener('load', () => {
      navigator.serviceWorker.register('/sw.js').catch(() => {});
    });
  }

  function frameLoop(now) {
    requestAnimationFrame(frameLoop);
    if (state.screen !== 'stream') return;
    flushMouse();
    pollGamepad(now);
  }

  function init() {
    cacheEls();
    registerPwa();
    updateConnectHost();
    bindVideoFrameStats();

    state.touchUi = detectTouchUi();
    document.body.classList.toggle('is-touch', state.touchUi);
    const savedTouchMode = localStorage.getItem(STORAGE.touchMode);
    state.touchMode = savedTouchMode === 'trackpad' ? 'trackpad' : 'gamepad';
    syncTouchModeUi();

    const savedMode = localStorage.getItem(STORAGE.mouseMode);
    state.mouseMode = savedMode === 'desktop' ? 'desktop' : 'locked';
    state.audio.muted = localStorage.getItem(STORAGE.audioMuted) === '1';
    const storedVolume = localStorage.getItem(STORAGE.audioVolume);
    state.audio.volume = storedVolume == null ? 100 : clampInt(storedVolume, 0, 100);
    state.sensitivity = loadSensitivity();
    els.setSens.value = String(state.sensitivity);
    els.valSens.textContent = `${state.sensitivity.toFixed(2)}×`;

    state.settings = loadSettings();
    setSettingsForm(state.settings);
    state.gamepadTune = loadGamepadTune();
    renderGamepadTune();
    state.gamepadSlotPref = loadGamepadSlotPref();
    renderGamepadSlots();
    state.touchTune = loadTouchTune();
    applyTouchTune();
    renderTouchTune();

    const earlyParams = new URLSearchParams(location.search);
    state.spectate = earlyParams.get('spectate') === '1' || earlyParams.get('spectate') === 'true';
    syncSpectateUi();

    bindEvents();
    els.screenStream.hidden = true;
    els.screenConnect.hidden = false;
    document.body.classList.remove('has-frame', 'pointer-locked', 'control-active', 'is-fullscreen', 'mobile-dock-open');
    refreshUi();

    const params = new URLSearchParams(location.search);
    state.spectate = params.get('spectate') === '1' || params.get('spectate') === 'true';
    syncSpectateUi();
    const urlKey = normalizeCode(params.get('key') || '');
    const lastKey = normalizeCode(localStorage.getItem(STORAGE.lastKey) || '');
    if (urlKey) {
      els.codeInput.value = urlKey;
      connectToHost(urlKey);
    } else {
      if (lastKey) els.codeInput.value = lastKey;
      // Do not pop the soft keyboard automatically on phones: keep the pairing form visible.
      if (!state.touchUi) setTimeout(() => { try { els.codeInput.focus(); } catch (_) { /* ignore */ } }, 120);
    }

    requestAnimationFrame(frameLoop);
    // Fast controller polling independent of the display refresh rate: changed snapshots
    // leave as soon as they are observed instead of waiting for the next animation frame.
    setInterval(() => {
      if (state.screen === 'stream' && state.connected && !state.reconnecting && !document.hidden) pollGamepad(nowMs());
    }, GAMEPAD_POLL_MS);
    statsTimer = setInterval(tickStats, 350);
    pingTimer = setInterval(() => { if (state.connected && ws && ws.readyState === WebSocket.OPEN) sendPing(); }, 2000);
    setInterval(() => checkStreamLiveness(nowMs()), 1000);
    // Keep Hub connection status / history fresh while the Hub drawer is open.
    setInterval(() => {
      if (state.screen === 'stream' && state.panels.hub && !document.hidden) refreshHubClients();
    }, 1500);
    window.__lumaMetrics = () => {
      const hostProcMs = (Number(state.capture.readback_ms) || 0) + (Number(state.capture.encode_ms) || 0);
      return {
        mode: media ? media.mode : (webCodecsDisabled ? 'mse' : 'none'),
        streamReady: state.streamReady,
        fps: perf.fpsDisplay,
        mbps: perf.mbpsDisplay,
        mediaLatencyMs: state.mediaLatencyMs,
        e2eLatencyMs: state.mediaLatencyMs != null ? state.mediaLatencyMs + hostProcMs : null,
        rttMs: state.latencyMs,
        clockOffsetMs: state.clockOffsetMs,
        decoderQueue: media && media.decoder ? media.decoder.decodeQueueSize : null,
        hungGop: media && media.mode === 'webcodecs' ? !!media.awaitingKey : false,
        encodeMs: Number(state.capture.encode_ms) || 0,
        readbackMs: Number(state.capture.readback_ms) || 0,
        targetKbps: Number(state.capture.bitrate_kbps) || 0,
        adaptiveScale: Number(state.capture.adaptive_scale) || 1,
        congestionEvents: Number(state.capture.congestion_events) || 0,
        autoBitrate: state.settings.auto_bitrate !== false,
        spectate: !!state.spectate,
        gamepadTune: Object.assign({}, state.gamepadTune),
        gamepadSlotPref: state.gamepadSlotPref,
        gamepadSlots: state.gamepadSlots || [],
        gamepadClaims: Object.fromEntries(Object.entries(state.gamepadClaims || {}).map(([k, c]) => [k, {
          slot: c && c.slot ? c.slot : null,
          pending: !!(c && c.pending),
          requested: c && c.requested != null ? c.requested : null,
          label: (c && c.label) || '',
          error: (c && c.error) || '',
        }])),
        touchTune: Object.assign({}, state.touchTune),
        rumble: { packets: rumbleRuntime.packets, active: !!rumbleRuntime.active, left: rumbleRuntime.lastLeft, right: rumbleRuntime.lastRight, slot: rumbleRuntime.slot || 0 },
        recording: state.hub.recording || null,
        resyncs: perf.resyncCount || 0,
        connection: {
          clientId: state.clientId,
          lastServerMessageAgeMs: state.lastServerMessageAt ? Math.round(nowMs() - state.lastServerMessageAt) : null,
          inputLastSeenAgeMs: inputLastSeenAt ? Math.round(nowMs() - inputLastSeenAt) : null,
          pendingReports: state.pendingReports.length,
          lastClose: state.lastCloseInfo,
        },
        input: {
          queueMs: Math.round((Number(state.input.queueMs) || 0) * 100) / 100,
          lastMs: Math.round((Number(state.input.lastQueueMs) || 0) * 100) / 100,
          packets: state.input.mousePackets || 0,
          transport: state.input.transport,
          binaryPackets: state.input.binaryPackets || 0,
          binaryRecords: state.input.binaryRecords || 0,
          jsonPackets: state.input.jsonPackets || 0,
          gamepadPackets: state.input.gamepadPackets || 0,
          rawPointerEvents: state.input.rawPointerEvents || 0,
          touchRelative: !!state.input.touchRelative,
        },
        touch: {
          ui: !!state.touchUi,
          mode: state.touchMode,
          dockOpen: !!state.mobileDockOpen,
          virtualPadPackets: state.input.virtualPadPackets || 0,
          trackpadMoves: state.input.touchMoves || 0,
          trackpadClicks: state.input.touchClicks || 0,
          softKeys: state.input.touchKeys || 0,
          axes: state.virtualPad.axes.slice(),
          buttons: state.virtualPad.buttons.slice(),
        },
        frames: perf.totalFrames,
        audio: {
          available: state.audio.available,
          muted: state.audio.muted,
          volume: clampInt(state.audio.volume, 0, 100),
          engine: state.audio.engine || 'none',
          gain: state.audio.gain ? state.audio.gain.gain.value : 0,
          contextState: state.audio.ctx ? state.audio.ctx.state : 'none',
          sampleRate: state.audio.sampleRate || 0,
          packets: state.audio.packets,
          frames: state.audio.frames,
          bytes: state.audio.bytes,
          bufferMs: state.audio.bufferMs,
          targetMs: state.audio.targetMs,
          started: state.audio.started,
          underruns: state.audio.underruns,
          droppedFrames: state.audio.droppedFrames,
          playedFrames: state.audio.playedFrames,
          initFailed: state.audio.initFailed,
          codec: state.audio.codec,
          opusAvailable: !!state.audio.opusAvailable,
          opusRequested: !!state.audio.opusRequested,
          opusChunks: state.audio.opusChunks,
          opusBytes: state.audio.opusBytes,
          opusDecodedFrames: state.audio.opusDecodedFrames,
          opusErrors: state.audio.opusErrors,
          opusFallback: state.audio.opusFallback || '',
          opusDecoderQueue: state.audio.opusDecoder ? state.audio.opusDecoder.decodeQueueSize : null,
          opusDecoderKind: state.audio.opusDecoder ? state.audio.opusDecoder.kind : '',
        },
      };
    };
  }

  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', init);
  } else {
    init();
  }
})();