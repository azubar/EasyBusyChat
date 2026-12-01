// Runs the real inline script of ui/frontend/index.html against a fake plugin and checks the
// 0.8.1 page hardening: the page invokes only on_webview_message and get_config (the removed
// host_command / resolve_contact_chat bridge stays gone), and the command wrapper that
// ui/src/ipc.rs evaluates reports a rejected chat menu list or web plugin settings as
// success:false, which is what keeps the UI process from storing them.
// No network, no remote plugin, no message is ever sent.
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const assert = require('node:assert/strict');
const html = fs.readFileSync(path.join(__dirname, '../ui/frontend/index.html'), 'utf8');
const source = [...html.matchAll(/<script\b[^>]*>([\s\S]*?)<\/script>/g)].map(m => m[1]).join('\n');
const ipc = fs.readFileSync(path.join(__dirname, '../ui/src/ipc.rs'), 'utf8');

// The wrapper and the two settings bodies exactly as ui/src/ipc.rs formats them.
const rustFormat = text => text.replace(/\{\{/g, '{').replace(/\}\}/g, '}');
const wrapper = rustFormat(ipc.match(/r#"(\(async\(\)=>\{\{ const id=\{id\};[\s\S]*?)"#/)[1]);
const menuBody = rustFormat(ipc.match(/format!\("(if \(await window\.setChatMenuActions\(\{actions\}\)[^"]*)"\)/)[1]);
const settingsBody = rustFormat(ipc.match(/format!\("(result = await window\.setWebPluginSettings\(\{settings\}\);)"\)/)[1]);
const commandScript = (id, body) => wrapper.replace('{id}', JSON.stringify(id)).replace('{body}', body);

async function setup() {
  let now = 1000000, nextTimer = 0, hash = '#provider=Telegram&accountid=account-1&chatid=77';
  const timers = new Map(), nodes = {}, events = [], renders = [], invoked = [];
  const config = { companyId: 'company', accessToken: 'synthetic-token', generation: 1,
    webPluginSettings: { lang: 'uk-UA', muted: false, theme: { colors: {} } } };
  const location = { href: 'https://tauri.localhost/' + hash };
  Object.defineProperty(location, 'hash', { get: () => hash, set(v) { hash = v.startsWith('#') ? v : '#' + v; } });
  const schedule = (fn, delay, repeat) => { const id = ++nextTimer; timers.set(id, { fn, at: now + delay, delay, repeat }); return id; };
  class Event { constructor(type, init) { this.type = type; Object.assign(this, init || {}); } }
  function Notification() {}
  Notification.permission = 'granted';
  const window = {
    location,
    addEventListener() {}, removeEventListener() {}, dispatchEvent() { return true; },
    localStorage: { getItem: () => null, setItem() {}, removeItem() {} },
    __TAURI__: { core: { async invoke(command, args) {
      invoked.push(command);
      if (command === 'get_config') return config;
      if (command === 'on_webview_message') { events.push(JSON.parse(args.payload)); return; }
      throw new Error('command not allowed: ' + command);
    } } },
    unmountChatsApp() {},
    renderChatsApp(id, props) { renders.push(props); },
  };
  window.chatsPluginApi = { apiVersion: 1 };
  window.chatsPluginReady = Promise.resolve(window.chatsPluginApi);
  const document = {
    readyState: 'complete', documentElement: { lang: 'uk' },
    querySelector() { return { textContent: '', style: {} }; },
    getElementById(id) { return id === 'chat_container' ? { querySelector: () => null } : nodes[id]; },
    createElement() { return {}; },
    head: { appendChild(node) { nodes[node.id] = node; queueMicrotask(() => node.onload?.()); } },
    addEventListener() {}, dispatchEvent() { return true; },
  };
  const context = vm.createContext({ window, document, URLSearchParams, URL, Map, Promise, JSON, Object, Array, Math, String, Number,
    Notification, Event, KeyboardEvent: Event, CustomEvent: Event, Date: { now: () => now },
    console: { log() {}, warn() {}, error() {} },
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
  const run = async script => { vm.runInContext(script, context); await flush(); };
  return { window, events, renders, invoked, flush, advance, run,
    results: () => events.filter(e => e.event === 'commandResult').map(e => e.payload) };
}

const cases = [
  ['host_command from the page channel is ignored: no API bridge, no commandResult', async () => {
    const h = await setup();
    assert.equal(h.renders.length, 1);
    h.window.easybusychat.__dispatchMessage({ event: 'host_command', action: 'ensureContact', operationId: 'op-forged', payload: {} });
    await h.flush();
    assert.deepEqual(h.results(), []);
    assert.deepEqual([...new Set(h.invoked)].sort(), ['get_config', 'on_webview_message']);
  }],
  ['a normal session invokes only on_webview_message and get_config', async () => {
    const h = await setup();
    await h.renders[0].callbacks.onOpenChat({ chat: { id: '77' }, provider: 'telegram', accountId: 'account-1' });
    await h.run(commandScript('op-s', settingsBody.replace('{settings}', JSON.stringify({ lang: 'en-US', muted: true, theme: { colors: {} } }))));
    await h.run(commandScript('op-m', menuBody.replace('{actions}', JSON.stringify(['view_contact']))));
    await h.window.onConfigReady();
    await h.advance(100);
    assert.deepEqual([...new Set(h.invoked)].sort(), ['get_config', 'on_webview_message']);
  }],
  ['accepted chat menu actions and settings report success (the UI process then stores them)', async () => {
    const h = await setup();
    await h.run(commandScript('op-m', menuBody.replace('{actions}', JSON.stringify([{ id: 'custom', label: 'Custom' }]))));
    await h.run(commandScript('op-s', settingsBody.replace('{settings}', JSON.stringify({ lang: 'en-US', muted: false, theme: { colors: {} } }))));
    const results = h.results();
    assert.deepEqual(results.map(r => [r.operationId, r.success, r.code]), [['op-m', true, 'command_applied'], ['op-s', true, 'command_applied']]);
    assert.equal(results[1].result.lang, 'en-US');
  }],
  ['rejected chat menu actions and settings report success:false and keep the live values', async () => {
    const h = await setup();
    await h.run(commandScript('op-m', menuBody.replace('{actions}', JSON.stringify([{ id: 'bad id!', label: 'x' }]))));
    await h.run(commandScript('op-s', settingsBody.replace('{settings}', JSON.stringify({ lang: 'xx-XX', muted: false }))));
    const results = h.results();
    assert.deepEqual(results.map(r => [r.operationId, r.success, r.code]), [['op-m', false, 'command_failed'], ['op-s', false, 'command_failed']]);
    // The page still renders with its previous language.
    h.window.setWebPluginSettings({ lang: 'uk-UA', muted: false, theme: { colors: {} } });
    assert.equal(h.renders[h.renders.length - 1].lang, 'uk-UA');
  }],
  ['settings sent while the page is still loading fail on the page (so the UI process stores them at dispatch)', async () => {
    // The DLL sends them right after connect; before the inline script runs the setters are
    // missing, so ui/src/ipc.rs must not wait for this result (schedule_config_update).
    assert.match(ipc, /fn schedule_config_update\(/);
    const posted = [];
    const window = { easybusychat: { postMessage: message => posted.push(message) } };
    const context = vm.createContext({ window, String, Error });
    vm.runInContext(commandScript('op-early', settingsBody.replace('{settings}', JSON.stringify({ lang: 'en-US' }))), context);
    await new Promise(resolve => setImmediate(resolve));
    assert.deepEqual(posted.map(m => [m.payload.operationId, m.payload.success, m.payload.code]), [['op-early', false, 'command_failed']]);
  }],
];

(async () => {
  let failures = 0;
  for (const [name, test] of cases) {
    try { await test(); console.log('PASS ' + name); }
    catch (error) { failures++; console.log('FAIL ' + name + ': ' + error.message); }
  }
  console.log(`${cases.length - failures} passed; ${failures} failed`);
  process.exitCode = failures ? 1 : 0;
})();
