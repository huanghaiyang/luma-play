#!/usr/bin/env node
// Stability / disconnect-diagnostics E2E for a running LumaPlay host.
// Covers the failure modes behind "clients frequently lose connection":
//   1. half-open TCP connection (Mac sleep / Wi-Fi drop) with no WebSocket Pong and no
//      app-level input: the host must detect it via its heartbeat and record `idle_timeout`
//      instead of keeping a dead "online" client for hours;
//   2. rapid reconnect churn: every session finalizes, no online entry leaks, reconnect_count
//      reflects the burst;
//   3. connection history is persisted to <data-dir>/connection_history.json;
//   4. host stays healthy for new clients after abnormal disconnects.
//
// Usage:
//   node scripts/e2e-stability.mjs --url http://127.0.0.1:18768 --key CODE \
//        [--data-dir target/tmp/e2e-stability-data] [--idle-timeout 28]

import crypto from 'node:crypto';
import fs from 'node:fs';
import net from 'node:net';
import path from 'node:path';
import process from 'node:process';

function parseArgs(argv) {
  const out = { 'idle-timeout': '28' };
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
  console.error('usage: node scripts/e2e-stability.mjs --url http://127.0.0.1:18768 --key CODE [--data-dir dir]');
  process.exit(2);
}
const baseUrl = new URL(base);
const wsBase = base.replace(/^http/, 'ws');
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const results = [];
function check(name, ok, detail = '') {
  results.push({ name, ok: !!ok });
  console.log(`${ok ? 'PASS' : 'FAIL'}  ${name}${detail ? '  — ' + detail : ''}`);
}
async function api(route, method = 'GET') {
  const res = await fetch(base + route, { method, headers: { 'x-luma-key': key } });
  let json = null;
  try { json = await res.json(); } catch (_) { /* ignore */ }
  return { status: res.status, json };
}
async function clients() {
  return (await api('/api/clients')).json || {};
}
async function waitUntil(fn, timeoutMs, label) {
  const start = Date.now();
  let last;
  while (Date.now() - start < timeoutMs) {
    try { last = await fn(); if (last) return last; } catch (e) { last = e.message; }
    await sleep(200);
  }
  throw new Error(`timeout waiting for ${label} (last=${JSON.stringify(last)})`);
}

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

async function openMain(tab) {
  const ws = new WebSocket(`${wsBase}/api/ws?key=${encodeURIComponent(key)}&tab=${encodeURIComponent(tab)}`);
  ws.binaryType = 'arraybuffer';
  let hello = null;
  ws.onmessage = (ev) => {
    if (typeof ev.data === 'string') {
      try { const m = JSON.parse(ev.data); if (m.type === 'hello') hello = m; } catch (_) { /* ignore */ }
    }
  };
  await waitUntil(() => hello, 4000, `hello ${tab}`);
  return { ws, hello };
}

async function main() {
  const baseline = await clients();
  check('host /api/clients reachable with summary', baseline.ok === true && Array.isArray(baseline.clients) && !!baseline.summary, JSON.stringify(baseline.summary || null));

  // ---- 1. half-open connection with no Pong -> idle_timeout ----
  {
    const tab = `stability-idle-${Date.now()}`;
    const sock = await rawWsHold(baseUrl.hostname, Number(baseUrl.port || '80'), `/api/ws?key=${encodeURIComponent(key)}&tab=${tab}`);
    // Drain bytes so the server's writer never blocks: this isolates the reader's
    // heartbeat timeout (not a write timeout).
    sock.on('data', () => {});
    const row = await waitUntil(async () => {
      const c = await clients();
      return (c.clients || []).find((x) => x.tab_id === tab) || null;
    }, 3000, 'half-open client registered');
    check('half-open client registers normally', typeof row.id === 'number' && row.reconnect_count >= 0);
    // It never answers protocol Ping frames and sends no app data.
    const waitMs = Math.max(26, Number(args['idle-timeout']) || 28) * 1000;
    console.log(`… holding a silent half-open socket for ${Math.round(waitMs / 1000)} s (waiting for idle_timeout)`);
    const rec = await waitUntil(async () => {
      const c = await clients();
      return (c.history || []).find((r) => r.id === row.id) || null;
    }, waitMs + 8000, 'idle_timeout history record').catch(() => null);
    const live = (await clients()).clients || [];
    check('silent half-open connection is reaped by server heartbeat as idle_timeout', !!rec && rec.end_reason === 'idle_timeout' && !live.some((x) => x.id === row.id), JSON.stringify(rec ? { id: rec.id, reason: rec.end_reason, detail: rec.end_detail, dur: rec.duration_ms } : null));
    try { sock.destroy(); } catch (_) { /* ignore */ }
  }

  // ---- 2. rapid reconnect churn ----
  {
    const tab = `stability-churn-${Date.now()}`;
    const ids = [];
    for (let i = 0; i < 15; i++) {
      const c = await openMain(tab);
      ids.push(c.hello.client_id);
      c.ws.close(1000, 'stability churn');
    }
    const done = await waitUntil(async () => {
      const c = await clients();
      const hist = c.history || [];
      return ids.every((id) => hist.some((r) => r.id === id)) ? c : null;
    }, 8000, '15 churn sessions finalized').catch(() => null);
    const leaked = (done?.clients || []).filter((x) => ids.includes(x.id));
    const recs = (done?.history || []).filter((r) => ids.includes(r.id));
    const maxReconnect = Math.max(0, ...recs.map((r) => Number(r.reconnect_count) || 0));
    check('15 rapid reconnect cycles finalize with no leaked online client', !!done && leaked.length === 0 && recs.length === 15 && maxReconnect >= 3, `hist=${recs.length} maxReconnect=${maxReconnect} leaked=${leaked.length}`);
    check('churned sessions all classified as normal client_close', recs.length > 0 && recs.every((r) => r.end_reason === 'client_close' && r.ws_close_code === 1000), JSON.stringify(recs.slice(0, 3).map((r) => ({ id: r.id, reason: r.end_reason, rc: r.reconnect_count }))));
  }

  // ---- 3. history persistence on disk ----
  if (args['data-dir']) {
    const file = path.join(path.resolve(args['data-dir']), 'connection_history.json');
    await sleep(300);
    let parsed = null;
    try { parsed = JSON.parse(fs.readFileSync(file, 'utf8')); } catch (_) { /* ignore */ }
    const latest = await clients();
    const apiCount = (latest.history || []).length;
    const hasIdle = Array.isArray(parsed) && parsed.some((r) => r.end_reason === 'idle_timeout');
    check('connection history persisted to data-dir/connection_history.json', fs.existsSync(file) && Array.isArray(parsed) && parsed.length > 0 && hasIdle, `records=${Array.isArray(parsed) ? parsed.length : -1} apiHistory=${apiCount} hasIdleTimeout=${hasIdle}`);
  }

  // ---- 4. host remains healthy for a fresh normal client ----
  {
    const c = await openMain(`stability-after-${Date.now()}`);
    await sleep(600);
    const live = (await clients()).clients || [];
    const row = live.find((x) => x.id === c.hello.client_id);
    check('new client connects and streams normally after abnormal disconnects', !!row && row.frames_sent > 0 && row.bytes_sent > 0, JSON.stringify(row ? { id: row.id, frames: row.frames_sent, bytes: row.bytes_sent } : null));
    c.ws.close(1000, 'done');
  }
}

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