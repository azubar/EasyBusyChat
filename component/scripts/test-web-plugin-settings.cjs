// Runs the real inline script of ui/frontend/index.html against a fake plugin and checks how
// web plugin settings (SetWebPluginSettings / MuteNotifications) reach renderChatsApp.
// No network, no remote plugin: the fake records every render and unmount.
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const assert = require('node:assert/strict');
const html = fs.readFileSync(path.join(__dirname, '../ui/frontend/index.html'), 'utf8');
const source = [...html.matchAll(/<script\b[^>]*>([\s\S]*?)<\/script>/g)].map(m => m[1]).join('\n');

const FULL = {
  lang: 'kk-KZ',
  muted: true,
  theme: {
    colors: { primary: '#2563EB', background: '#FFFFFF' },
    logoUrl: 'https://example.com/logo.png',
    websiteUrl: 'https://example.com',
    fontFamily: 'Arial',
  },
};
const DEFAULTS = { lang: 'uk-UA', muted: false, theme: { colors: {} } };

async function setup({ settings, pluginLoaded = true } = {}) {
  let now = 0, nextTimer = 0, hash = '#provider=Telegram&accountid=account-1&chatid=77';
  const timers = new Map(), nodes = {}, events = [], renders = [], notifications = [];
  let unmounts = 0;
  const config = { companyId: 'company', accessToken: 'synthetic-token', generation: 1 };
  if (settings) config.webPluginSettings = settings;
  const location = { href: 'https://tauri.localhost/' + hash };
  Object.defineProperty(location, 'hash', { get: () => hash, set(v) { hash = v.startsWith('#') ? v : '#' + v; } });
  const schedule = (fn, delay, repeat) => { const id = ++nextTimer; timers.set(id, { fn, at: now + delay, delay, repeat }); return id; };
  function Notification(title) { notifications.push(title); }
  Notification.permission = 'granted';
  const window = {
    location, addEventListener() {}, localStorage: { setItem() {} },
    __TAURI__: { core: { async invoke(command, args) {
      if (command === 'get_config') return config;
      if (command === 'on_webview_message') events.push(JSON.parse(args.payload));
    } } },
    unmountChatsApp() { unmounts++; },
  };
  const installPlugin = () => { window.renderChatsApp = (id, props) => renders.push(props); };
  if (pluginLoaded) installPlugin();
  const document = {
    readyState: 'complete', documentElement: { lang: 'uk' },
    querySelector() { return { textContent: '', style: {} }; },
    getElementById(id) { return nodes[id]; },
    createElement() { return {}; },
    head: { appendChild(node) { nodes[node.id] = node; queueMicrotask(() => node.onload?.()); } },
    addEventListener() {},
  };
  const context = vm.createContext({ window, document, URLSearchParams, Map, Promise, JSON, Object, Array, Notification,
    console: { log() {}, warn() {}, error() {} },
    setInterval: (fn, d) => schedule(fn, d, true), clearInterval: id => timers.delete(id),
    setTimeout: (fn, d) => schedule(fn, d, false), clearTimeout: id => timers.delete(id),
  });
  vm.runInContext(source, context, { filename: 'ui/frontend/index.html' });
  const flush = async () => { for (let i = 0; i < 8; i++) await Promise.resolve(); };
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
  return { window, document, renders, events, notifications, unmounts: () => unmounts, advance, installPlugin,
    // The DLL always sends the complete merged state.
    apply: patch => window.setWebPluginSettings(patch) };
}
const last = h => h.renders[h.renders.length - 1];
const selection = props => [props.selectedProvider, props.selectedAccountId, props.selectedChatId];

const cases = [
  ['settings from Init are applied before the first render (before Open)', async () => {
    const h = await setup({ settings: FULL });
    assert.equal(h.renders.length, 1);
    const props = h.renders[0];
    assert.equal(props.lang, 'ru-RU', 'the plugin has no kk-KZ translation');
    assert.equal(props.disableBrowserNotifications, true);
    assert.deepEqual(JSON.parse(JSON.stringify(props.theme)), FULL.theme);
    assert.equal(h.document.documentElement.lang, 'kk-KZ');
  }],
  ['no stored settings keep the previous defaults and pass no theme', async () => {
    const h = await setup();
    assert.equal(h.renders[0].lang, 'uk-UA');
    assert.equal(h.renders[0].disableBrowserNotifications, false);
    assert.equal(h.renders[0].theme, undefined);
  }],
  ['settings that arrive before the plugin loads wait for the first render', async () => {
    const h = await setup({ pluginLoaded: false });
    assert.equal(h.renders.length, 0);
    const result = h.apply({ ...DEFAULTS, lang: 'en-US' });
    assert.equal(result.rendered, false);
    h.installPlugin();
    await h.advance(200);
    assert.equal(h.renders.length, 1);
    assert.equal(h.renders[0].lang, 'en-US');
  }],
  ['muted after Open updates props in place: no unmount, same chat, shell popups suppressed', async () => {
    const h = await setup();
    await h.renders[0].callbacks.onOpenChat({ provider: 'Telegram', accountId: 'account-1', chatId: '77' });
    const themeBefore = h.renders[0].theme;
    const result = h.apply({ ...DEFAULTS, muted: true });
    assert.deepEqual({ ...result }, { rendered: true, changed: true, remounted: false, lang: 'uk-UA', effectiveLang: 'uk-UA', pluginApiVersion: null });
    assert.equal(h.unmounts(), 0);
    assert.equal(h.renders.length, 2);
    assert.equal(last(h).disableBrowserNotifications, true);
    assert.deepEqual(selection(last(h)), selection(h.renders[0]));
    assert.equal(last(h).theme, themeBefore);
    await h.renders[0].callbacks.onNotification({ chat: { id: 77 }, body: { text: 'hi' } });
    assert.equal(h.notifications.length, 0, 'HTML shell popup must respect muted');
    assert.ok(h.events.some(e => e.event === 'notification'), 'BAS still receives the notification event');
  }],
  ['legacy MuteNotifications command uses the same state and does not remount', async () => {
    const h = await setup({ settings: { ...FULL, muted: false } });
    h.window.setMutedState(true);
    assert.equal(h.unmounts(), 0);
    assert.equal(last(h).disableBrowserNotifications, true);
    assert.equal(last(h).lang, 'ru-RU', 'mute keeps the stored language (kk-KZ shown as ru-RU)');
    h.window.showHtmlNotification('t', 'b');
    assert.equal(h.notifications.length, 0);
    h.window.setMutedState(false);
    h.window.showHtmlNotification('t', 'b');
    assert.equal(h.notifications.length, 1);
  }],
  ['language and theme after Open keep the selected chat without remount', async () => {
    const h = await setup();
    for (const lang of ['uk-UA', 'pl-PL', 'en-US', 'ru-RU', 'kk-KZ', 'es-ES']) {
      h.apply({ ...DEFAULTS, lang });
    }
    h.apply({ ...DEFAULTS, lang: 'es-ES', theme: { colors: { primary: '#000000' }, fontFamily: 'Arial' } });
    assert.equal(h.unmounts(), 0);
    assert.equal(last(h).lang, 'es-ES');
    assert.equal(last(h).theme.colors.primary, '#000000');
    for (const props of h.renders) assert.deepEqual(selection(props), ['Telegram', 'account-1', '77']);
  }],
  ['an unchanged state is acknowledged without rendering again', async () => {
    const h = await setup({ settings: FULL });
    const result = h.apply(FULL);
    assert.equal(result.changed, false);
    assert.equal(h.renders.length, 1);
  }],
  ['malformed state is rejected and leaves the page settings unchanged', async () => {
    const h = await setup({ settings: FULL });
    for (const bad of [null, [], { ...FULL, lang: 'de-DE' }, { ...FULL, muted: 'yes' }, { ...FULL, theme: { colors: { primary: 1 } } }]) {
      assert.throws(() => h.apply(bad));
    }
    assert.equal(h.renders.length, 1);
    h.apply({ ...FULL, muted: false });
    assert.equal(last(h).lang, 'ru-RU');
    assert.equal(h.document.documentElement.lang, 'kk-KZ');
  }],
  ['a reopened window (new UI process) renders with the stored settings', async () => {
    const h = await setup({ settings: { ...FULL, lang: 'ru-RU' } });
    assert.equal(h.renders[0].lang, 'ru-RU');
    assert.equal(h.renders[0].disableBrowserNotifications, true);
  }],
  ['chat menu update after render keeps the current settings without remount', async () => {
    const h = await setup({ settings: FULL });
    const result = h.window.setChatMenuActions([{ id: 'view_contact' }]);
    await h.advance(200);
    assert.deepEqual({ ...result }, { rendered: true, changed: true, remounted: false, refreshed: false });
    assert.equal(h.unmounts(), 0);
    assert.equal(h.renders.length, 2);
    assert.notEqual(last(h).callbacks, h.renders[0].callbacks, 'new callbacks identity lets the plugin re-query actions');
    assert.deepEqual(selection(last(h)), selection(h.renders[0]));
    assert.equal(last(h).lang, 'ru-RU');
    assert.equal(last(h).disableBrowserNotifications, true);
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
