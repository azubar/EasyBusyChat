// Runs the real inline script of ui/frontend/index.html against a fake plugin and checks the
// 0.8.3 page behaviour: pluginUrl / cspSources settings (loader URL, validation, one reload
// when they change after the loader was loaded or when the page was served with other ones)
// and that console output is no longer forwarded to the UI process.
// No network, no remote plugin, no message is ever sent.
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const assert = require('node:assert/strict');
const html = fs.readFileSync(path.join(__dirname, '../ui/frontend/index.html'), 'utf8');
const source = [...html.matchAll(/<script\b[^>]*>([\s\S]*?)<\/script>/g)].map(m => m[1]).join('\n');

const DEFAULT_URL = 'https://chats.easy-busy.cloud/plugin/loader.js?v=20260510';
const DEFAULTS = { lang: 'uk-UA', muted: false, theme: { colors: {} } };

async function setup({ settings, cspReloadRequired = false, session = {} } = {}) {
  let now = 1000000, nextTimer = 0;
  const timers = new Map(), nodes = {}, events = [], renders = [], scripts = [], consoleCalls = [];
  let reloads = 0;
  const config = { companyId: 'company', accessToken: 'synthetic-token', generation: 1 };
  if (settings) config.webPluginSettings = settings;
  if (cspReloadRequired) config.cspReloadRequired = true;
  const location = { href: 'https://tauri.localhost/', hash: '', reload() { reloads++; } };
  const schedule = (fn, delay, repeat) => { const id = ++nextTimer; timers.set(id, { fn, at: now + delay, delay, repeat }); return id; };
  class Event { constructor(type, init) { this.type = type; Object.assign(this, init || {}); } }
  const sessionStore = new Map(Object.entries(session));
  const storage = store => ({ getItem: k => (store.has(k) ? store.get(k) : null), setItem: (k, v) => store.set(k, String(v)), removeItem: k => store.delete(k) });
  const window = {
    location, addEventListener() {}, removeEventListener() {}, dispatchEvent() { return true; },
    localStorage: storage(new Map()), sessionStorage: storage(sessionStore),
    __TAURI__: { core: { async invoke(command, args) {
      if (command === 'get_config') return JSON.parse(JSON.stringify(config));
      if (command === 'on_webview_message') events.push(JSON.parse(args.payload));
    } } },
    unmountChatsApp() {},
    renderChatsApp(id, props) { renders.push(props); },
  };
  window.chatsPluginApi = { apiVersion: 1, views: ['workspace', 'conversation'] };
  window.chatsPluginReady = Promise.resolve(window.chatsPluginApi);
  const document = {
    readyState: 'complete', documentElement: { lang: 'uk' },
    querySelector() { return { textContent: '', style: {} }; },
    getElementById(id) { return id === 'chat_container' ? { querySelector: () => null } : nodes[id]; },
    createElement() { return {}; },
    head: { appendChild(node) { nodes[node.id] = node; scripts.push(node.src); queueMicrotask(() => node.onload?.()); } },
    addEventListener() {}, dispatchEvent() { return true; },
  };
  const fakeConsole = { log: (...a) => consoleCalls.push(a), warn: (...a) => consoleCalls.push(a), error: (...a) => consoleCalls.push(a) };
  const context = vm.createContext({ window, document, URLSearchParams, URL, Map, Promise, JSON, Object, Array, Math, String, Number,
    Notification: Object.assign(function () {}, { permission: 'granted' }), Event, KeyboardEvent: Event, CustomEvent: Event,
    Date: { now: () => now }, console: fakeConsole,
    setInterval: (fn, d) => schedule(fn, d, true), clearInterval: id => timers.delete(id),
    setTimeout: (fn, d) => schedule(fn, d, false), clearTimeout: id => timers.delete(id),
  });
  vm.runInContext(source, context, { filename: 'ui/frontend/index.html' });
  const flush = async () => { for (let i = 0; i < 12; i++) await Promise.resolve(); };
  async function advance(ms) {
    const end = now + ms;
    for (;;) {
      const entry = [...timers].filter(([, t]) => t.at <= end).sort((a, b) => a[1].at - b[1].at)[0];
      if (!entry) break;
      const [id, timer] = entry; now = timer.at;
      if (timer.repeat) timer.at += timer.delay; else timers.delete(id);
      timer.fn(); await flush();
    }
    now = end; await flush();
  }
  await flush();
  await advance(100);
  return { window, renders, events, scripts, consoleCalls, sessionStore, advance, reloads: () => reloads, fakeConsole };
}

const tests = [
  ['without pluginUrl the built-in loader is loaded', async () => {
    const h = await setup({ settings: DEFAULTS });
    assert.deepEqual(h.scripts, [DEFAULT_URL]);
    assert.equal(h.renders.length, 1);
    assert.equal(h.reloads(), 0);
  }],
  ['pluginUrl from the config is the loader of the first load', async () => {
    const url = 'https://plugin.example.org/loader.js?v=7';
    const h = await setup({ settings: { ...DEFAULTS, pluginUrl: url, cspSources: ['https://*.example.org'] } });
    assert.deepEqual(h.scripts, [url]);
    assert.equal(h.reloads(), 0);
  }],
  ['a page served with other sources reloads once and loads no plugin', async () => {
    const h = await setup({ settings: { ...DEFAULTS, pluginUrl: 'https://plugin.example.org/l.js' }, cspReloadRequired: true });
    assert.deepEqual(h.scripts, []);
    await h.advance(600);
    assert.equal(h.reloads(), 1);
    assert.ok(h.events.some(e => e.event === 'webviewReady' && e.payload && e.payload.source === 'pluginSourcesReload'));
  }],
  ['reloads are limited to 3 a minute (no loop)', async () => {
    const recent = JSON.stringify([999000, 999500, 999900]);
    const h = await setup({ settings: DEFAULTS, cspReloadRequired: true, session: { 'easybusy:settingsReloads': recent } });
    await h.advance(600);
    assert.equal(h.reloads(), 0);
    assert.deepEqual(h.scripts, [DEFAULT_URL], 'falls back to loading the plugin');
  }],
  ['changing pluginUrl after the loader was loaded schedules one reload', async () => {
    const h = await setup({ settings: DEFAULTS });
    const result = h.window.setWebPluginSettings({ ...DEFAULTS, pluginUrl: 'https://beta.easy-busy.com/loader.js' });
    assert.equal(result.reloadScheduled, true);
    assert.equal(result.changed, true);
    await h.advance(600);
    assert.equal(h.reloads(), 1);
    // Same settings again: nothing changes, no reload.
    const again = h.window.setWebPluginSettings({ ...DEFAULTS, pluginUrl: 'https://beta.easy-busy.com/loader.js' });
    assert.equal(again.reloadScheduled, undefined);
  }],
  ['changing cspSources after load also reloads; other settings do not', async () => {
    const h = await setup({ settings: DEFAULTS });
    assert.equal(h.window.setWebPluginSettings({ ...DEFAULTS, lang: 'en-US' }).reloadScheduled, undefined);
    const result = h.window.setWebPluginSettings({ ...DEFAULTS, lang: 'en-US', cspSources: ['wss://rt.example.org'] });
    assert.equal(result.reloadScheduled, true);
  }],
  ['setMutedState keeps pluginUrl and cspSources (no reload)', async () => {
    const settings = { ...DEFAULTS, pluginUrl: 'https://plugin.example.org/l.js', cspSources: ['https://*.example.org'] };
    const h = await setup({ settings });
    const result = h.window.setMutedState(true);
    assert.equal(result.reloadScheduled, undefined);
    await h.advance(600);
    assert.equal(h.reloads(), 0);
  }],
  ['invalid pluginUrl / cspSources are rejected', async () => {
    const h = await setup({ settings: DEFAULTS });
    for (const bad of [
      { pluginUrl: 'http://plugin.example.org/l.js' }, { pluginUrl: 'https://localhost/l.js' },
      { pluginUrl: 'https://u@plugin.example.org/l.js' }, { pluginUrl: 'https://plugin.example.org:8443/l.js' },
      { pluginUrl: 'javascript:alert(1)' }, { pluginUrl: 1 },
      { cspSources: '*' }, { cspSources: ['*'] }, { cspSources: ["'unsafe-inline'"] }, { cspSources: ['https://*.com'] },
      { cspSources: ['https://example.org/path'] }, { cspSources: ['http://example.org'] }, { cspSources: [1] },
    ]) assert.throws(() => h.window.setWebPluginSettings({ ...DEFAULTS, ...bad }), /pluginUrl|cspSources/, JSON.stringify(bad));
  }],
  ['an empty pluginUrl returns to the built-in loader', async () => {
    const h = await setup({ settings: { ...DEFAULTS, pluginUrl: 'https://plugin.example.org/l.js' } });
    const result = h.window.setWebPluginSettings({ ...DEFAULTS, pluginUrl: '' });
    assert.equal(result.reloadScheduled, true);
  }],
  ['console output is not forwarded to the UI process', async () => {
    const h = await setup({ settings: DEFAULTS });
    const before = h.events.length;
    h.window.console = h.fakeConsole;
    h.fakeConsole.log('WebSocket connected to wss://api.easy-busy.cloud/x?access_token=synthetic-token');
    assert.equal(h.events.length, before);
    assert.ok(!h.events.some(e => e.event === 'console_log'));
  }],
];

(async () => {
  let passed = 0, failed = 0;
  for (const [name, fn] of tests) {
    try { await fn(); passed++; console.log('PASS', name); }
    catch (error) { failed++; console.log('FAIL', name, '\n ', error && error.stack || error); }
  }
  console.log(`${passed} passed; ${failed} failed`);
  process.exit(failed ? 1 : 0);
})();
