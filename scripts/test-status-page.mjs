// Run with Node.js 22+ and Chrome installed. Override CHROME_PATH when needed.
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const root = fileURLToPath(new URL('../', import.meta.url));
const html = await readFile(path.join(root, 'plugins/status-page/index.html'), 'utf8');
const profile = await mkdtemp(path.join(os.tmpdir(), 'upx-status-test-'));
const chromePath = process.env.CHROME_PATH || (process.platform === 'darwin'
  ? '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome' : 'google-chrome');
let offline = false;
let persistence = true;
let empty = false;
const server = http.createServer((request, response) => {
  const url = new URL(request.url, 'http://localhost');
  if (!url.pathname.includes('/api/')) {
    response.writeHead(200, { 'Content-Type': 'text/html; charset=utf-8' }).end(html);
    return;
  }
  if (url.pathname.endsWith('/live')) {
    response.writeHead(offline ? 503 : 200, { 'Content-Type': 'application/json' });
    response.end(JSON.stringify({ version: '0.2.0', uptime_secs: 93784,
      upload_bytes_total: 385875968, download_bytes_total: 12670153523,
      requests_total: 148392, requests_per_sec: 12.4,
      active_connections: 24, active_http: 18, active_sse: 4, active_websocket: 2 }));
    return;
  }
  const period = url.searchParams.get('period');
  const rows = empty ? [] : [
    { key: period + '.example.com', requests: 98420, upload_bytes: 234881024, download_bytes: 8589934592, total_bytes: 8824815616 },
    { key: 'api.example.com', requests: 32840, upload_bytes: 100663296, download_bytes: 3221225472, total_bytes: 3321888768 },
    { key: 'a-very-long-target-name-for-truncation-checks.example.com', requests: 17132, upload_bytes: 50331648, download_bytes: 858993459, total_bytes: 909325107 },
  ];
  const payload = { period, persistence, truncated: false, report: persistence ? {
    rows, totals: { requests: 148392, upload_bytes: 385875968, download_bytes: 12670153523, total_bytes: 13056029491 },
  } : null };
  setTimeout(() => {
    if (!response.destroyed) response.writeHead(200, { 'Content-Type': 'application/json' }).end(JSON.stringify(payload));
  }, period === 'month' ? 500 : 30);
});
await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
const chrome = spawn(chromePath, ['--headless=new', '--disable-gpu', '--no-first-run',
  '--disable-background-networking', '--disable-extensions', '--disable-sync',
  '--use-mock-keychain', '--password-store=basic',
  '--no-default-browser-check', '--remote-debugging-port=0', `--user-data-dir=${profile}`, 'about:blank'],
{ stdio: ['ignore', 'ignore', 'pipe'] });
let socket;
let chromeOutput = '';
chrome.stderr.on('data', data => { chromeOutput += data; });
let sequence = 0;
const pending = new Map();
const errors = [];
try {
  const endpoint = await new Promise((resolve, reject) => {
    let output = '';
    const timeout = setTimeout(() => reject(new Error('Chrome startup timed out')), 15000);
    chrome.once('error', reject);
    chrome.stderr.on('data', data => {
      output += data;
      const match = output.match(/DevTools listening on (ws:\/\/\S+)/);
      if (match) { clearTimeout(timeout); resolve(match[1]); }
    });
    chrome.once('exit', code => { clearTimeout(timeout); reject(new Error(`Chrome exited ${code}: ${output}`)); });
  });
  console.log('Chrome started, connecting DevTools');
  const debugURL = new URL(endpoint);
  const targets = await (await fetch(`http://${debugURL.host}/json/list`, { signal: AbortSignal.timeout(5000) })).json();
  socket = new WebSocket(targets.find(target => target.type === 'page').webSocketDebuggerUrl);
  await new Promise((resolve, reject) => {
    const timeout = setTimeout(() => reject(new Error('DevTools WebSocket connection timed out')), 5000);
    socket.onopen = () => { clearTimeout(timeout); resolve(); };
    socket.onerror = error => { clearTimeout(timeout); reject(error); };
  });
  console.log('DevTools connected');
  socket.onmessage = event => {
    const data = JSON.parse(event.data);
    if (data.method === 'Runtime.exceptionThrown') errors.push(data.params.exceptionDetails.text);
    if (data.id) {
      const handler = pending.get(data.id);
      pending.delete(data.id);
      if (!handler) return;
      clearTimeout(handler.timeout);
      if (data.error) handler.reject(new Error(JSON.stringify(data.error)));
      else handler.resolve(data.result);
    }
  };
  const send = (method, params = {}) => new Promise((resolve, reject) => {
    const id = ++sequence;
    const timeout = setTimeout(() => { pending.delete(id); reject(new Error(`DevTools timed out for ${method}`)); }, 10000);
    pending.set(id, { resolve, reject, timeout });
    socket.send(JSON.stringify({ id, method, params }));
  });
  const evaluate = async expression => {
    const result = await send('Runtime.evaluate', { expression, returnByValue: true, awaitPromise: true });
    if (result.exceptionDetails) throw new Error(JSON.stringify(result.exceptionDetails));
    return result.result.value;
  };
  const waitFor = expression => evaluate(`new Promise((resolve, reject) => {
    const deadline = Date.now() + 5000;
    const check = () => { if (${expression}) resolve(true);
      else if (Date.now() > deadline) reject(new Error('Condition timed out'));
      else setTimeout(check, 20); }; check(); })`);
  const viewport = (width, height = 1100) => send('Emulation.setDeviceMetricsOverride', {
    width, height, deviceScaleFactor: 1, mobile: false,
  });
  const snapshot = () => evaluate(`(() => {
    const box = selector => { const r = document.querySelector(selector).getBoundingClientRect();
      return { x: r.x, y: r.y, width: r.width, height: r.height }; };
    return { chart: box('#rate-chart'), grid: box('.grid'), kpis: box('.kpis'), traffic: box('.traffic-card'),
      overflow: document.documentElement.scrollWidth > innerWidth,
      bar: box('#bar-http'), state: document.querySelector('#state-text').textContent };
  })()`);
  console.log('Browser', (await send('Browser.getVersion')).product);
  await send('Runtime.enable');
  await viewport(1440);
  await send('Page.navigate', { url: `http://127.0.0.1:${server.address().port}/_upx/status` });
  await waitFor(`document.querySelector('#rows')?.children.length === 3`);
  const initial = await snapshot();
  assert.equal(initial.chart.height, 152);
  assert(initial.bar.width > 0, 'Connection bars must have visible width');
  await evaluate(`window.originalRow = document.querySelector('#rows tr')`);
  await waitFor(`document.querySelector('#rate-chart').getAttribute('aria-label').includes('12.4')`);
  await evaluate('new Promise(resolve => setTimeout(resolve, 6500))');
  assert.deepEqual(await snapshot(), initial, 'Repeated chart draws must preserve geometry');
  await evaluate(`document.querySelector('[data-period="7d"]').click()`);
  await waitFor(`document.querySelector('#traffic-note').textContent.includes('7 天 ·')`);
  assert.equal(await evaluate(`window.originalRow === document.querySelector('#rows tr')`), true);
  await evaluate(`document.querySelector('[data-period="month"]').click(); document.querySelector('[data-period="all"]').click()`);
  await waitFor(`document.querySelector('#traffic-note').textContent.includes('全部 ·')`);
  await evaluate('new Promise(resolve => setTimeout(resolve, 650))');
  assert.equal(await evaluate(`document.querySelector('#rows td.target').textContent`), 'all.example.com');
  assert.equal(await evaluate(`document.querySelectorAll('[aria-pressed="true"]').length`), 1);
  const stable = await snapshot();
  offline = true;
  await waitFor(`document.body.classList.contains('is-offline')`);
  assert.deepEqual((await snapshot()).traffic, stable.traffic, 'Offline notice must preserve section position');
  offline = false;
  await waitFor(`document.body.classList.contains('is-online')`);
  persistence = false;
  await evaluate(`document.querySelector('[data-period="today"]').click()`);
  await waitFor(`document.querySelector('#traffic-note').textContent.includes('未启用')`);
  assert.deepEqual((await snapshot()).traffic, stable.traffic, 'No persistence state must preserve section geometry');
  persistence = true;
  empty = true;
  await evaluate(`document.querySelector('[data-period="7d"]').click()`);
  await waitFor(`document.querySelector('#rows').children.length === 0 && !document.querySelector('#empty').classList.contains('hidden')`);
  assert.deepEqual((await snapshot()).traffic, stable.traffic, 'Empty state must preserve section geometry');
  empty = false;
  await evaluate(`document.querySelector('[data-period="today"]').click()`);
  await waitFor(`document.querySelector('#rows').children.length === 3`);
  for (const width of [1440, 1024, 768, 760, 390, 320]) {
    await viewport(width);
    await evaluate('new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)))');
    const result = await snapshot();
    assert.equal(result.overflow, false, `Page overflow at ${width}px`);
    assert.equal(result.chart.height, 152, `Chart height at ${width}px`);
    assert(result.chart.width > 100);
    assert.equal(await evaluate(`getComputedStyle(document.querySelector('#bar-http')).display`), 'block');
    console.log(`PASS ${width}px layout and chart stability`);
    if (process.env.SCREENSHOT_DIR && [1440, 390].includes(width)) {
      const { data } = await send('Page.captureScreenshot', { format: 'png', captureBeyondViewport: true });
      await writeFile(path.join(process.env.SCREENSHOT_DIR, `status-page-${width}.png`), Buffer.from(data, 'base64'));
    }
  }
  assert.deepEqual(errors, [], 'Page must have no runtime errors');
  console.log('PASS refresh geometry, row reuse, period race, offline recovery, empty state, and disabled persistence');
} catch (error) {
  console.error(chromeOutput);
  throw error;
} finally {
  socket?.close();
  chrome.kill();
  await new Promise(resolve => chrome.exitCode !== null || chrome.signalCode !== null ? resolve() : chrome.once('exit', resolve));
  server.closeAllConnections();
  await new Promise(resolve => server.close(resolve));
  // profile is a verified, fresh mkdtemp directory under the OS temporary directory.
  assert(profile.startsWith(path.join(os.tmpdir(), 'upx-status-test-')));
  await rm(profile, { recursive: true, force: true });
}
