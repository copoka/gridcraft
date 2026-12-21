// Headless Chromium acceptance for the GridCraft browser room: three pages of one `?room=` driven
// over the Chrome DevTools Protocol with Node's built-in WebSocket and fetch (no npm packages).
// Usage: node room_acceptance.mjs <base-url> <relay-ws-url> <room> <editor-token> <editor2-token> <viewer-token>
import { spawn, spawnSync } from 'node:child_process';
import { mkdtempSync, readdirSync, readFileSync, rmSync, statSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

const [baseUrl, relayUrl, room, tokenA, tokenB, tokenV] = process.argv.slice(2);
if (!baseUrl || !relayUrl || !room || !tokenA || !tokenB || !tokenV) {
  console.error('usage: room_acceptance.mjs <base-url> <relay-ws-url> <room> <editor-token> <editor2-token> <viewer-token>');
  process.exit(2);
}
const chromeBin = process.env.CHROME_BIN || 'google-chrome';
const debugPort = Number(process.env.CRAFT_CHROME_PORT || 9333);
const chromeDir = mkdtempSync(join(tmpdir(), 'gridcraft-room-chrome-'));
const downloadDir = join(chromeDir, 'downloads');
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
const log = (...args) => console.log('[room-acceptance]', ...args);

async function waitFor(description, fn, timeoutMs = 40000) {
  const deadline = Date.now() + timeoutMs;
  let last;
  while (Date.now() < deadline) {
    try {
      last = await fn();
      if (last) return last;
    } catch (error) {
      last = error;
    }
    await sleep(200);
  }
  throw new Error(`timed out waiting for ${description} (last: ${last})`);
}

class Cdp {
  constructor(ws) {
    this.ws = ws;
    this.next = 1;
    this.pending = new Map();
    ws.addEventListener('message', (event) => {
      const message = JSON.parse(event.data);
      const entry = this.pending.get(message.id);
      if (!entry) return;
      this.pending.delete(message.id);
      if (message.error) entry.reject(new Error(`${entry.method}: ${message.error.message}`));
      else entry.resolve(message.result);
    });
  }
  send(method, params = {}) {
    const id = this.next++;
    return new Promise((resolve, reject) => {
      this.pending.set(id, { resolve, reject, method });
      this.ws.send(JSON.stringify({ id, method, params }));
    });
  }
  async eval(expression) {
    const result = await this.send('Runtime.evaluate', { expression, awaitPromise: true, returnByValue: true });
    if (result.exceptionDetails) throw new Error(`page error: ${result.exceptionDetails.exception?.description || result.exceptionDetails.text}`);
    return result.result.value;
  }
  close() {
    try { this.ws.close(); } catch {}
  }
}

async function openPage(name, url) {
  const target = await (await fetch(`http://127.0.0.1:${debugPort}/json/new?about:blank`, { method: 'PUT' })).json();
  const ws = new WebSocket(target.webSocketDebuggerUrl);
  await new Promise((resolve, reject) => {
    ws.addEventListener('open', resolve, { once: true });
    ws.addEventListener('error', () => reject(new Error(`page ${name}: CDP socket failed`)), { once: true });
  });
  const cdp = new Cdp(ws);
  await cdp.send('Page.enable');
  await cdp.send('Runtime.enable');
  await cdp.send('Page.setDownloadBehavior', { behavior: 'allow', downloadPath: downloadDir }).catch(() => {});
  await cdp.send('Page.navigate', { url });
  await waitFor(`${name} to start`, async () => {
    const state = await cdp.eval(`({ ready: typeof window.gridcraft !== 'undefined',
      loading: document.getElementById('gridcraft_loading') ? document.getElementById('gridcraft_loading').innerText : '' })`);
    if (state.loading && state.loading.includes('failed to start')) throw new Error(`${name} failed to start: ${state.loading}`);
    return state.ready;
  }, 90000);
  cdp.name = name;
  return cdp;
}

const call = (page, kind, method, params = {}) => page.eval(`(async () => { try { return { ok: true, value: await window.gridcraft.${kind}(${JSON.stringify(method)}, ${JSON.stringify(params)}) }; }
  catch (e) { return { ok: false, error: String((e && e.message) || e) }; } })()`);
const execute = (page, command, params) => call(page, 'execute', command, params);
const request = (page, method, params) => call(page, 'request', method, params);
const inspect = async (page) => { const reply = await request(page, 'collab.inspect', {}); return reply.ok ? reply.value : null; };
const cell = async (page, address) => {
  const reply = await execute(page, 'cell.get', { cell: address });
  if (!reply.ok) throw new Error(`cell.get ${address}: ${reply.error}`);
  return reply.value;
};
const pageUrl = (token, display) => `${baseUrl}?${new URLSearchParams({ room, relay: relayUrl, token, name: display, webgl: '' })}`;

const chrome = spawn(chromeBin, [
  '--headless=new', '--no-sandbox', '--disable-dev-shm-usage', '--use-gl=angle', '--use-angle=swiftshader',
  '--enable-unsafe-swiftshader', '--ignore-gpu-blocklist', '--window-size=1280,900',
  `--remote-debugging-port=${debugPort}`, `--user-data-dir=${join(chromeDir, 'profile')}`, 'about:blank',
], { stdio: ['ignore', 'ignore', 'pipe'] });
chrome.stderr.on('data', () => {});

try {
  await waitFor('Chrome DevTools', async () => (await fetch(`http://127.0.0.1:${debugPort}/json/version`)).ok, 20000);
  const joined = (view) => view && view.connected && view.inRoom && view.document === room;
  const ann = await openPage('ann', pageUrl(tokenA, 'ann'));
  await waitFor('ann joined as editor', async () => { const view = await inspect(ann); return joined(view) && view.access === 'edit'; });
  const bob = await openPage('bob', pageUrl(tokenB, 'bob'));
  await waitFor('bob joined as editor', async () => { const view = await inspect(bob); return joined(view) && view.access === 'edit'; });
  log('ann and bob joined the room as editors');

  const writeA = await execute(ann, 'cell.set', { cell: 'A1', input: '2' });
  if (!writeA.ok) throw new Error(`ann could not write A1: ${writeA.error}`);
  await waitFor('bob sees A1 = 2', async () => (await cell(bob, 'A1')).value === 2);
  const writeB = await execute(bob, 'cell.set', { cell: 'B1', input: '=A1*2' });
  if (!writeB.ok) throw new Error(`bob could not write B1: ${writeB.error}`);
  await waitFor('ann sees B1 = 4', async () => (await cell(ann, 'B1')).value === 4);
  const writeHello = await execute(ann, 'cell.set', { cell: 'C1', input: 'hello' });
  if (!writeHello.ok) throw new Error(`ann could not write C1: ${writeHello.error}`);
  await waitFor('bob sees C1 = hello', async () => (await cell(bob, 'C1')).text === 'hello');
  log('edits converged: A1=2, B1==A1*2 -> 4, C1=hello');

  const names = async (page) => new Set(((await inspect(page))?.participants || []).map((peer) => peer.name));
  await waitFor('presence lists ann and bob', async () => { const set = await names(ann); return set.has('ann') && set.has('bob'); });
  log('presence lists ann and bob');

  const viewer = await openPage('vic', pageUrl(tokenV, 'vic'));
  await waitFor('viewer joined read-only', async () => { const view = await inspect(viewer); return joined(view) && view.access === 'view' && view.canEdit === false; });
  await waitFor('viewer sees A1 = 2', async () => (await cell(viewer, 'A1')).value === 2);
  const refused = await execute(viewer, 'cell.set', { cell: 'D1', input: '99' });
  if (refused.ok) throw new Error('viewer write was accepted');
  if (!/view|edit/i.test(refused.error)) throw new Error(`viewer refusal was not the read-only gate: ${refused.error}`);
  await sleep(600);
  const leftover = await cell(ann, 'D1');
  if (leftover.value === 99 || leftover.text === '99') throw new Error('viewer edit reached the room');
  log(`viewer edit refused: ${refused.error}`);
  await waitFor('viewer appears in the roster', async () => { const set = await names(viewer); return set.has('ann') && set.has('bob') && set.has('vic'); });
  log('presence lists ann, bob and vic on the viewer page');

  // Save As goes through Services::download, which commits the room replica (Replica::commit).
  await bob.send('Page.setDownloadBehavior', { behavior: 'allow', downloadPath: downloadDir });
  const save = await request(bob, 'ui.dialog', { name: 'saveAs', saveAs: true });
  if (!save.ok) throw new Error(`Save As failed: ${save.error}`);
  const downloaded = await waitFor('the committed .xlsx download', async () => {
    for (const name of readdirSync(downloadDir).filter((name) => name.endsWith('.xlsx'))) {
      if (statSync(join(downloadDir, name)).size > 0) return join(downloadDir, name);
    }
    return null;
  }, 30000);
  const commit = readFileSync(downloaded);
  if (commit[0] !== 0x50 || commit[1] !== 0x4b) throw new Error('the commit is not an xlsx (zip) file');
  const check = spawnSync('python3', ['-c', `import sys, zipfile
z = zipfile.ZipFile(sys.argv[1])
xml = "".join(z.read(n).decode("utf-8", "ignore") for n in z.namelist() if n.endswith(".xml"))
assert "A1*2" in xml, "formula B1 missing"
assert "hello" in xml, "cell C1 missing"
assert ">2<" in xml, "cell A1 missing"
print("xlsx ok", len(z.namelist()))`, downloaded], { encoding: 'utf-8' });
  if (check.status !== 0) throw new Error(`the committed workbook did not verify: ${check.stderr || check.stdout}`);
  log(`commit downloaded (${commit.length} bytes) and verified: ${check.stdout.trim()}`);
  for (const page of [ann, bob, viewer]) page.close();
  log('PASS');
} finally {
  chrome.kill('SIGTERM');
  await sleep(500);
  try { chrome.kill('SIGKILL'); } catch {}
  rmSync(chromeDir, { recursive: true, force: true });
}
