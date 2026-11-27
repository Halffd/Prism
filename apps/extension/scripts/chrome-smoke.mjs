#!/usr/bin/env node
/**
 * Chrome smoke test.
 *
 * Loads the built extension into Chromium with --load-extension and a
 * dedicated profile, then walks the extension's own pages over the
 * Chrome DevTools Protocol:
 *
 *   1. Chromium starts and the debug port answers
 *   2. the manifest is accepted (no "could not load extension" error)
 *   3. the service worker registers and stays alive
 *   4. the popup page renders its root
 *   5. the settings page renders its root
 *   6. the standalone chat page renders its root
 *   7. no script errors reach the browser log
 *
 * Mirrors scripts/firefox-smoke.mjs, which covers the Firefox-specific
 * path (BiDi, gecko add-on signing).
 */

import { spawn, execSync } from 'node:child_process';
import { mkdirSync, mkdtempSync, existsSync, rmSync } from 'node:fs';
import { readFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { resolve, join } from 'node:path';
import WebSocket from 'ws';

const EXT_DIR = resolve(process.argv[2] ?? 'dist/apps/extension');
// Prefer the real Chromium binary over the /usr/bin wrapper: the wrapper
// exists on Arch to read flags.conf, but under `spawn` with a captured
// stdio it can stall before the real binary starts.
const CHROME_BIN =
  process.env.CHROME_BIN ??
  (existsSync('/usr/lib/chromium/chromium') ? '/usr/lib/chromium/chromium' : '/usr/bin/chromium');
const PORT = Number(process.env.CHROME_SMOKE_PORT ?? 9222);
const PROFILE_DIR = process.env.CHROME_SMOKE_PROFILE ?? mkdtempSync(join(tmpdir(), 'prism-chrome-'));
const TARGET_TIMEOUT_MS = Number(process.env.CHROME_SMOKE_TIMEOUT_MS ?? 45000);

if (!existsSync(join(EXT_DIR, 'manifest.json'))) {
  console.error(`no manifest.json under ${EXT_DIR}`);
  process.exit(1);
}

const results = [];
const record = (name, ok, detail = '') => {
  results.push({ name, ok, detail });
  const mark = ok ? '✓' : '✗';
  console.log(`${mark} ${name}${detail ? ` — ${detail}` : ''}`);
};

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

/** Raw CDP client over the debug port's WebSocket. */
class CdpClient {
  constructor(url) {
    this.ws = new WebSocket(url);
    this.nextId = 1;
    this.pending = new Map();
    this.listeners = new Map();
    this.ws.on('message', (raw) => {
      const msg = JSON.parse(raw.toString());
      if (msg.id !== undefined && this.pending.has(msg.id)) {
        const { resolve: res, reject } = this.pending.get(msg.id);
        this.pending.delete(msg.id);
        if (msg.error) reject(new Error(msg.error.message));
        else res(msg.result);
        return;
      }
      const handlers = this.listeners.get(msg.method);
      if (handlers) for (const h of handlers) h(msg.params);
    });
  }

  get ready() {
    if (!this.#ready) {
      this.#ready = new Promise((res, rej) => {
        this.ws.once('open', res);
        this.ws.once('error', rej);
      });
    }
    return this.#ready;
  }

  #ready = null;

  send(method, params = {}) {
    const id = this.nextId++;
    const payload = JSON.stringify({ id, method, params });
    return new Promise((res, rej) => {
      this.pending.set(id, { resolve: res, reject: rej });
      this.ws.send(payload);
    });
  }

  on(method, handler) {
    if (!this.listeners.has(method)) this.listeners.set(method, []);
    this.listeners.get(method).push(handler);
  }

  close() {
    this.ws.close();
  }
}

/** Fetch the CDP page-target list from the JSON endpoint. */
async function listTargets() {
  const res = await fetch(`http://127.0.0.1:${PORT}/json/list`);
  return res.json();
}

/** Attach to a page target by id. Optional `webSocketUrl` for targets
 *  that expose one. */
async function attach(targetId, webSocketUrl) {
  const client = new CdpClient(webSocketUrl ?? `ws://127.0.0.1:${PORT}/devtools/page/${targetId}`);
  await client.ready;
  return client;
}

/** Wait until a target of the given type and url fragment appears. */
async function waitForTarget({ type, urlFragment }, timeoutMs = TARGET_TIMEOUT_MS) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    const targets = await listTargets();
    const hit = targets.find(
      (t) => t.type === type && t.url.includes(urlFragment),
    );
    if (hit) return hit;
    await sleep(250);
  }
  return null;
}

/** Wait for a WebSocket at the page endpoint to accept connections. */
async function connectToTarget(targetId) {
  const deadline = Date.now() + TARGET_TIMEOUT_MS;
  let lastError;
  while (Date.now() < deadline) {
    try {
      const client = new CdpClient(`ws://127.0.0.1:${PORT}/devtools/page/${targetId}`);
      await client.ready;
      return client;
    } catch (error) {
      lastError = error;
      await sleep(250);
    }
  }
  throw lastError ?? new Error('target never accepted a connection');
}

/** Collect console/exception messages from a page session. */
function collectPageErrors(client) {
  const errors = [];
  client.on('Runtime.exceptionThrown', (params) => {
    const desc = params.exceptionDetails?.exception?.description
      ?? params.exceptionDetails?.text
      ?? 'unknown exception';
    errors.push(desc);
  });
  client.on('Log.entryAdded', (params) => {
    const entry = params.entry;
    if (entry?.level === 'error') errors.push(entry.text ?? 'unknown error');
  });
  return errors;
}

const serviceWorkerTarget = null;
let chrome = null;
const browserLog = '';

try {
  record('chrome binary found', existsSync(CHROME_BIN), CHROME_BIN);

  mkdirSync(PROFILE_DIR, { recursive: true });
  // --single-process --no-zygote removes the renderer spawn path, which
  // fails on this host: renderer children die with EPIPE on their
  // bootstrap pipe, so the DevTools socket never finishes binding.
  // Normal multi-process Chromium is preferred when it works; force it
  // back with CHROME_SMOKE_SINGLE_PROCESS=0.
  const singleProcess = process.env.CHROME_SMOKE_SINGLE_PROCESS !== '0';
  const args = [
    '--headless=new',
    `--remote-debugging-port=${PORT}`,
    `--user-data-dir=${PROFILE_DIR}`,
    `--load-extension=${EXT_DIR}`,
    '--noerrdialogs',
    '--no-first-run',
    ...(singleProcess ? ['--no-sandbox', '--disable-gpu', '--single-process', '--no-zygote'] : []),
    'about:blank',
  ];
  chrome = spawn(CHROME_BIN, args, { stdio: ['ignore', 'pipe', 'pipe'] });
  chrome.stdout.on('data', () => {});
  chrome.stderr.on('data', () => {});

  // 1. debug port answers
  const portOk = await (async () => {
    const deadline = Date.now() + TARGET_TIMEOUT_MS;
    while (Date.now() < deadline) {
      try {
        const targets = await listTargets();
        if (Array.isArray(targets)) return true;
      } catch {}
      await sleep(300);
    }
    return false;
  })();
  record('chrome debug port answers', portOk, `port ${PORT}`);
  if (!portOk) throw new Error('debug port never answered');

  // 2. the extension loads: Chromium reports loaded extensions on the
  //    /json/list target set. A manifest that fails to parse produces
  //    no chrome-extension:// target at all, so its absence is the
  //    signal. The background entry is reported as `service_worker`
  //    once Chromium has spun up the MV3 worker, and as
  //    `background_page` before that (or on builds that still publish
  //    the legacy type) — both prove the extension loaded.
  const extTarget = await waitForTarget({
    type: 'background_page',
    urlFragment: 'chrome-extension://',
  }, TARGET_TIMEOUT_MS)
    ?? await waitForTarget({
      type: 'service_worker',
      urlFragment: 'chrome-extension://',
    }, TARGET_TIMEOUT_MS);
  record(
    'extension loaded (background target exists)',
    Boolean(extTarget),
    extTarget?.url ?? 'no chrome-extension:// target',
  );

  // 3. service worker stays alive: it answers a Runtime.evaluate.
  let swErrors = [];
  let swAlive = false;
  if (extTarget) {
    const sw = await connectToTarget(extTarget.id);
    swErrors = collectPageErrors(sw);
    await sw.send('Runtime.enable');
    await sw.send('Log.enable');
    const probe = await sw
      .send('Runtime.evaluate', {
        expression: 'typeof chrome !== "undefined" && !!chrome.runtime && !!chrome.runtime.id',
        returnByValue: true,
      })
      .catch(() => null);
    swAlive = Boolean(probe?.result?.value);
    record('service worker evaluated runtime probe', swAlive, String(swAlive));
    sw.close();
  }

  // 4-6. popup / settings / chat render their roots.
  const manifest = JSON.parse(await readFile(join(EXT_DIR, 'manifest.json'), 'utf8'));
  const pages = [
    { name: 'popup page renders', file: manifest.action?.default_popup ?? 'index.html', root: '#root' },
    { name: 'settings page renders', file: manifest.options_ui?.page ?? 'settings.html', root: '#root' },
    { name: 'chat page renders', file: 'chat.html', root: '#chatApp' },
  ];

  for (const page of pages) {
    const extHost = extTarget ? new URL(extTarget.url).host : '';
    const url = `chrome-extension://${extHost}/${page.file}`;
    const targets = await listTargets();
    let pageTarget = targets.find((t) => t.type === 'page' && t.url === url);
    if (pageTarget) {
      pageTarget = await attach(pageTarget.id);
    }
    if (!pageTarget) {
      // Open it by driving a plain page target over CDP: Page.navigate
      // to the extension URL. chromedriver-style tab APIs are not needed,
      // and this works whether the background context exposes the MV2
      // or MV3 surface.
      const all = await listTargets();
      const blank = all.find((t) => t.type === 'page');
      if (!blank) {
        record(page.name, false, 'no page target to navigate');
        continue;
      }
      const nav = await attach(blank.id);
      await nav.send('Page.enable');
      await nav
        .send('Page.navigate', { url })
        .catch((e) => {
          record(page.name, false, `navigate failed: ${e.message}`);
        });
      pageTarget = nav;
    }

    const client = pageTarget;
    const pageErrors = collectPageErrors(client);
    await client.send('Runtime.enable');
    await client.send('Log.enable');
    const deadline = Date.now() + TARGET_TIMEOUT_MS;
    let rendered = null;
    while (Date.now() < deadline) {
      const evalRes = await client
        .send('Runtime.evaluate', {
          expression: `(() => {
            const el = document.querySelector('${page.root}');
            if (!el) return null;
            return { bytes: el.innerHTML.length, text: el.textContent.length };
          })()`,
          returnByValue: true,
        })
        .catch(() => null);
      const value = evalRes?.result?.value;
      if (value && typeof value === 'object' && value.bytes > 0) {
        rendered = value;
        break;
      }
      await sleep(300);
    }
    record(
      page.name,
      Boolean(rendered),
      rendered ? `${page.root} rendered (${rendered.bytes} bytes)` : `${page.root} never populated`,
    );
    swErrors = [...swErrors, ...pageErrors];
    client.close();
  }

  // 7. no script errors across every page we touched.
  record('no script errors in the browser log', swErrors.length === 0, swErrors.slice(0, 3).join(' | '));
} catch (error) {
  record('smoke test ran', false, String(error));
} finally {
  if (chrome) {
    // Kill the whole tree: killing only the wrapper pid leaves the
    // zygotes, gpu-process and renderers running, and enough leaked
    // browsers exhaust the host and stop the port from ever binding.
    try {
      execSync(`pkill -9 -P ${chrome.pid}`, { stdio: 'ignore' });
    } catch {}
    try {
      execSync(`kill -9 ${chrome.pid}`, { stdio: 'ignore' });
    } catch {}
    try {
      execSync('pkill -9 -f "/usr/lib/chromium/chromium"', { stdio: 'ignore' });
    } catch {}
  }
  try {
    rmSync(PROFILE_DIR, { recursive: true, force: true });
  } catch {}
}

const failed = results.filter((r) => !r.ok);
console.log(`\n${results.length - failed.length}/${results.length} checks passed`);
if (failed.length > 0) {
  console.error(`\n${failed.length} check(s) failed:`);
  for (const f of failed) console.error(`  ✗ ${f.name}${f.detail ? ` — ${f.detail}` : ''}`);
}
process.exit(failed.length === 0 ? 0 : 1);