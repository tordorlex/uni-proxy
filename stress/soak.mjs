#!/usr/bin/env node
// Local stability / soak test harness for universal-proxy.
//
// What it does:
//   1. Starts a local upstream that implements plain HTTP, uploads, downloads,
//      SSE and a real WebSocket echo endpoint.
//   2. Starts `upx serve` against a generated config in a temporary directory.
//   3. Drives mixed concurrent traffic against the proxy (keep-alive HTTP,
//      connection churn, HTTP/2 h2c, SSE, WebSocket) and periodically reloads
//      the config through the management socket.
//   4. Samples the proxy's RSS / fd count, management gauges and upstream
//      active stream counters.
//   5. Stops the load, checks that active connections drain, shuts the proxy
//      down with SIGTERM and writes a report (report.md / summary.json /
//      samples.csv / upx.log / config.toml).
//
// Requirements: Node.js >= 22 (global WebSocket) and, on macOS, python3 for
// reading another process's RSS/fd count. Linux reads /proc directly.

import http from 'node:http';
import https from 'node:https';
import http2 from 'node:http2';
import net from 'node:net';
import crypto from 'node:crypto';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { spawn, spawnSync } from 'node:child_process';
import { performance } from 'node:perf_hooks';
import { Readable } from 'node:stream';
import { pipeline } from 'node:stream/promises';
import { setTimeout as sleep } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';

const SCRIPT_DIR = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(SCRIPT_DIR, '..');

const DEFAULTS = {
  duration: 180,
  concurrency: 50,
  churn: 4,
  h2: 8,
  sse: 6,
  ws: 6,
  sampleInterval: 5,
  reloadEvery: 30,
  downloadBytes: 262144,
  okBytes: 2,
  uploadMinBytes: 1024,
  uploadMaxBytes: 8192,
  sseHoldMs: 10000,
  sseFirstEventTimeoutMs: 5000,
  wsHoldMs: 5000,
  wsMessageIntervalMs: 200,
  wsEchoTimeoutMs: 5000,
  requestTimeoutMs: 15000,
  connectTimeoutMs: 5000,
  drainTimeoutMs: 15000,
  latencyWarnMs: 1000,
  maxIdlePerHost: 0,
  workers: 2,
  keepRuntime: false,
  smallOnly: false,
  upstreamTls: false,
  binary: process.env.UPX_BIN || path.join(REPO_ROOT, 'target', 'release', 'upx'),
  resultsDir: null,
};

const NUMERIC_OPTIONS = {
  duration: ['duration', 1],
  concurrency: ['concurrency', 0],
  churn: ['churn', 0],
  h2: ['h2', 0],
  sse: ['sse', 0],
  ws: ['ws', 0],
  'sample-interval': ['sampleInterval', 1],
  'reload-every': ['reloadEvery', 0],
  'download-bytes': ['downloadBytes', 1],
  'ok-bytes': ['okBytes', 1],
  'upload-min-bytes': ['uploadMinBytes', 0],
  'upload-max-bytes': ['uploadMaxBytes', 1],
  'sse-hold-ms': ['sseHoldMs', 100],
  'sse-first-event-ms': ['sseFirstEventTimeoutMs', 100],
  'ws-hold-ms': ['wsHoldMs', 100],
  'ws-message-interval-ms': ['wsMessageIntervalMs', 0],
  'ws-echo-timeout-ms': ['wsEchoTimeoutMs', 100],
  'request-timeout-ms': ['requestTimeoutMs', 100],
  'connect-timeout-ms': ['connectTimeoutMs', 100],
  'drain-timeout-ms': ['drainTimeoutMs', 100],
  'latency-warn-ms': ['latencyWarnMs', 1],
  'max-idle-per-host': ['maxIdlePerHost', 0],
  workers: ['workers', 1],
};

const HELP = `用法: node stress/soak.mjs [选项]

常用选项:
  --duration <秒>             压测持续时间 (默认 180)
  --concurrency <N>           保持长连接的 HTTP worker 数 (默认 50)
  --churn <N>                 每次请求新建 TCP 连接的 HTTP worker 数 (默认 4)
  --h2 <N>                    HTTP/2 h2c 连接数 (默认 8)
  --sse <N>                   SSE 长连接 worker 数 (默认 6)
  --ws <N>                    WebSocket 长连接 worker 数 (默认 6)
  --sample-interval <秒>      采样间隔 (默认 5)
  --reload-every <秒>         负载期间通过管理 Socket 热重载配置的间隔，0 关闭 (默认 30)
  --download-bytes <字节>     下载测试的响应大小 (默认 262144)
  --ok-bytes <字节>           小响应测试的响应大小，用于容量测试 (默认 2)
  --sse-hold-ms <毫秒>        每个 SSE 连接保持多久后重连 (默认 10000)
  --ws-hold-ms <毫秒>         每个 WebSocket 连接保持多久后重连 (默认 5000)
  --small-only                让所有 HTTP keep-alive worker 只请求小响应，便于测纯 CPU 吞吐
  --upstream-tls              上游使用自签名 HTTPS/WSS（关闭上游证书校验），用于测 TLS 成本
  --binary <路径>             被测 upx 可执行文件 (默认 target/release/upx，可用 UPX_BIN 覆盖)
  --results-dir <目录>        报告输出目录 (默认 stress/results/soak-<时间戳>)
  --keep-runtime              结束后保留临时运行目录 (默认删除)
  --max-idle-per-host <N>     上游连接池每主机空闲连接数，0 = 自动 (默认 0)
  --workers <N>               网关 Tokio worker 数 (默认 2)
  --help                      显示本帮助

退出码: 0 = PASS, 1 = FAIL, 2 = 执行出错。
`;

class Reservoir {
  constructor(capacity = 20000) {
    this.capacity = capacity;
    this.values = [];
    this.seen = 0;
  }

  push(value) {
    this.seen += 1;
    if (this.values.length < this.capacity) {
      this.values.push(value);
      return;
    }
    const index = Math.floor(Math.random() * this.seen);
    if (index < this.capacity) {
      this.values[index] = value;
    }
  }

  percentile(p) {
    if (this.values.length === 0) return null;
    const sorted = [...this.values].sort((a, b) => a - b);
    const index = Math.min(sorted.length - 1, Math.max(0, Math.ceil((p / 100) * sorted.length) - 1));
    return sorted[index];
  }
}

function parseCli(argv) {
  const options = { ...DEFAULTS };
  const valueFlags = new Set(['binary', 'results-dir']);

  const takeValue = (key, index, inline) => {
    if (inline !== undefined) return inline;
    const next = argv[index + 1];
    if (next === undefined || next.startsWith('--')) {
      throw new Error(`选项 --${key} 需要一个值`);
    }
    return next;
  };

  for (let i = 0; i < argv.length; i += 1) {
    const raw = argv[i];
    if (raw === '--help' || raw === '-h') {
      process.stdout.write(HELP);
      process.exit(0);
    }
    if (!raw.startsWith('--')) {
      throw new Error(`无法识别的参数: ${raw}`);
    }
    const eq = raw.indexOf('=');
    const key = eq >= 0 ? raw.slice(2, eq) : raw.slice(2);
    const inline = eq >= 0 ? raw.slice(eq + 1) : undefined;

    if (key === 'keep-runtime') {
      if (inline !== undefined) throw new Error('--keep-runtime 不接受值');
      options.keepRuntime = true;
      continue;
    }
    if (key === 'small-only') {
      if (inline !== undefined) throw new Error('--small-only 不接受值');
      options.smallOnly = true;
      continue;
    }
    if (key === 'upstream-tls') {
      if (inline !== undefined) throw new Error('--upstream-tls 不接受值');
      options.upstreamTls = true;
      continue;
    }
    if (valueFlags.has(key)) {
      const value = takeValue(key, i, inline);
      if (inline === undefined) i += 1;
      if (key === 'binary') options.binary = path.resolve(value);
      if (key === 'results-dir') options.resultsDir = path.resolve(value);
      continue;
    }
    if (Object.prototype.hasOwnProperty.call(NUMERIC_OPTIONS, key)) {
      const [prop, min] = NUMERIC_OPTIONS[key];
      const value = takeValue(key, i, inline);
      if (inline === undefined) i += 1;
      const numeric = Number(value);
      if (!Number.isFinite(numeric) || !Number.isInteger(numeric) || numeric < min) {
        throw new Error(`选项 --${key} 需要 >= ${min} 的整数，收到 ${JSON.stringify(value)}`);
      }
      options[prop] = numeric;
      continue;
    }
    throw new Error(`未知选项: --${key}（使用 --help 查看用法）`);
  }

  if (options.uploadMinBytes > options.uploadMaxBytes) {
    throw new Error('--upload-min-bytes 不能大于 --upload-max-bytes');
  }
  if (options.concurrency + options.churn + options.h2 + options.sse + options.ws === 0) {
    throw new Error('至少需要启用一个负载类型的并发数');
  }
  return options;
}

function localStamp(date = new Date()) {
  const pad = (value) => String(value).padStart(2, '0');
  return [
    date.getFullYear(),
    pad(date.getMonth() + 1),
    pad(date.getDate()),
    '-',
    pad(date.getHours()),
    pad(date.getMinutes()),
    pad(date.getSeconds()),
  ].join('');
}

function escapeTomlString(value) {
  return String(value).replace(/\\/g, '\\\\').replace(/"/g, '\\"');
}

function freePort() {
  return new Promise((resolve, reject) => {
    const server = net.createServer();
    server.once('error', reject);
    server.listen(0, '127.0.0.1', () => {
      const { port } = server.address();
      server.close(() => resolve(port));
    });
  });
}

function prepareContext(options) {
  const resultsDir = options.resultsDir || path.join(SCRIPT_DIR, 'results', `soak-${localStamp()}`);
  fs.mkdirSync(resultsDir, { recursive: true });

  let runtimeDir = fs.mkdtempSync(path.join(os.tmpdir(), 'upx-'));
  if (path.join(runtimeDir, 'admin.sock').length > 96) {
    fs.rmSync(runtimeDir, { recursive: true, force: true });
    runtimeDir = `/tmp/upx-soak-${process.pid}-${crypto.randomBytes(3).toString('hex')}`;
    fs.mkdirSync(runtimeDir, { recursive: true, mode: 0o700 });
  }

  return {
    args: options,
    resultsDir,
    runtimeDir,
    configPath: path.join(resultsDir, 'config.toml'),
    logPath: path.join(resultsDir, 'upx.log'),
    socketPath: path.join(runtimeDir, 'admin.sock'),
    dbPath: path.join(runtimeDir, 'traffic.db'),
    proxyPort: 0,
    upstreamPort: 0,
    upstream: null,
    child: null,
    childExited: false,
    exitInfo: null,
    exitPromise: null,
    stopRequested: false,
    stopping: false,
    monitorStop: false,
    loadStart: 0,
    startedAt: new Date(),
    gitHead: null,
    upxVersion: null,
    samples: [],
    scenarios: new Map(),
    errors: [],
    errorTotal: 0,
    monitorErrors: [],
    loopErrors: [],
    reloads: 0,
    reloadFailures: 0,
    stats: { sseEvents: 0, wsMessages: 0, wsSessions: 0, sseCycles: 0 },
    tasks: [],
    stopHooks: [],
    agent: null,
    sseReqs: new Set(),
    wsClients: new Set(),
    h2Sessions: new Set(),
    workerStopTimeout: false,
    workerStopMs: null,
    drain: null,
    managementChecks: null,
    afterStop: null,
    fatalError: null,
  };
}

function elapsedSec(ctx) {
  return ctx.loadStart ? (performance.now() - ctx.loadStart) / 1000 : 0;
}

function scenario(ctx, name) {
  if (!ctx.scenarios.has(name)) {
    ctx.scenarios.set(name, {
      name,
      total: 0,
      ok: 0,
      fail: 0,
      maxRttMs: 0,
      rtts: new Reservoir(20000),
    });
  }
  return ctx.scenarios.get(name);
}

function pushError(ctx, scope, message) {
  ctx.errorTotal += 1;
  if (ctx.errors.length < 40) {
    ctx.errors.push({
      atSec: Number(elapsedSec(ctx).toFixed(2)),
      scope,
      message: String(message).slice(0, 300),
    });
  }
}

function recordScenario(ctx, name, ok, rttMs, error) {
  const entry = scenario(ctx, name);
  entry.total += 1;
  if (ok) {
    entry.ok += 1;
  } else {
    entry.fail += 1;
    pushError(ctx, name, error || 'failed');
  }
  if (typeof rttMs === 'number' && Number.isFinite(rttMs)) {
    entry.maxRttMs = Math.max(entry.maxRttMs, rttMs);
    entry.rtts.push(rttMs);
  }
}

function pause(ctx, ms) {
  const until = Date.now() + ms;
  const tick = async () => {
    while (!ctx.stopping && Date.now() < until) {
      await sleep(Math.min(50, Math.max(1, until - Date.now())));
    }
  };
  return tick();
}

function spawnLoop(ctx, name, fn) {
  const task = (async () => {
    while (!ctx.stopping) {
      try {
        await fn();
      } catch (error) {
        if (!ctx.stopping) {
          ctx.loopErrors.push({ name, message: String(error) });
          pushError(ctx, name, String(error));
          await pause(ctx, 100);
        }
      }
    }
  })();
  ctx.tasks.push(task);
}

// ---------------------------------------------------------------------------
// Upstream test server
// ---------------------------------------------------------------------------

function wsFrame(opcode, payload) {
  const length = payload.length;
  let header;
  if (length < 126) {
    header = Buffer.from([0x80 | opcode, length]);
  } else if (length < 65536) {
    header = Buffer.alloc(4);
    header[0] = 0x80 | opcode;
    header[1] = 126;
    header.writeUInt16BE(length, 2);
  } else {
    header = Buffer.alloc(10);
    header[0] = 0x80 | opcode;
    header[1] = 127;
    header.writeBigUInt64BE(BigInt(length), 2);
  }
  return Buffer.concat([header, payload]);
}

function noteUpstreamError(state, kind, error) {
  state.errors += 1;
  state.errorsByKind[kind] = (state.errorsByKind[kind] || 0) + 1;
  const benign =
    (kind === 'clientError' || kind === 'response') &&
    (error?.code === 'ECONNRESET' || error?.code === 'EPIPE');
  if (benign) state.expectedResets += 1;
  else state.unexpectedErrors += 1;
  if (state.errorSamples.length < 60) {
    state.errorSamples.push({
      at: new Date().toISOString(),
      kind,
      code: error && error.code ? String(error.code) : '',
      message: String(error && error.message ? error.message : error).slice(0, 240),
    });
  }
}

function attachWebSocket(state, socket, head) {
  state.wsActive += 1;
  state.wsPeak = Math.max(state.wsPeak, state.wsActive);
  let closed = false;
  const cleanup = () => {
    if (closed) return;
    closed = true;
    state.wsActive -= 1;
  };
  socket.on('close', cleanup);
  socket.on('error', (error) => {
    noteUpstreamError(state, 'ws-socket', error);
    cleanup();
  });

  let buffer = head && head.length ? Buffer.from(head) : Buffer.alloc(0);
  let fragments = [];
  let fragmentOpcode = 0;

  const sendFrame = (opcode, payload) => {
    if (socket.destroyed || !socket.writable) return;
    socket.write(wsFrame(opcode, payload));
  };

  const processFrames = () => {
    while (buffer.length >= 2) {
      const first = buffer[0];
      const second = buffer[1];
      const fin = (first & 0x80) !== 0;
      const opcode = first & 0x0f;
      const masked = (second & 0x80) !== 0;
      let length = second & 0x7f;
      let offset = 2;

      if (length === 126) {
        if (buffer.length < 4) return;
        length = buffer.readUInt16BE(2);
        offset = 4;
      } else if (length === 127) {
        if (buffer.length < 10) return;
        const big = buffer.readBigUInt64BE(2);
        if (big > BigInt(32 * 1024 * 1024)) {
          noteUpstreamError(state, 'ws-frame', new Error('frame too large'));
          socket.destroy();
          return;
        }
        length = Number(big);
        offset = 10;
      }

      let mask = null;
      if (masked) {
        if (buffer.length < offset + 4) return;
        mask = buffer.subarray(offset, offset + 4);
        offset += 4;
      }
      if (buffer.length < offset + length) return;

      const payload = Buffer.from(buffer.subarray(offset, offset + length));
      if (masked) {
        for (let i = 0; i < length; i += 1) {
          payload[i] ^= mask[i & 3];
        }
      }
      buffer = buffer.subarray(offset + length);

      if (opcode === 0x8) {
        sendFrame(0x8, payload.subarray(0, 2));
        socket.end();
        return;
      }
      if (opcode === 0x9) {
        sendFrame(0xa, payload);
        continue;
      }
      if (opcode === 0xa) continue;
      if (opcode === 0x0) {
        if (!fragmentOpcode) {
          socket.destroy();
          return;
        }
        fragments.push(payload);
        if (fin) {
          const full = Buffer.concat(fragments);
          const messageOpcode = fragmentOpcode;
          fragments = [];
          fragmentOpcode = 0;
          state.wsFrames += 1;
          state.wsMessages += 1;
          sendFrame(messageOpcode, full);
        }
        continue;
      }
      if (opcode === 0x1 || opcode === 0x2) {
        if (fin) {
          state.wsFrames += 1;
          state.wsMessages += 1;
          sendFrame(opcode, payload);
        } else {
          fragmentOpcode = opcode;
          fragments = [payload];
        }
        continue;
      }
      noteUpstreamError(state, 'ws-frame', new Error(`unsupported opcode ${opcode}`));
      socket.destroy();
      return;
    }
  };

  socket.on('data', (chunk) => {
    buffer = buffer.length ? Buffer.concat([buffer, chunk]) : chunk;
    processFrames();
  });
  processFrames();
}

function handleUpgrade(state, req, socket, head) {
  const key = req.headers['sec-websocket-key'];
  const upgrade = String(req.headers.upgrade || '').toLowerCase();
  if (!key || upgrade !== 'websocket') {
    noteUpstreamError(state, 'upgrade', new Error(`invalid websocket upgrade (upgrade=${upgrade})`));
    socket.destroy();
    return;
  }
  const accept = crypto
    .createHash('sha1')
    .update(`${key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11`)
    .digest('base64');
  socket.write(
    [
      'HTTP/1.1 101 Switching Protocols',
      'Upgrade: websocket',
      'Connection: Upgrade',
      `Sec-WebSocket-Accept: ${accept}`,
      '',
      '',
    ].join('\r\n'),
  );
  socket.setNoDelay(true);
  state.wsConnections += 1;
  attachWebSocket(state, socket, head);
}

function readableBytes(total) {
  async function* generate() {
    const chunk = Buffer.alloc(65536, 0x61);
    let remaining = total;
    while (remaining > 0) {
      const size = Math.min(remaining, chunk.length);
      remaining -= size;
      yield size === chunk.length ? chunk : chunk.subarray(0, size);
    }
  }
  return Readable.from(generate());
}

async function handleUpstreamRequest(state, req, res) {
  state.requests += 1;
  const url = new URL(req.url, 'http://upstream.local');
  const pathname = url.pathname;

  if (pathname === '/ok') {
    const requested = Number(url.searchParams.get('bytes'));
    if (Number.isFinite(requested) && requested > 0) {
      const payload = Buffer.alloc(Math.min(requested, 16 * 1024 * 1024), 0x61);
      res.writeHead(200, {
        'content-type': 'application/octet-stream',
        'content-length': String(payload.length),
      });
      res.end(payload);
      return;
    }
    res.writeHead(200, { 'content-type': 'text/plain', 'content-length': '2' });
    res.end('ok');
    return;
  }

  if (pathname === '/upload') {
    let bytes = 0;
    for await (const chunk of req) bytes += chunk.length;
    const payload = JSON.stringify({ len: bytes });
    res.writeHead(200, {
      'content-type': 'application/json',
      'content-length': Buffer.byteLength(payload),
    });
    res.end(payload);
    return;
  }

  if (pathname === '/download') {
    const parsed = Number(url.searchParams.get('bytes'));
    const bytes = Number.isFinite(parsed) && parsed > 0 ? Math.min(parsed, 64 * 1024 * 1024) : 1024;
    res.writeHead(200, {
      'content-type': 'application/octet-stream',
      'content-length': String(bytes),
    });
    state.downloads += 1;
    try {
      await pipeline(readableBytes(bytes), res);
    } catch {
      state.downloadsAborted += 1;
    }
    return;
  }

  if (pathname === '/slow') {
    await sleep(100 + Math.floor(Math.random() * 100));
    if (!res.destroyed) {
      res.writeHead(200, { 'content-type': 'text/plain', 'content-length': '2' });
      res.end('ok');
    }
    return;
  }

  if (pathname === '/sse') {
    res.writeHead(200, {
      'content-type': 'text/event-stream',
      'cache-control': 'no-cache',
      connection: 'keep-alive',
    });
    res.flushHeaders();
    state.sseActive += 1;
    state.sseConnections += 1;
    state.ssePeak = Math.max(state.ssePeak, state.sseActive);

    let closed = false;
    let timer = null;
    const cleanup = () => {
      if (closed) return;
      closed = true;
      if (timer) clearInterval(timer);
      state.sseActive -= 1;
    };
    res.on('close', cleanup);

    res.write(': connected\n\n');
    let index = 0;
    timer = setInterval(() => {
      if (closed || res.destroyed || res.writableEnded) return;
      res.write(`data: event-${index}\n\n`);
      index += 1;
      state.sseEvents += 1;
    }, 200);
    return;
  }

  res.writeHead(404, { 'content-length': '0' });
  res.end();
}

function startUpstream(ctx) {
  const state = {
    requests: 0,
    errors: 0,
    sseActive: 0,
    ssePeak: 0,
    sseConnections: 0,
    sseEvents: 0,
    wsActive: 0,
    wsPeak: 0,
    wsConnections: 0,
    wsFrames: 0,
    wsMessages: 0,
    downloads: 0,
    downloadsAborted: 0,
    errorsByKind: {},
    errorSamples: [],
    expectedResets: 0,
    unexpectedErrors: 0,
    tcpConnections: 0,
  };
  const handler = (req, res) => {
    res.on('error', (error) => noteUpstreamError(state, 'response', error));
    handleUpstreamRequest(state, req, res).catch((error) => {
      noteUpstreamError(state, 'handler', new Error(`${req.method} ${req.url}: ${error}`));
      try {
        res.destroy();
      } catch {
        // ignore
      }
    });
  };
  let server;
  if (ctx.args.upstreamTls) {
    const keyPath = path.join(ctx.runtimeDir, 'upstream-key.pem');
    const certPath = path.join(ctx.runtimeDir, 'upstream-cert.pem');
    const generated = spawnSync(
      'openssl',
      [
        'req',
        '-x509',
        '-newkey',
        'rsa:2048',
        '-nodes',
        '-keyout',
        keyPath,
        '-out',
        certPath,
        '-days',
        '1',
        '-subj',
        '/CN=127.0.0.1',
        '-addext',
        'subjectAltName=IP:127.0.0.1',
      ],
      { encoding: 'utf8' },
    );
    if (generated.status !== 0) {
      throw new Error(`failed to generate upstream TLS certificate: ${generated.stderr}`);
    }
    server = https.createServer(
      { key: fs.readFileSync(keyPath), cert: fs.readFileSync(certPath) },
      handler,
    );
  } else {
    server = http.createServer(handler);
  }
  server.on('connection', () => {
    state.tcpConnections += 1;
  });
  server.keepAliveTimeout = 65000;
  server.headersTimeout = 66000;
  server.requestTimeout = 0;
  server.on('upgrade', (req, socket, head) => handleUpgrade(state, req, socket, head));
  server.on('clientError', (error, socket) => {
    noteUpstreamError(state, 'clientError', error);
    try {
      socket.destroy();
    } catch {
      // ignore
    }
  });

  return new Promise((resolve, reject) => {
    server.once('error', reject);
    server.listen(0, '127.0.0.1', () => {
      ctx.upstreamPort = server.address().port;
      ctx.upstream = { server, state };
      resolve();
    });
  });
}

function closeUpstream(ctx) {
  if (!ctx.upstream) return Promise.resolve();
  const { server } = ctx.upstream;
  return new Promise((resolve) => {
    const timer = setTimeout(resolve, 2000);
    try {
      server.closeAllConnections();
    } catch {
      // ignore
    }
    server.close(() => {
      clearTimeout(timer);
      resolve();
    });
  });
}

// ---------------------------------------------------------------------------
// Proxy process
// ---------------------------------------------------------------------------

function buildConfig(ctx) {
  const result = ctx.resultsDir;
  const runtime = ctx.runtimeDir;
  return `# Generated by stress/soak.mjs
[server]
host = "127.0.0.1"
port = ${ctx.proxyPort}
workers = ${ctx.args.workers}

[management]
socket = "${escapeTomlString(ctx.socketPath)}"

[proxy]
http2 = true
websocket = true
max_connections = 10000
redirect_policy = "rewrite"

[security]
allow_private_network = true
verify_upstream_tls = ${ctx.args.upstreamTls ? 'false' : 'true'}
allowed_ports = [${ctx.upstreamPort}]

[security.whitelist]
enabled = true
targets = ["127.0.0.1:${ctx.upstreamPort}"]

[timeouts]
connect_secs = 5
response_header_secs = 30
body_idle_secs = 30
sse_idle_secs = 30
websocket_idle_secs = 60

[connection_pool]
max_idle_per_host = ${ctx.args.maxIdlePerHost}
idle_timeout_secs = 30
max_upstream_hosts = 1024

[traffic]
enabled = true
database = "${escapeTomlString(ctx.dbPath)}"
flush_interval_secs = 1
retention_days = 1

[plugins]
installed = []
enabled = []

[logging]
level = "warn"
format = "text"

# results dir: ${result}
`;
}

async function startProxy(ctx) {
  const options = ctx.args;
  try {
    fs.accessSync(options.binary, fs.constants.X_OK);
  } catch {
    throw new Error(`找不到可执行的 upx: ${options.binary}（先执行 cargo build --release）`);
  }

  ctx.proxyPort = await freePort();
  fs.writeFileSync(ctx.configPath, buildConfig(ctx), 'utf8');

  const logFd = fs.openSync(ctx.logPath, 'a');
  let child;
  try {
    child = spawn(options.binary, ['serve', '-c', ctx.configPath], {
      cwd: ctx.resultsDir,
      stdio: ['ignore', logFd, logFd],
    });
  } finally {
    fs.closeSync(logFd);
  }
  ctx.child = child;
  ctx.exitPromise = new Promise((resolve) => {
    child.once('exit', (code, signal) => {
      ctx.childExited = true;
      const info = { code, signal, expected: ctx.stopRequested };
      ctx.exitInfo = info;
      resolve(info);
    });
  });
  child.on('error', (error) => {
    ctx.exitInfo = { error: String(error), expected: ctx.stopRequested };
    ctx.childExited = true;
  });

  const deadline = Date.now() + 20000;
  let lastError = null;
  while (Date.now() < deadline) {
    if (ctx.childExited) {
      const tail = readLogTail(ctx, 40);
      throw new Error(`upx serve 提前退出: ${JSON.stringify(ctx.exitInfo)}\n--- upx.log ---\n${tail}`);
    }
    try {
      const response = await mgmt(ctx, 'GET', '/status', 2000);
      if (response.status === 200 && response.json && response.json.status === 'running') {
        const version = spawnSync(options.binary, ['version'], { encoding: 'utf8' });
        ctx.upxVersion = (version.stdout || '').trim() || null;
        const git = spawnSync('git', ['rev-parse', 'HEAD'], { cwd: REPO_ROOT, encoding: 'utf8' });
        ctx.gitHead = (git.stdout || '').trim() || null;
        console.log(
          `网关已就绪: pid=${child.pid} port=${ctx.proxyPort} 上游=${ctx.upstreamPort} 配置=${ctx.configPath}`,
        );
        return;
      }
      lastError = `management status ${response.status}`;
    } catch (error) {
      lastError = String(error);
    }
    await sleep(200);
  }
  throw new Error(`网关未在 20s 内就绪 (${lastError})\n--- upx.log ---\n${readLogTail(ctx, 40)}`);
}

function readLogTail(ctx, lines) {
  try {
    const text = fs.readFileSync(ctx.logPath, 'utf8');
    return text.trimEnd().split('\n').slice(-lines).join('\n');
  } catch {
    return '';
  }
}

async function stopProxy(ctx) {
  if (!ctx.child) return null;
  if (ctx.childExited) return ctx.exitInfo;
  ctx.stopRequested = true;
  ctx.child.kill('SIGTERM');
  const graceful = await Promise.race([
    ctx.exitPromise,
    sleep(15000).then(() => null),
  ]);
  if (graceful) return graceful;
  ctx.child.kill('SIGKILL');
  const forced = await Promise.race([ctx.exitPromise, sleep(5000).then(() => null)]);
  return forced ? { ...forced, forcedKill: true } : { timeout: true, forcedKill: true };
}

// ---------------------------------------------------------------------------
// Management socket client
// ---------------------------------------------------------------------------

function mgmt(ctx, method, urlPath, timeoutMs = 5000) {
  return new Promise((resolve, reject) => {
    const req = http.request(
      {
        socketPath: ctx.socketPath,
        path: urlPath,
        method,
        headers: { host: 'localhost' },
      },
      (res) => {
        const chunks = [];
        res.on('data', (chunk) => chunks.push(chunk));
        res.on('end', () => {
          const text = Buffer.concat(chunks).toString('utf8');
          let json = null;
          try {
            json = JSON.parse(text);
          } catch {
            // not JSON
          }
          resolve({ status: res.statusCode, json, text });
        });
        res.on('error', reject);
      },
    );
    const timer = setTimeout(() => req.destroy(new Error(`management ${method} ${urlPath} timeout`)), timeoutMs);
    req.on('error', (error) => {
      clearTimeout(timer);
      reject(error);
    });
    req.on('close', () => clearTimeout(timer));
    req.end();
  });
}

// ---------------------------------------------------------------------------
// Process sampling
// ---------------------------------------------------------------------------

let linuxClkTck = null;

function linuxClockTicks() {
  if (linuxClkTck !== null) return linuxClkTck;
  const result = spawnSync('getconf', ['CLK_TCK'], { encoding: 'utf8' });
  const parsed = Number((result.stdout || '').trim());
  linuxClkTck = Number.isFinite(parsed) && parsed > 0 ? parsed : 100;
  return linuxClkTck;
}

function sampleProcess(pid) {
  if (!pid) return {};
  if (process.platform === 'linux') {
    try {
      const status = fs.readFileSync(`/proc/${pid}/status`, 'utf8');
      const match = /VmRSS:\s+(\d+)\s+kB/.exec(status);
      const fds = fs.readdirSync(`/proc/${pid}/fd`).length;
      let cpuUserSec = null;
      let cpuSystemSec = null;
      try {
        const stat = fs.readFileSync(`/proc/${pid}/stat`, 'utf8');
        const afterName = stat.slice(stat.lastIndexOf(')') + 2).trim().split(/\s+/);
        const ticks = linuxClockTicks();
        cpuUserSec = Number(afterName[11]) / ticks;
        cpuSystemSec = Number(afterName[12]) / ticks;
      } catch {
        // CPU time is optional; keep RSS/fd if stat is unreadable.
      }
      const cpuTotalSec =
        cpuUserSec !== null && cpuSystemSec !== null ? cpuUserSec + cpuSystemSec : null;
      return {
        rssBytes: match ? Number(match[1]) * 1024 : null,
        fds,
        cpuUserSec,
        cpuSystemSec,
        cpuTotalSec,
      };
    } catch {
      return {};
    }
  }
  if (process.platform === 'darwin') {
    const helper = path.join(SCRIPT_DIR, 'proc_metrics.py');
    const result = spawnSync('python3', [helper, String(pid)], {
      encoding: 'utf8',
      timeout: 5000,
    });
    if (result.status !== 0) return {};
    try {
      return JSON.parse(result.stdout);
    } catch {
      return {};
    }
  }
  return {};
}

async function collectSample(ctx, phase) {
  const sample = {
    phase,
    elapsedSec: phase === 'baseline' ? 0 : Number(elapsedSec(ctx).toFixed(2)),
    rssMB: null,
    fds: null,
    cpuSec: null,
    activeTotal: null,
    activeHttp: null,
    activeSse: null,
    activeWebsocket: null,
    requestsTotal: null,
    uploadBytes: null,
    downloadBytes: null,
    upstreamSseActive: ctx.upstream ? ctx.upstream.state.sseActive : null,
    upstreamWsActive: ctx.upstream ? ctx.upstream.state.wsActive : null,
    managementOk: false,
    managementError: null,
  };

  if (ctx.child && !ctx.childExited) {
    const metrics = sampleProcess(ctx.child.pid);
    if (typeof metrics.rssBytes === 'number') {
      sample.rssMB = Number((metrics.rssBytes / (1024 * 1024)).toFixed(2));
    }
    if (typeof metrics.fds === 'number') sample.fds = metrics.fds;
    if (typeof metrics.cpuTotalSec === 'number') {
      sample.cpuSec = Number(metrics.cpuTotalSec.toFixed(4));
    } else if (typeof metrics.cpuUserSec === 'number' && typeof metrics.cpuSystemSec === 'number') {
      sample.cpuSec = Number((metrics.cpuUserSec + metrics.cpuSystemSec).toFixed(4));
    }
  }

  try {
    const [status, live] = await Promise.all([
      mgmt(ctx, 'GET', '/status', 5000),
      mgmt(ctx, 'GET', '/traffic/live', 5000),
    ]);
    sample.managementOk = status.status === 200 && live.status === 200;
    if (status.json) {
      sample.requestsTotal = status.json.requests_total ?? null;
      sample.uploadBytes = status.json.upload_bytes_total ?? null;
      sample.downloadBytes = status.json.download_bytes_total ?? null;
    }
    if (live.json) {
      sample.activeTotal = live.json.active_connections ?? null;
      sample.activeHttp = live.json.active_http ?? null;
      sample.activeSse = live.json.active_sse ?? null;
      sample.activeWebsocket = live.json.active_websocket ?? null;
    }
    if (!sample.managementOk) {
      sample.managementError = `status=${status.status} live=${live.status}`;
    }
  } catch (error) {
    sample.managementError = String(error);
  }

  if (sample.managementError) {
    ctx.monitorErrors.push({
      atSec: Number(elapsedSec(ctx).toFixed(2)),
      phase,
      message: sample.managementError,
    });
  }
  ctx.samples.push(sample);

  if (phase === 'load') {
    const requestText = sample.requestsTotal === null ? '?' : sample.requestsTotal;
    console.log(
      `[${sample.elapsedSec.toFixed(0).padStart(4)}s] rss=${sample.rssMB ?? '?'}MB fds=${sample.fds ?? '?'} ` +
        `active=${sample.activeTotal ?? '?'} (http=${sample.activeHttp ?? '?'} sse=${sample.activeSse ?? '?'} ws=${sample.activeWebsocket ?? '?'}) ` +
        `requests=${requestText} errors=${ctx.errorTotal}`,
    );
  }
  return sample;
}

// ---------------------------------------------------------------------------
// Client workloads
// ---------------------------------------------------------------------------

function httpRequest(ctx, { method, path: requestPath, body, agent, headers }) {
  return new Promise((resolve, reject) => {
    const started = performance.now();
    const req = http.request(
      {
        host: '127.0.0.1',
        port: ctx.proxyPort,
        method,
        path: requestPath,
        agent,
        headers: headers || {},
      },
      (res) => {
        let bytes = 0;
        const chunks = [];
        res.on('data', (chunk) => {
          bytes += chunk.length;
          if (bytes <= 1024 * 1024) chunks.push(chunk);
        });
        res.on('end', () => {
          resolve({
            status: res.statusCode,
            headers: res.headers,
            bytes,
            body: Buffer.concat(chunks),
            latencyMs: performance.now() - started,
          });
        });
        res.on('error', reject);
      },
    );
    req.setTimeout(ctx.args.requestTimeoutMs, () => {
      req.destroy(new Error(`request timeout after ${ctx.args.requestTimeoutMs}ms`));
    });
    req.on('error', reject);
    if (body) req.end(body);
    else req.end();
  });
}

function targetPrefix(ctx) {
  return `/${ctx.args.upstreamTls ? 'https' : 'http'}://127.0.0.1:${ctx.upstreamPort}`;
}

function pickHttpEndpoint(ctx) {
  const prefix = targetPrefix(ctx);
  if (ctx.args.smallOnly) {
    if (ctx.args.okBytes === 2) {
      return {
        name: 'http-get-small',
        method: 'GET',
        path: `${prefix}/ok`,
        validate: (res) => res.status === 200 && res.body.toString() === 'ok',
      };
    }
    return {
      name: 'http-get-small',
      method: 'GET',
      path: `${prefix}/ok?bytes=${ctx.args.okBytes}`,
      validate: (res) => res.status === 200 && res.bytes === ctx.args.okBytes,
    };
  }
  const roll = Math.random();
  if (roll < 0.65) {
    return {
      name: 'http-get-small',
      method: 'GET',
      path: `${prefix}/ok`,
      validate: (res) => res.status === 200 && res.body.toString() === 'ok',
    };
  }
  if (roll < 0.80) {
    const options = ctx.args;
    const size =
      options.uploadMinBytes + Math.floor(Math.random() * (options.uploadMaxBytes - options.uploadMinBytes + 1));
    const body = Buffer.alloc(size, 0x61);
    return {
      name: 'http-post-upload',
      method: 'POST',
      path: `${prefix}/upload`,
      body,
      headers: { 'content-type': 'application/octet-stream', 'content-length': String(size) },
      validate: (res) => {
        if (res.status !== 200) return false;
        try {
          return JSON.parse(res.body.toString()).len === size;
        } catch {
          return false;
        }
      },
    };
  }
  if (roll < 0.92) {
    return {
      name: 'http-get-download',
      method: 'GET',
      path: `${prefix}/download?bytes=${ctx.args.downloadBytes}`,
      validate: (res) => res.status === 200 && res.bytes === ctx.args.downloadBytes,
    };
  }
  return {
    name: 'http-get-slow',
    method: 'GET',
    path: `${prefix}/slow`,
    validate: (res) => res.status === 200 && res.body.toString() === 'ok',
  };
}

function startHttpWorkers(ctx) {
  const keepAliveAgent = new http.Agent({
    keepAlive: true,
    maxSockets: Math.max(1, ctx.args.concurrency),
    maxFreeSockets: Math.max(64, ctx.args.concurrency),
  });
  ctx.agent = keepAliveAgent;
  ctx.stopHooks.push(() => keepAliveAgent.destroy());

  for (let i = 0; i < ctx.args.concurrency; i += 1) {
    spawnLoop(ctx, 'http', async () => {
      const endpoint = pickHttpEndpoint(ctx);
      const started = performance.now();
      try {
        const res = await httpRequest(ctx, {
          method: endpoint.method,
          path: endpoint.path,
          body: endpoint.body,
          headers: endpoint.headers,
          agent: keepAliveAgent,
        });
        const ok = endpoint.validate(res);
        if (!ctx.stopping) {
          recordScenario(
            ctx,
            endpoint.name,
            ok,
            res.latencyMs,
            ok ? null : `unexpected response status=${res.status} bytes=${res.bytes}`,
          );
        }
      } catch (error) {
        if (!ctx.stopping) {
          recordScenario(ctx, endpoint.name, false, performance.now() - started, String(error));
        }
      }
    });
  }

  for (let i = 0; i < ctx.args.churn; i += 1) {
    spawnLoop(ctx, 'http-churn', async () => {
      const started = performance.now();
      try {
        const res = await httpRequest(ctx, {
          method: 'GET',
          path: `${targetPrefix(ctx)}/ok`,
          agent: false,
          headers: { connection: 'close' },
        });
        const ok = res.status === 200 && res.body.toString() === 'ok';
        if (!ctx.stopping) {
          recordScenario(
            ctx,
            'http-connection-churn',
            ok,
            res.latencyMs,
            ok ? null : `unexpected response status=${res.status}`,
          );
        }
      } catch (error) {
        if (!ctx.stopping) {
          recordScenario(ctx, 'http-connection-churn', false, performance.now() - started, String(error));
        }
      }
      await pause(ctx, 25);
    });
  }
}

function waitForEvent(emitter, event, timeoutMs, timeoutMessage) {
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => {
      cleanup();
      reject(new Error(timeoutMessage));
    }, timeoutMs);
    const onEvent = (...args) => {
      cleanup();
      resolve(args);
    };
    const onError = (error) => {
      cleanup();
      reject(error instanceof Error ? error : new Error(String(error)));
    };
    const cleanup = () => {
      clearTimeout(timer);
      emitter.removeListener(event, onEvent);
      emitter.removeListener('error', onError);
    };
    emitter.once(event, onEvent);
    emitter.once('error', onError);
  });
}

function h2Get(session, requestPath, timeoutMs) {
  return new Promise((resolve, reject) => {
    const started = performance.now();
    let settled = false;
    let status = 0;
    let bytes = 0;
    let body = '';
    const finish = (error, value) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      if (error) reject(error);
      else resolve(value);
    };
    const req = session.request({ ':method': 'GET', ':path': requestPath });
    const timer = setTimeout(() => {
      req.close();
      finish(new Error(`h2 request timeout after ${timeoutMs}ms`));
    }, timeoutMs);
    req.on('response', (headers) => {
      status = headers[':status'] || 0;
    });
    req.on('data', (chunk) => {
      bytes += chunk.length;
      if (bytes <= 4096) body += chunk.toString();
    });
    req.on('end', () => finish(null, { status, bytes, body, latencyMs: performance.now() - started }));
    req.on('error', (error) => finish(error));
    req.on('aborted', () => finish(new Error('h2 stream aborted')));
  });
}

function startH2Workers(ctx) {
  for (let i = 0; i < ctx.args.h2; i += 1) {
    spawnLoop(ctx, 'h2', async () => {
      let session = null;
      try {
        session = http2.connect(`http://127.0.0.1:${ctx.proxyPort}`);
        ctx.h2Sessions.add(session);
        session.on('error', () => {});
        await waitForEvent(session, 'connect', ctx.args.connectTimeoutMs, 'h2 connect timeout');

        while (!ctx.stopping) {
          const started = performance.now();
          try {
            const res = await h2Get(
              session,
              `${targetPrefix(ctx)}/ok`,
              ctx.args.requestTimeoutMs,
            );
            const ok = res.status === 200 && res.body === 'ok';
            if (!ctx.stopping) {
              recordScenario(
                ctx,
                'h2-get',
                ok,
                res.latencyMs,
                ok ? null : `unexpected h2 response status=${res.status} body=${res.body.slice(0, 40)}`,
              );
            }
            if (!ok) break;
          } catch (error) {
            if (!ctx.stopping) {
              recordScenario(ctx, 'h2-get', false, performance.now() - started, String(error));
            }
            break;
          }
          await pause(ctx, 5);
        }
      } catch (error) {
        if (!ctx.stopping) {
          recordScenario(ctx, 'h2-get', false, null, `h2 session: ${error}`);
        }
      } finally {
        if (session) {
          ctx.h2Sessions.delete(session);
          try {
            session.close();
          } catch {
            // ignore
          }
        }
      }
    });
  }
  ctx.stopHooks.push(() => {
    for (const session of ctx.h2Sessions) {
      try {
        session.close();
      } catch {
        // ignore
      }
    }
  });
}

function sseCycle(ctx) {
  return new Promise((resolve) => {
    const prefix = targetPrefix(ctx);
    let finished = false;
    let events = 0;
    let firstEventMs = null;
    let request = null;
    let response = null;
    let firstTimer = null;
    let holdTimer = null;

    const finish = (ok, error) => {
      if (finished) return;
      finished = true;
      if (firstTimer) clearTimeout(firstTimer);
      if (holdTimer) clearTimeout(holdTimer);
      if (request) ctx.sseReqs.delete(request);
      if (!ctx.stopping) {
        recordScenario(ctx, 'sse-stream', ok, firstEventMs, ok ? null : error || 'sse failed');
        if (ok) {
          ctx.stats.sseCycles += 1;
          ctx.stats.sseEvents += events;
        }
      }
      try {
        if (response) response.destroy();
        if (request) request.destroy();
      } catch {
        // ignore
      }
      resolve();
    };

    const startedAt = performance.now();
    try {
      request = http.get(
        {
          host: '127.0.0.1',
          port: ctx.proxyPort,
          path: `${prefix}/sse`,
          agent: false,
          headers: { accept: 'text/event-stream' },
        },
        (res) => {
          response = res;
          if (res.statusCode !== 200) {
            res.resume();
            finish(false, `unexpected SSE status ${res.statusCode}`);
            return;
          }
          res.setEncoding('utf8');
          let buffer = '';
          let clientEvents = 0;
          firstTimer = setTimeout(
            () => finish(false, `no SSE event within ${ctx.args.sseFirstEventTimeoutMs}ms`),
            ctx.args.sseFirstEventTimeoutMs,
          );
          holdTimer = setTimeout(() => {
            if (firstEventMs === null) {
              finish(false, 'SSE stream ended without an event');
            } else {
              finish(true);
            }
          }, ctx.args.sseHoldMs);
          res.on('data', (chunk) => {
            buffer += chunk;
            let boundary = buffer.indexOf('\n\n');
            while (boundary >= 0) {
              const frame = buffer.slice(0, boundary);
              buffer = buffer.slice(boundary + 2);
              if (frame.includes('data:')) {
                events += 1;
                clientEvents += 1;
                if (firstEventMs === null) {
                  firstEventMs = performance.now() - startedAt;
                  if (firstTimer) clearTimeout(firstTimer);
                }
              }
              boundary = buffer.indexOf('\n\n');
            }
          });
          res.on('error', (error) => finish(false, String(error)));
          res.on('close', () => {
            if (!finished && !ctx.stopping) {
              finish(false, `SSE closed early after ${clientEvents} events`);
            } else if (!finished) {
              finish(true);
            }
          });
        },
      );
      ctx.sseReqs.add(request);
      request.setTimeout(ctx.args.requestTimeoutMs, () => {
        request.destroy(new Error('SSE request timeout'));
      });
      request.on('error', (error) => {
        if (!finished && !ctx.stopping) finish(false, String(error));
        else if (!finished) finish(true);
      });
    } catch (error) {
      finish(false, String(error));
    }
  });
}

function startSseWorkers(ctx) {
  for (let i = 0; i < ctx.args.sse; i += 1) {
    spawnLoop(ctx, 'sse', async () => {
      await sseCycle(ctx);
      await pause(ctx, 50);
    });
  }
  ctx.stopHooks.push(() => {
    for (const request of ctx.sseReqs) {
      try {
        request.destroy();
      } catch {
        // ignore
      }
    }
  });
}

function waitForWebSocketOpen(ws, timeoutMs) {
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => {
      cleanup();
      reject(new Error(`websocket open timeout after ${timeoutMs}ms`));
    }, timeoutMs);
    const onOpen = () => {
      cleanup();
      resolve();
    };
    const onError = () => {
      cleanup();
      reject(new Error('websocket open error'));
    };
    const onClose = (event) => {
      cleanup();
      reject(new Error(`websocket closed during open (code=${event.code})`));
    };
    const cleanup = () => {
      clearTimeout(timer);
      ws.removeEventListener('open', onOpen);
      ws.removeEventListener('error', onError);
      ws.removeEventListener('close', onClose);
    };
    ws.addEventListener('open', onOpen);
    ws.addEventListener('error', onError);
    ws.addEventListener('close', onClose);
  });
}

function wsEchoRoundtrip(ws, payload, timeoutMs) {
  return new Promise((resolve, reject) => {
    let settled = false;
    const cleanup = () => {
      clearTimeout(timer);
      ws.removeEventListener('message', onMessage);
      ws.removeEventListener('close', onClose);
      ws.removeEventListener('error', onError);
    };
    const settle = (error, value) => {
      if (settled) return;
      settled = true;
      cleanup();
      if (error) reject(error);
      else resolve(value);
    };
    const onMessage = (event) => settle(null, event.data);
    const onClose = (event) => settle(new Error(`websocket closed during echo (code=${event.code})`));
    const onError = () => settle(new Error('websocket error during echo'));
    const timer = setTimeout(() => settle(new Error(`websocket echo timeout after ${timeoutMs}ms`)), timeoutMs);
    ws.addEventListener('message', onMessage);
    ws.addEventListener('close', onClose);
    ws.addEventListener('error', onError);
    try {
      ws.send(payload);
    } catch (error) {
      settle(error);
    }
  });
}

async function wsCycle(ctx, cycleId) {
  let ws = null;
  let sessionRecorded = false;
  const recordSession = (ok, error) => {
    if (sessionRecorded) return;
    sessionRecorded = true;
    if (!ctx.stopping) recordScenario(ctx, 'ws-session', ok, null, ok ? null : error || 'ws session failed');
  };

  try {
    const url = `ws://127.0.0.1:${ctx.proxyPort}/${ctx.args.upstreamTls ? 'wss' : 'ws'}://127.0.0.1:${ctx.upstreamPort}/ws`;
    ws = new WebSocket(url);
    ws.binaryType = 'arraybuffer';
    ctx.wsClients.add(ws);
    await waitForWebSocketOpen(ws, ctx.args.connectTimeoutMs);

    const holdUntil = Date.now() + ctx.args.wsHoldMs;
    let counter = 0;
    while (!ctx.stopping && Date.now() < holdUntil) {
      const binary = counter % 2 === 1;
      const payload = binary
        ? crypto.randomBytes(512)
        : `ping-${cycleId}-${counter}-${'x'.repeat(256)}`;
      const started = performance.now();
      let echo;
      try {
        echo = await wsEchoRoundtrip(ws, payload, ctx.args.wsEchoTimeoutMs);
      } catch (error) {
        if (!ctx.stopping) {
          recordScenario(ctx, 'ws-echo', false, performance.now() - started, String(error));
        }
        recordSession(false, String(error));
        return;
      }
      const ok = binary
        ? Buffer.from(echo).equals(payload)
        : echo === payload;
      if (!ctx.stopping) {
        recordScenario(ctx, 'ws-echo', ok, performance.now() - started, ok ? null : 'websocket echo mismatch');
        if (ok) ctx.stats.wsMessages += 1;
      }
      counter += 1;
      await pause(ctx, ctx.args.wsMessageIntervalMs);
    }

    if (!ctx.stopping) {
      recordSession(true);
      ctx.stats.wsSessions += 1;
    }
    if (ws.readyState === WebSocket.OPEN) {
      ws.close(1000, 'cycle');
      await Promise.race([
        new Promise((resolve) => ws.addEventListener('close', resolve, { once: true })),
        sleep(2000),
      ]);
    }
  } catch (error) {
    if (!ctx.stopping) {
      recordSession(false, String(error));
      if (ws) {
        try {
          ws.close();
        } catch {
          // ignore
        }
      }
    }
  } finally {
    if (ws) ctx.wsClients.delete(ws);
  }
}

function startWsWorkers(ctx) {
  for (let i = 0; i < ctx.args.ws; i += 1) {
    spawnLoop(ctx, 'ws', async () => {
      await wsCycle(ctx, i);
      await pause(ctx, 50);
    });
  }
  ctx.stopHooks.push(() => {
    for (const ws of ctx.wsClients) {
      try {
        ws.close(1000, 'stop');
      } catch {
        // ignore
      }
    }
  });
}

// ---------------------------------------------------------------------------
// Run orchestration
// ---------------------------------------------------------------------------

async function runMonitor(ctx) {
  let lastReload = Date.now();
  while (!ctx.monitorStop) {
    await collectSample(ctx, 'load');

    if (ctx.args.reloadEvery > 0 && Date.now() - lastReload >= ctx.args.reloadEvery * 1000 && !ctx.stopping) {
      lastReload = Date.now();
      try {
        const response = await mgmt(ctx, 'POST', '/reload', 10000);
        if (response.status !== 200) {
          throw new Error(`reload returned HTTP ${response.status}: ${response.text.slice(0, 120)}`);
        }
        ctx.reloads += 1;
        console.log(`[${elapsedSec(ctx).toFixed(0).padStart(4)}s] 配置热重载成功 (#${ctx.reloads})`);
      } catch (error) {
        ctx.reloadFailures += 1;
        pushError(ctx, 'reload', String(error));
        console.log(`[${elapsedSec(ctx).toFixed(0).padStart(4)}s] 配置热重载失败: ${error}`);
      }
    }

    const wake = Date.now() + ctx.args.sampleInterval * 1000;
    while (!ctx.monitorStop && Date.now() < wake && !ctx.stopping) {
      await sleep(Math.min(200, Math.max(1, wake - Date.now())));
    }
    if (ctx.stopping) {
      // Still allow one final load sample? No: samples after stopping are
      // recorded by the drain phase.
      break;
    }
  }
}

async function stopWorkers(ctx) {
  const started = performance.now();
  ctx.stopping = true;
  for (const hook of ctx.stopHooks) {
    try {
      hook();
    } catch {
      // ignore
    }
  }
  const all = Promise.allSettled(ctx.tasks);
  const settled = await Promise.race([all.then(() => true), sleep(15000).then(() => false)]);
  if (!settled) {
    ctx.workerStopTimeout = true;
    for (const hook of ctx.stopHooks) {
      try {
        hook();
      } catch {
        // ignore
      }
    }
    await Promise.race([all.then(() => true), sleep(5000).then(() => false)]);
  }
  ctx.workerStopMs = Math.round(performance.now() - started);
  if (ctx.agent) {
    try {
      ctx.agent.destroy();
    } catch {
      // ignore
    }
  }
}

async function waitForDrain(ctx) {
  const deadline = Date.now() + ctx.args.drainTimeoutMs;
  let last = null;
  while (Date.now() < deadline) {
    last = await collectSample(ctx, 'drain');
    const active = last.activeTotal;
    const upstreamIdle = last.upstreamSseActive === 0 && last.upstreamWsActive === 0;
    if (active === 0 && upstreamIdle) {
      return { ok: true, waitedMs: ctx.args.drainTimeoutMs - (deadline - Date.now()), last };
    }
    await sleep(1000);
  }
  return { ok: false, waitedMs: ctx.args.drainTimeoutMs, last };
}

async function runLoad(ctx) {
  startHttpWorkers(ctx);
  startH2Workers(ctx);
  startSseWorkers(ctx);
  startWsWorkers(ctx);

  ctx.loadStart = performance.now();
  console.log(
    `开始压测: ${ctx.args.duration}s, http=${ctx.args.concurrency}, churn=${ctx.args.churn}, ` +
      `h2=${ctx.args.h2}, sse=${ctx.args.sse}, ws=${ctx.args.ws}`,
  );

  const monitorTask = runMonitor(ctx);
  const loadTimer = sleep(ctx.args.duration * 1000);
  const ended = await Promise.race([
    loadTimer.then(() => 'duration'),
    ctx.exitPromise.then(() => 'exit'),
  ]);

  if (ended === 'exit') {
    ctx.earlyExit = ctx.exitInfo;
    ctx.monitorStop = true;
    await stopWorkers(ctx);
    await monitorTask.catch(() => {});
    ctx.drain = { ok: false, waitedMs: 0, last: null };
    ctx.managementChecks = {
      trafficOk: false,
      statusOk: false,
      trafficStatus: null,
      statusStatus: null,
      error: 'gateway exited during the load',
    };
    return;
  }

  await stopWorkers(ctx);
  ctx.monitorStop = true;
  await monitorTask.catch(() => {});

  console.log(`负载已停止 (${ctx.workerStopMs}ms 完成收尾)，等待活跃连接归零...`);
  ctx.drain = await waitForDrain(ctx);

  await sleep(1000);
  await collectSample(ctx, 'final');

  try {
    const traffic = await mgmt(ctx, 'GET', '/traffic?period=today&group_by=target', 5000);
    const status = await mgmt(ctx, 'GET', '/status', 5000);
    ctx.managementChecks = {
      trafficOk: traffic.status === 200 && traffic.json !== null,
      trafficStatus: traffic.status,
      statusOk: status.status === 200 && status.json?.status === 'running',
      statusStatus: status.status,
      dbExists: fs.existsSync(ctx.dbPath),
      dbSizeBytes: [ctx.dbPath, `${ctx.dbPath}-wal`, `${ctx.dbPath}-shm`]
        .filter((file) => fs.existsSync(file))
        .reduce((total, file) => total + fs.statSync(file).size, 0),
    };
  } catch (error) {
    ctx.managementChecks = { trafficOk: false, statusOk: false, error: String(error) };
  }
}

async function checkpointAfterStop(ctx) {
  await sleep(500);
  let remaining = null;
  const deadline = Date.now() + 3000;
  while (Date.now() < deadline) {
    remaining = await new Promise((resolve) => {
      ctx.upstream.server.getConnections((error, count) => resolve(error ? null : count));
    });
    if (remaining === 0) break;
    await sleep(200);
  }
  ctx.afterStop = {
    upstreamSseActive: ctx.upstream.state.sseActive,
    upstreamWsActive: ctx.upstream.state.wsActive,
    upstreamConnections: remaining,
  };
}

function scanLog(ctx) {
  if (!fs.existsSync(ctx.logPath)) {
    return { bytes: 0, panicLines: [], errorCount: 0, warnCount: 0, errorSamples: [], warnSamples: [] };
  }
  const text = fs.readFileSync(ctx.logPath, 'utf8');
  const lines = text.split('\n').filter((line) => line.length > 0);
  const panicLines = lines.filter((line) => /panicked|\bpanic\b/i.test(line)).slice(0, 10);
  const errorLines = lines.filter((line) => /\bERROR\b/.test(line));
  const warnLines = lines.filter((line) => /\bWARN\b/.test(line));
  return {
    bytes: Buffer.byteLength(text),
    panicLines,
    errorCount: errorLines.length,
    warnCount: warnLines.length,
    errorSamples: errorLines.slice(0, 5).map((line) => line.slice(0, 400)),
    warnSamples: warnLines.slice(0, 5).map((line) => line.slice(0, 400)),
  };
}

function summarizeScenario(entry) {
  const round = (value) => (value === null ? null : Number(value.toFixed(2)));
  return {
    name: entry.name,
    total: entry.total,
    ok: entry.ok,
    fail: entry.fail,
    p50Ms: round(entry.rtts.percentile(50)),
    p95Ms: round(entry.rtts.percentile(95)),
    p99Ms: round(entry.rtts.percentile(99)),
    maxRttMs: entry.rtts.values.length > 0 ? round(entry.maxRttMs) : null,
  };
}

function buildSummary(ctx) {
  const baseline = ctx.samples.find((sample) => sample.phase === 'baseline') || null;
  const final = ctx.samples.find((sample) => sample.phase === 'final') || null;
  const loadSamples = ctx.samples.filter((sample) => sample.phase === 'load' || sample.phase === 'drain');
  const allSamples = ctx.samples;

  const maxOf = (samples, field) => {
    let value = null;
    for (const sample of samples) {
      if (typeof sample[field] === 'number' && (value === null || sample[field] > value)) {
        value = sample[field];
      }
    }
    return value;
  };

  const scenarios = [...ctx.scenarios.values()].map(summarizeScenario);
  const log = scanLog(ctx);
  const failures = [];
  const warnings = [];

  if (ctx.fatalError) failures.push(`harness error: ${ctx.fatalError}`);
  if (ctx.earlyExit) {
    failures.push(`gateway exited during the load: code=${ctx.earlyExit.code} signal=${ctx.earlyExit.signal}`);
  }
  if (ctx.exitInfo && !ctx.exitInfo.expected && !ctx.stopRequested) {
    failures.push(`gateway exited during the run: code=${ctx.exitInfo.code} signal=${ctx.exitInfo.signal}`);
  }
  if (ctx.workerStopTimeout) failures.push('client workers did not stop within 15s after the load ended');
  for (const entry of scenarios) {
    if (entry.fail > 0) failures.push(`${entry.name}: ${entry.fail}/${entry.total} failed`);
  }
  if (ctx.loopErrors.length > 0) {
    failures.push(`worker loop errors: ${ctx.loopErrors.length} (first: ${ctx.loopErrors[0].message})`);
  }
  if (ctx.monitorErrors.length > 0) {
    failures.push(
      `management sampling failed ${ctx.monitorErrors.length} time(s) (first: ${ctx.monitorErrors[0].message})`,
    );
  }
  if (ctx.reloadFailures > 0) failures.push(`config reload failed ${ctx.reloadFailures} time(s)`);
  if (ctx.drain && !ctx.drain.ok) {
    const last = ctx.drain.last;
    failures.push(
      `active connections did not drain within ${ctx.args.drainTimeoutMs}ms ` +
        `(active=${last?.activeTotal}, sse=${last?.activeSse}, ws=${last?.activeWebsocket}, ` +
        `upstreamSse=${last?.upstreamSseActive}, upstreamWs=${last?.upstreamWsActive})`,
    );
  }
  if (ctx.managementChecks) {
    if (!ctx.managementChecks.statusOk) failures.push('management /status was not healthy after the load');
    if (!ctx.managementChecks.trafficOk) failures.push('management /traffic query failed after the load');
  }
  if (ctx.afterStop) {
    if (ctx.afterStop.upstreamSseActive > 0 || ctx.afterStop.upstreamWsActive > 0) {
      failures.push(
        `upstream long connections remained after proxy shutdown ` +
          `(sse=${ctx.afterStop.upstreamSseActive}, ws=${ctx.afterStop.upstreamWsActive})`,
      );
    }
  }
  if (ctx.stopInfo) {
    if (ctx.stopInfo.forcedKill || ctx.stopInfo.timeout) failures.push('gateway did not exit gracefully on SIGTERM');
    if (ctx.stopInfo.code !== 0 || ctx.stopInfo.signal) {
      failures.push(`gateway exit was not clean: code=${ctx.stopInfo.code} signal=${ctx.stopInfo.signal}`);
    }
  }
  if (log.panicLines.length > 0) failures.push(`panic found in upx.log: ${log.panicLines[0]}`);

  const completed = scenarios.reduce((sum, entry) => sum + entry.ok, 0);
  if (completed === 0) failures.push('no client request completed');
  if (!ctx.stopInfo) failures.push('gateway was not stopped cleanly');

  const rssBaseline = baseline?.rssMB ?? null;
  const rssFinal = final?.rssMB ?? null;
  const rssPeak = maxOf(allSamples, 'rssMB');
  const fdsBaseline = baseline?.fds ?? null;
  const fdsFinal = final?.fds ?? null;
  const fdsPeak = maxOf(allSamples, 'fds');

  let rssTrend = null;
  const rssLoadSamples = ctx.samples.filter(
    (sample) => sample.phase === 'load' && typeof sample.rssMB === 'number',
  );
  if (rssLoadSamples.length >= 12 && ctx.args.duration >= 120) {
    const secondHalf = rssLoadSamples.slice(Math.floor(rssLoadSamples.length / 2));
    const start = secondHalf[0];
    const end = secondHalf[secondHalf.length - 1];
    const growth = end.rssMB - start.rssMB;
    rssTrend = {
      fromSec: start.elapsedSec,
      fromMB: start.rssMB,
      toSec: end.elapsedSec,
      toMB: end.rssMB,
      growthMB: Number(growth.toFixed(2)),
    };
    if (growth > Math.max(8, start.rssMB * 0.15)) {
      warnings.push(
        `RSS kept growing in the second half of the run: ${start.rssMB}MB at ${start.elapsedSec}s -> ` +
          `${end.rssMB}MB at ${end.elapsedSec}s`,
      );
    }
  }
  if (fdsBaseline !== null && fdsFinal !== null) {
    const growth = fdsFinal - fdsBaseline;
    if (growth > 64) warnings.push(`fd count grew by ${growth} from baseline (${fdsBaseline} -> ${fdsFinal})`);
  }
  for (const entry of scenarios) {
    if (typeof entry.p95Ms === 'number' && entry.p95Ms > ctx.args.latencyWarnMs && entry.name !== 'http-get-slow') {
      warnings.push(`${entry.name} p95 latency ${entry.p95Ms}ms exceeds ${ctx.args.latencyWarnMs}ms`);
    }
  }
  if (log.panicLines.length === 0 && log.errorCount > 0) {
    warnings.push(`upx.log contains ${log.errorCount} ERROR line(s)`);
  }
  if (log.warnCount > 0) warnings.push(`upx.log contains ${log.warnCount} WARN line(s)`);
  if (ctx.upstream.state.unexpectedErrors > 0) {
    warnings.push(`upstream recorded ${ctx.upstream.state.unexpectedErrors} unexpected error(s)`);
  }
  if (ctx.afterStop && ctx.afterStop.upstreamConnections > 0) {
    warnings.push(`upstream still had ${ctx.afterStop.upstreamConnections} TCP connection(s) after proxy shutdown`);
  }
  if (ctx.managementChecks && ctx.managementChecks.dbExists === false) {
    warnings.push('traffic database file was not created');
  }

  const totalRequests = ctx.samples.length
    ? ctx.samples[ctx.samples.length - 1].requestsTotal
    : null;

  const cpuBaseline = baseline?.cpuSec ?? null;
  const cpuFinal = final?.cpuSec ?? null;
  const requestsBaseline = baseline?.requestsTotal ?? null;
  const requestsFinal = final?.requestsTotal ?? null;
  let cpu = {
    baselineSec: cpuBaseline,
    finalSec: cpuFinal,
    consumedSec: null,
    averageCores: null,
    gatewayRequests: null,
    msPerGatewayRequest: null,
  };
  if (cpuBaseline !== null && cpuFinal !== null) {
    const consumedSec = cpuFinal - cpuBaseline;
    const requestDelta =
      requestsBaseline !== null && requestsFinal !== null ? requestsFinal - requestsBaseline : null;
    cpu = {
      baselineSec: cpuBaseline,
      finalSec: cpuFinal,
      consumedSec: Number(consumedSec.toFixed(3)),
      averageCores:
        ctx.args.duration > 0 ? Number((consumedSec / ctx.args.duration).toFixed(3)) : null,
      gatewayRequests: requestDelta,
      msPerGatewayRequest:
        requestDelta && requestDelta > 0
          ? Number(((consumedSec * 1000) / requestDelta).toFixed(4))
          : null,
    };
  }

  return {
    meta: {
      startedAt: ctx.startedAt.toISOString(),
      finishedAt: new Date().toISOString(),
      durationSec: ctx.args.duration,
      args: { ...ctx.args },
      platform: `${process.platform} ${process.arch}`,
      node: process.version,
      proxyBinary: ctx.args.binary,
      upxVersion: ctx.upxVersion,
      gitHead: ctx.gitHead,
      resultsDir: ctx.resultsDir,
    },
    verdict: { pass: failures.length === 0, failures, warnings },
    scenarios,
    process: {
      rssMB: { baseline: rssBaseline, peak: rssPeak, final: rssFinal },
      fds: { baseline: fdsBaseline, peak: fdsPeak, final: fdsFinal },
      workerStopMs: ctx.workerStopMs,
      rssTrend,
      cpu,
    },
    gauges: {
      peakActiveTotal: maxOf(allSamples, 'activeTotal'),
      peakActiveHttp: maxOf(allSamples, 'activeHttp'),
      peakActiveSse: maxOf(allSamples, 'activeSse'),
      peakActiveWebsocket: maxOf(allSamples, 'activeWebsocket'),
      finalActiveTotal: final?.activeTotal ?? null,
      finalActiveHttp: final?.activeHttp ?? null,
      finalActiveSse: final?.activeSse ?? null,
      finalActiveWebsocket: final?.activeWebsocket ?? null,
      upstreamPeakSse: ctx.upstream.state.ssePeak,
      upstreamPeakWs: ctx.upstream.state.wsPeak,
      upstreamFinalSse: final?.upstreamSseActive ?? null,
      upstreamFinalWs: final?.upstreamWsActive ?? null,
    },
    client: {
      sseCycles: ctx.stats.sseCycles,
      sseEvents: ctx.stats.sseEvents,
      wsSessions: ctx.stats.wsSessions,
      wsMessages: ctx.stats.wsMessages,
    },
    upstream: {
      requests: ctx.upstream.state.requests,
      sseConnections: ctx.upstream.state.sseConnections,
      sseEvents: ctx.upstream.state.sseEvents,
      wsConnections: ctx.upstream.state.wsConnections,
      wsMessages: ctx.upstream.state.wsMessages,
      errors: ctx.upstream.state.errors,
      tcpConnections: ctx.upstream.state.tcpConnections,
      expectedResets: ctx.upstream.state.expectedResets,
      unexpectedErrors: ctx.upstream.state.unexpectedErrors,
      errorsByKind: ctx.upstream.state.errorsByKind,
      errorSamples: ctx.upstream.state.errorSamples,
      downloads: ctx.upstream.state.downloads,
      downloadsAborted: ctx.upstream.state.downloadsAborted,
    },
    retention: {
      proxyRequestsTotal: totalRequests,
      uploadBytesTotal: final?.uploadBytes ?? null,
      downloadBytesTotal: final?.downloadBytes ?? null,
    },
    drain: ctx.drain
      ? { ok: ctx.drain.ok, waitedMs: ctx.drain.waitedMs, last: ctx.drain.last }
      : null,
    management: {
      samples: ctx.samples.length,
      errors: ctx.monitorErrors.length,
      reloads: ctx.reloads,
      reloadFailures: ctx.reloadFailures,
      checks: ctx.managementChecks,
      afterStop: ctx.afterStop,
    },
    exit: ctx.stopInfo || null,
    log: {
      bytes: log.bytes,
      panicLines: log.panicLines,
      errorCount: log.errorCount,
      warnCount: log.warnCount,
      errorSamples: log.errorSamples,
      warnSamples: log.warnSamples,
    },
    errorTotal: ctx.errorTotal,
    errorSamples: ctx.errors,
  };
}

function csvValue(value) {
  if (value === null || value === undefined) return '';
  const text = String(value);
  if (/[",\n]/.test(text)) return `"${text.replace(/"/g, '""')}"`;
  return text;
}

function writeSamplesCsv(ctx) {
  const columns = [
    'phase',
    'elapsedSec',
    'rssMB',
    'fds',
    'cpuSec',
    'activeTotal',
    'activeHttp',
    'activeSse',
    'activeWebsocket',
    'requestsTotal',
    'upstreamSseActive',
    'upstreamWsActive',
    'managementOk',
  ];
  const lines = [columns.join(',')];
  for (const sample of ctx.samples) {
    lines.push(columns.map((column) => csvValue(sample[column])).join(','));
  }
  fs.writeFileSync(path.join(ctx.resultsDir, 'samples.csv'), `${lines.join('\n')}\n`, 'utf8');
}

function markdownTable(headers, rows) {
  const lines = [`| ${headers.join(' | ')} |`, `| ${headers.map(() => '---').join(' | ')} |`];
  for (const row of rows) {
    lines.push(`| ${row.map((cell) => (cell === null || cell === undefined ? '-' : String(cell))).join(' | ')} |`);
  }
  return lines.join('\n');
}

function buildReport(ctx, summary) {
  const verdict = summary.verdict;
  const lines = [];
  lines.push('# 本地稳定性测试报告');
  lines.push('');
  lines.push(`**结论：${verdict.pass ? 'PASS' : 'FAIL'}**`);
  lines.push('');
  lines.push('## 环境与配置');
  lines.push('');
  lines.push(`- 开始时间：${summary.meta.startedAt}`);
  lines.push(`- 结束时间：${summary.meta.finishedAt}`);
  lines.push(`- 压测持续时间：${summary.meta.durationSec}s`);
  lines.push(
    `- 负载并发：HTTP keep-alive=${summary.meta.args.concurrency}, 连接 churn=${summary.meta.args.churn}, ` +
      `HTTP/2 h2c=${summary.meta.args.h2}, SSE=${summary.meta.args.sse}, WebSocket=${summary.meta.args.ws}`,
  );
  lines.push(
    `- 采样间隔：${summary.meta.args.sampleInterval}s；热重载间隔：${summary.meta.args.reloadEvery}s`,
  );
  lines.push(
    `- 被测程序：\`${summary.meta.proxyBinary}\`（${summary.meta.upxVersion || 'unknown'}；git ${summary.meta.gitHead || 'unknown'}）`,
  );
  lines.push(`- 运行环境：${summary.meta.platform}，Node ${summary.meta.node}`);
  lines.push(`- 结果目录：\`${summary.meta.resultsDir}\``);
  lines.push('');
  lines.push('## 客户端负载');
  lines.push('');
  lines.push(
    markdownTable(
      ['场景', '请求/消息数', '成功', '失败', 'p50 (ms)', 'p95 (ms)', 'p99 (ms)', '最大 (ms)'],
      summary.scenarios.map((entry) => [
        entry.name,
        entry.total,
        entry.ok,
        entry.fail,
        entry.p50Ms,
        entry.p95Ms,
        entry.p99Ms,
        entry.maxRttMs,
      ]),
    ),
  );
  lines.push('');
  lines.push(
    '说明：HTTP / HTTP2 场景延迟为一次完整请求耗时（含响应体）；SSE 场景延迟为连接建立到首个事件的时间；' +
      'WebSocket 延迟为一次 echo 往返时间；`ws-session` 按连接周期统计。',
  );
  lines.push('');
  lines.push('## 资源与连接');
  lines.push('');
  lines.push(
    markdownTable(
      ['指标', '基线', '峰值', '结束'],
      [
        [
          '进程 RSS (MB)',
          summary.process.rssMB.baseline,
          summary.process.rssMB.peak,
          summary.process.rssMB.final,
        ],
        [
          '进程 fd 数',
          summary.process.fds.baseline,
          summary.process.fds.peak,
          summary.process.fds.final,
        ],
        [
          '活跃请求 total',
          0,
          summary.gauges.peakActiveTotal,
          summary.gauges.finalActiveTotal,
        ],
        [
          '活跃 HTTP',
          0,
          summary.gauges.peakActiveHttp,
          summary.gauges.finalActiveHttp,
        ],
        [
          '活跃 SSE',
          0,
          summary.gauges.peakActiveSse,
          summary.gauges.finalActiveSse,
        ],
        [
          '活跃 WebSocket',
          0,
          summary.gauges.peakActiveWebsocket,
          summary.gauges.finalActiveWebsocket,
        ],
        ['上游端活跃 SSE', '-', summary.gauges.upstreamPeakSse, summary.gauges.upstreamFinalSse],
        ['上游端活跃 WS', '-', summary.gauges.upstreamPeakWs, summary.gauges.upstreamFinalWs],
      ],
    ),
  );
  lines.push('');
  lines.push(`- 客户端收到 SSE 事件：${summary.client.sseEvents}（${summary.client.sseCycles} 个连接周期）；上游发送 ${summary.upstream.sseEvents}`);
  lines.push(`- 客户端 WebSocket echo：${summary.client.wsMessages} 条（${summary.client.wsSessions} 个连接周期）；上游回显 ${summary.upstream.wsMessages} 条`);
  if (summary.upstream.errors > 0) {
    const kinds = Object.entries(summary.upstream.errorsByKind)
      .map(([kind, count]) => `${kind}=${count}`)
      .join(', ');
    lines.push(
      `- 上游侧错误：预期连接重置 ${summary.upstream.expectedResets}（SSE 流被取消时产生），` +
        `其他 ${summary.upstream.unexpectedErrors}（${kinds}）`,
    );
  }
  lines.push(`- 网关累计请求数：${summary.retention.proxyRequestsTotal ?? '-'}`);
  lines.push(
    `- 上游端接受的 TCP 连接数：${summary.upstream.tcpConnections}` +
      (summary.retention.proxyRequestsTotal
        ? `（平均每 ${(summary.retention.proxyRequestsTotal / Math.max(1, summary.upstream.tcpConnections)).toFixed(1)} 个上游请求复用 1 条连接）`
        : ''),
  );
  lines.push(`- 负载停止后 worker 收尾耗时：${summary.process.workerStopMs ?? '-'}ms`);
  if (summary.process.rssTrend) {
    const trend = summary.process.rssTrend;
    lines.push(
      `- RSS 趋势（负载后半段）：${trend.fromMB}MB@${trend.fromSec}s → ${trend.toMB}MB@${trend.toSec}s` +
        `（${trend.growthMB >= 0 ? '+' : ''}${trend.growthMB}MB）`,
    );
  }
  if (summary.process.cpu && summary.process.cpu.consumedSec !== null) {
    const cpu = summary.process.cpu;
    lines.push(
      `- 进程 CPU 时间：${cpu.baselineSec}s → ${cpu.finalSec}s（消耗 ${cpu.consumedSec}s，` +
        `平均 ${cpu.averageCores} 核）；每网关请求 ${cpu.msPerGatewayRequest ?? '-'} ms`,
    );
  }
  lines.push('');
  lines.push('## 管理面与生命周期');
  lines.push('');
  lines.push(`- 管理面采样 ${summary.management.samples} 次，失败 ${summary.management.errors} 次`);
  lines.push(`- 压测期间配置热重载 ${summary.management.reloads} 次，失败 ${summary.management.reloadFailures} 次`);
  if (summary.management.checks) {
    lines.push(
      `- 负载后 /status：${summary.management.checks.statusOk ? '正常' : '失败'}；` +
        `/traffic 查询：${summary.management.checks.trafficOk ? '正常' : '失败'}；` +
        `流量数据库（含 WAL）：${summary.management.checks.dbExists ? `${summary.management.checks.dbSizeBytes} bytes` : '缺失'}`,
    );
  }
  if (summary.drain) {
    lines.push(
      `- 活跃连接归零：${summary.drain.ok ? `是（等待 ${summary.drain.waitedMs}ms）` : '否（超时）'}`,
    );
  }
  if (summary.exit) {
    lines.push(
      `- SIGTERM 退出：code=${summary.exit.code} signal=${summary.exit.signal}` +
        `${summary.exit.forcedKill ? '（疑似超时，已强制杀死）' : summary.exit.expected ? '（正常）' : '（非预期）'}`,
    );
  }
  if (summary.management.afterStop) {
    lines.push(
      `- 网关停止后上游端：SSE=${summary.management.afterStop.upstreamSseActive}, ` +
        `WS=${summary.management.afterStop.upstreamWsActive}, TCP=${summary.management.afterStop.upstreamConnections}`,
    );
  }
  lines.push('');
  lines.push('## 日志');
  lines.push('');
  lines.push(
    `- \`upx.log\` 大小 ${summary.log.bytes} bytes；panic 行 ${summary.log.panicLines.length}；` +
      `ERROR 行 ${summary.log.errorCount}；WARN 行 ${summary.log.warnCount}`,
  );
  if (summary.log.errorSamples.length > 0) {
    lines.push('');
    lines.push('ERROR 示例：');
    lines.push('');
    lines.push('```text');
    for (const line of summary.log.errorSamples) lines.push(line);
    lines.push('```');
  }
  if (summary.log.warnSamples.length > 0) {
    lines.push('');
    lines.push('WARN 示例：');
    lines.push('');
    lines.push('```text');
    for (const line of summary.log.warnSamples) lines.push(line);
    lines.push('```');
  }
  lines.push('');
  lines.push('## 失败详情');
  lines.push('');
  if (verdict.failures.length === 0) {
    lines.push('无。');
  } else {
    for (const failure of verdict.failures) lines.push(`- ${failure}`);
  }
  lines.push('');
  lines.push('## 警告');
  lines.push('');
  if (verdict.warnings.length === 0) {
    lines.push('无。');
  } else {
    for (const warning of verdict.warnings) lines.push(`- ${warning}`);
  }
  if (summary.errorSamples.length > 0) {
    lines.push('');
    lines.push('## 错误采样');
    lines.push('');
    lines.push('```text');
    for (const error of summary.errorSamples) {
      lines.push(`[${error.atSec}s] ${error.scope}: ${error.message}`);
    }
    lines.push('```');
  }
  lines.push('');
  lines.push('## 原始数据');
  lines.push('');
  lines.push('- `summary.json`：完整结构化结果');
  lines.push('- `samples.csv`：每次采样的 RSS / fd / 活跃连接 / 请求计数');
  lines.push('- `upx.log`：被测网关日志');
  lines.push('- `config.toml`：本次测试使用的网关配置');
  lines.push('');
  return `${lines.join('\n')}\n`;
}

function printSummary(ctx, summary) {
  console.log('');
  console.log(`结果: ${summary.verdict.pass ? 'PASS' : 'FAIL'}`);
  console.log(
    `RSS: baseline=${summary.process.rssMB.baseline}MB peak=${summary.process.rssMB.peak}MB final=${summary.process.rssMB.final}MB; ` +
      `fds: baseline=${summary.process.fds.baseline} peak=${summary.process.fds.peak} final=${summary.process.fds.final}`,
  );
  console.log(
    `活跃连接峰值: total=${summary.gauges.peakActiveTotal} http=${summary.gauges.peakActiveHttp} ` +
      `sse=${summary.gauges.peakActiveSse} ws=${summary.gauges.peakActiveWebsocket}; ` +
      `结束时 total=${summary.gauges.finalActiveTotal}`,
  );
  console.log(`客户端错误数: ${summary.errorTotal}; 报告: ${path.join(ctx.resultsDir, 'report.md')}`);
  for (const failure of summary.verdict.failures) console.log(`  失败: ${failure}`);
  for (const warning of summary.verdict.warnings) console.log(`  警告: ${warning}`);
}

async function shutdownLeftoverChild(ctx) {
  if (!ctx.child || ctx.childExited) return;
  ctx.stopRequested = true;
  try {
    ctx.child.kill('SIGTERM');
  } catch {
    // ignore
  }
  await Promise.race([ctx.exitPromise, sleep(3000)]);
  if (!ctx.childExited) {
    try {
      ctx.child.kill('SIGKILL');
    } catch {
      // ignore
    }
    await Promise.race([ctx.exitPromise, sleep(1000)]);
  }
}

async function main() {
  let ctx = null;
  try {
    const args = parseCli(process.argv.slice(2));
    ctx = prepareContext(args);
    console.log(`结果目录: ${ctx.resultsDir}`);
    await startUpstream(ctx);
    console.log(`上游测试服务: 127.0.0.1:${ctx.upstreamPort}`);
    await startProxy(ctx);

    await collectSample(ctx, 'baseline');
    await runLoad(ctx);

    ctx.stopInfo = await stopProxy(ctx);
    await checkpointAfterStop(ctx);
    await closeUpstream(ctx);
    ctx.upstream = ctx.upstream || null;

    const summary = buildSummary(ctx);
    fs.writeFileSync(path.join(ctx.resultsDir, 'summary.json'), `${JSON.stringify(summary, null, 2)}\n`, 'utf8');
    writeSamplesCsv(ctx);
    fs.writeFileSync(path.join(ctx.resultsDir, 'report.md'), buildReport(ctx, summary), 'utf8');
    printSummary(ctx, summary);
    return summary.verdict.pass ? 0 : 1;
  } catch (error) {
    console.error(`稳定性测试执行出错: ${error?.stack || error}`);
    if (ctx) {
      try {
        fs.writeFileSync(
          path.join(ctx.resultsDir, 'error.txt'),
          `${new Date().toISOString()}\n${error?.stack || error}\n`,
          'utf8',
        );
      } catch {
        // ignore
      }
      await shutdownLeftoverChild(ctx);
      try {
        await closeUpstream(ctx);
      } catch {
        // ignore
      }
    }
    return 2;
  } finally {
    if (ctx && !ctx.args.keepRuntime) {
      try {
        fs.rmSync(ctx.runtimeDir, { recursive: true, force: true });
      } catch {
        // ignore
      }
    } else if (ctx) {
      console.log(`保留临时运行目录: ${ctx.runtimeDir}`);
    }
  }
}

main()
  .then((code) => {
    process.exitCode = code;
  })
  .catch((error) => {
    console.error(error);
    process.exitCode = 2;
  });
