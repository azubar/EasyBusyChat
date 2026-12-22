// Runs the real inline script of ui/frontend/index.html against a fake plugin and checks the
// 0.8.6 page behaviour: a voice call survives host navigation and settings reloads, microphone
// and calls_changed events, a provider the plugin does not know, reloading a failed loader, the
// notification sound switch and the Chromium 109 polyfills.
// No network, no remote plugin, no microphone, no message is ever sent.
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const assert = require('node:assert/strict');
const html = fs.readFileSync(path.join(__dirname, '../ui/frontend/index.html'), 'utf8');
const source = [...html.matchAll(/<script\b[^>]*>([\s\S]*?)<\/script>/g)].map(m => m[1]).join('\n');

const DEFAULTS = { lang: 'uk-UA', muted: false, theme: { colors: {} } };
const plain = value => JSON.parse(JSON.stringify(value));

async function setup({ settings, storage = {}, failLoads = 0, opens = true } = {}) {
  let now = 1000000, nextTimer = 0, reloads = 0, unmounts = 0, failures = failLoads;
  const timers = new Map(), nodes = {}, events = [], renders = [], scripts = [], keys = [];
  const store = new Map(Object.entries(storage));
  const elements = new Set(); // selector fragments present in the page
  const config = { companyId: 'company', accessToken: 'synthetic-token', generation: 1 };
  if (settings) config.webPluginSettings = settings;
  const location = { href: 'https://tauri.localhost/', hash: '', reload() { reloads++; } };
  const schedule = (fn, delay, repeat) => { const id = ++nextTimer; timers.set(id, { fn, at: now + delay, delay, repeat }); return id; };
  class Event { constructor(type, init) { this.type = type; Object.assign(this, init || {}); } }
  const memory = map => ({ getItem: k => (map.has(k) ? map.get(k) : null), setItem: (k, v) => map.set(k, String(v)), removeItem: k => map.delete(k) });
  const known = new Set(['telegram', '3', 'signal', '13', 'viberpersonal']);
  const window = {
    location, addEventListener() {}, removeEventListener() {}, dispatchEvent() { return true; },
    localStorage: memory(store), sessionStorage: memory(new Map()),
    __TAURI__: { core: { async invoke(command, args) {
      if (command === 'get_config') return plain(config);
      if (command === 'on_webview_message') events.push(JSON.parse(args.payload));
    } } },
    unmountChatsApp() { unmounts++; },
    renderChatsApp(id, props) {
      renders.push(props);
      const provider = String(props.selectedProvider || '').toLowerCase().replace(/^0+/, '');
      if (opens && known.has(provider) && props.selectedChatId) {
        queueMicrotask(() => props.callbacks.onOpenChat({ provider: props.selectedProvider, accountId: props.selectedAccountId, chat: { id: props.selectedChatId } }));
      }
    },
  };
  const microphone = { next: null };
  const navigator = { mediaDevices: { getUserMedia: () => microphone.next } };
  const document = {
    readyState: 'complete', documentElement: { lang: 'uk' },
    querySelector() { return { textContent: '', style: {} }; },
    querySelectorAll: selector => [...elements].filter(e => selector.includes(e)),
    getElementById(id) { return id === 'chat_container' ? { querySelector: s => (s.includes('message-save-edit') && elements.has('message-save-edit')) || s.includes('message-input') ? { dispatchEvent() {} } : null } : nodes[id]; },
    createElement() { return { remove() { delete nodes[this.id]; } }; },
    head: { appendChild(node) {
      nodes[node.id] = node; scripts.push(node.src);
      queueMicrotask(() => {
        if (failures > 0) { failures--; node.onerror?.(); return; }
        window.chatsPluginApi = { apiVersion: 1, views: ['workspace', 'conversation'] };
        window.chatsPluginReady = Promise.resolve(window.chatsPluginApi);
        node.onload?.();
      });
    } },
    addEventListener() {}, dispatchEvent(event) { keys.push(event.key); return true; },
  };
  const context = vm.createContext({ window, document, navigator, URLSearchParams, URL, Map, Promise, JSON, Object, Array, Math, String, Number,
    Event, KeyboardEvent: Event, CustomEvent: Event, Date: { now: () => now }, console: { log() {}, warn() {}, error() {} },
    setInterval: (fn, d) => schedule(fn, d, true), clearInterval: id => timers.delete(id),
    setTimeout: (fn, d) => schedule(fn, d, false), clearTimeout: id => timers.delete(id),
  });
  vm.runInContext(source, context, { filename: 'ui/frontend/index.html' });
  const flush = async () => { for (let i = 0; i < 20; i++) await Promise.resolve(); };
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
  await flush(); await advance(100);
  const startCall = async () => {
    const track = { readyState: 'live' };
    microphone.next = Promise.resolve({ getAudioTracks: () => [track] });
    await navigator.mediaDevices.getUserMedia({ audio: true }); await flush();
    return { end() { track.readyState = 'ended'; } };
  };
  return { window, config, navigator, microphone, renders, events, scripts, store, elements, keys, advance, flush, startCall,
    named: name => events.filter(e => e.event === name), reloads: () => reloads, unmounts: () => unmounts };
}

const chat = (provider, id) => `#provider=${provider}&accountid=acc&chatid=${id}`;
const outcome = promise => promise.then(() => 'ok', error => error.message);

const tests = [
  ['without a call host navigation remounts the plugin as before', async () => {
    const h = await setup();
    await h.window.navigateChat(chat('Telegram', '1'));
    assert.equal(h.unmounts(), 1);
    assert.equal(h.renders.at(-1).selectedProvider, 'Telegram');
  }],
  ['during a call the chat is selected in place and the usual events are posted', async () => {
    const h = await setup();
    await h.window.navigateChat(chat('Telegram', '1')); await h.flush();
    const unmounts = h.unmounts(), ready = h.named('reactReady').length;
    const call = await h.startCall();
    await h.window.navigateChat(chat('Telegram', '2')); await h.flush();
    assert.equal(h.unmounts(), unmounts, 'the call is not cut');
    assert.equal(h.renders.at(-1).selectedChatId, '2');
    assert.equal(h.named('chatOpened').at(-1).payload.chatId, '2');
    assert.equal(h.named('chat_closed').at(-1).chatId, '1');
    assert.equal(h.named('reactReady').length, ready + 1);
    // The user went back to chat 2 by hand while the hash says otherwise: it is reported again.
    const renders = h.renders.length, opened = h.named('chatOpened').length;
    await h.window.navigateChat(chat('telegram', '2')); await h.flush();
    assert.equal(h.renders.length, renders);
    assert.equal(h.named('chatOpened').length, opened + 1);
    call.end();
    await h.window.navigateChat(chat('Telegram', '3'));
    assert.equal(h.unmounts(), unmounts + 1, 'after the call navigation remounts again');
  }],
  ['a ringing call (call window) and a pending microphone prompt count as a call', async () => {
    const h = await setup();
    h.elements.add('call-window-handle');
    await h.window.navigateChat(chat('Telegram', '1'));
    assert.equal(h.unmounts(), 0);
    h.elements.clear();
    h.microphone.next = new Promise(() => {});
    h.navigator.mediaDevices.getUserMedia({ audio: true });
    await h.window.navigateChat(chat('Telegram', '2'));
    assert.equal(h.unmounts(), 0);
  }],
  ['setConfig during a call keeps the user\'s chat; another company remounts', async () => {
    const h = await setup();
    await h.window.navigateChat(chat('Telegram', '1'));
    const unmounts = h.unmounts();
    await h.startCall();
    h.config.accessToken = 'rotated';
    await h.window.onConfigReady();
    assert.equal(h.unmounts(), unmounts);
    assert.equal(h.renders.at(-1).accessToken, 'rotated');
    assert.equal(h.renders.at(-1).selectedChatId, '1');
    h.config.companyId = 'other';
    await h.window.onConfigReady();
    assert.equal(h.unmounts(), unmounts + 1);
  }],
  ['a settings reload waits for the end of the call, but not forever', async () => {
    for (const ends of [true, false]) {
      const h = await setup({ settings: DEFAULTS });
      const call = await h.startCall();
      const result = h.window.setWebPluginSettings({ ...DEFAULTS, cspSources: ['https://cdn.example.test'] });
      assert.equal(result.reloadScheduled, true);
      await h.advance(60000);
      assert.equal(h.reloads(), 0);
      assert.equal(h.named('webviewReady').length, 0, 'the page stays ready for 1C');
      if (ends) { call.end(); await h.advance(2000); } else await h.advance(2 * 60 * 60 * 1000);
      assert.equal(h.reloads(), 1);
    }
  }],
  ['new menu actions during a call or an open dialog send no Escape', async () => {
    for (const element of ['call-window-handle', '[role="dialog"]']) {
      const h = await setup();
      await h.window.navigateChat(chat('Telegram', '1')); await h.flush();
      h.elements.add(element);
      assert.equal(h.window.setChatMenuActions([{ id: 'x', label: 'X' }]).refreshed, false);
      assert.deepEqual(h.keys, []);
      h.elements.clear();
      assert.equal(h.window.setChatMenuActions([{ id: 'y', label: 'Y' }]).refreshed, true);
      assert.deepEqual(h.keys, ['Escape']);
    }
  }],
  ['microphone failures are reported with a reason and still reach the plugin', async () => {
    const h = await setup();
    for (const [name, reason] of [['NotAllowedError', 'denied'], ['NotFoundError', 'not_found'], ['NotReadableError', 'failed']]) {
      h.microphone.next = Promise.reject(Object.assign(new Error('secret detail'), { name }));
      await assert.rejects(h.navigator.mediaDevices.getUserMedia({ audio: true }), { name });
      await h.flush();
      const { payload } = h.named('microphone_unavailable').at(-1);
      assert.deepEqual(Object.keys(payload).sort(), ['generation', 'reason', 'timestamp']);
      assert.equal(payload.reason, reason);
    }
    await h.window.navigateChat(chat('Telegram', '1'));
    assert.equal(h.unmounts(), 1, 'a refused microphone is not a call');
  }],
  ['personal_call: calls_changed plus the notification with its provider, no unread_changed', async () => {
    const h = await setup({ settings: { ...DEFAULTS, unreadChangedDebounceMs: 500 } });
    const { onNotification } = h.renders.at(-1);
    await onNotification({ eventName: 'personal_call', provider: 'Telegram', accountId: 'acc', eventId: 'e' });
    await h.advance(1000);
    const { provider, accountId } = h.named('calls_changed')[0].payload;
    assert.deepEqual([provider, accountId], ['Telegram', 'acc']);
    assert.equal(h.named('notification')[0].provider, 'Telegram');
    assert.equal(h.named('unread_changed').length, 0);
    await onNotification({ eventName: 'message', source: 'Telegram', chat: { id: '1', accountId: 'acc' }, body: { text: 'x' } });
    await h.advance(1000);
    assert.equal(h.named('unread_changed').length, 1);
    assert.equal(h.named('calls_changed').length, 1);
  }],
  ['the account login QR never leaves the page', async () => {
    const h = await setup();
    const message = { eventName: 'authqr', accountId: 'acc', authQrUrl: 'login-secret' };
    await h.renders.at(-1).onNotification(message);
    assert.equal(h.named('notification')[0].raw.eventName, 'authqr');
    assert.ok(!JSON.stringify(h.events).includes('login-secret'));
    assert.equal(message.authQrUrl, 'login-secret', 'the plugin\'s object is untouched');
  }],
  ['a provider unknown to the plugin fails the navigation; Signal and known ones do not wait', async () => {
    const h = await setup();
    for (const provider of ['Signal', '13', 'ViberPersonal']) assert.equal(await outcome(h.window.navigateChat(chat(provider, '1'))), 'ok');
    for (const provider of ['TikTok', '12']) {
      const navigation = outcome(h.window.navigateChat(chat(provider, '1')));
      await h.advance(10100);
      assert.match(await navigation, new RegExp(`не підтримує провайдера ${provider}`));
    }
  }],
  ['a plugin that learns the provider opens the chat at once', async () => {
    const h = await setup();
    const navigation = outcome(h.window.navigateChat(chat('TikTok', '7')));
    await h.flush();
    h.renders.at(-1).callbacks.onOpenChat({ provider: 'TikTok', accountId: 'acc', chat: { id: '7' } });
    await h.advance(200);
    assert.equal(await navigation, 'ok');
  }],
  ['a failed loader is loaded again; 1C hears of the first failure only', async () => {
    const h = await setup({ failLoads: 3 });
    assert.equal(h.scripts.length, 1);
    await h.advance(5000);
    assert.equal(h.scripts.length, 2);
    await h.advance(30000);
    assert.equal(h.scripts.length, 4);
    assert.equal(h.renders.length, 1);
    assert.equal(h.named('plugin_load_error').length, 1);
    assert.equal(h.named('reactReady').length, 1);
    await h.advance(600000);
    assert.equal(h.scripts.length, 4, 'no retry after success');
  }],
  ['notificationSound reaches the plugin\'s own settings and keeps the user\'s other values', async () => {
    const user = { view: 'advanced', pinnedProviders: ['telegram'], notifications: { messageSound: true, callSound: false } };
    const h = await setup({ settings: { ...DEFAULTS, notificationSound: false }, storage: { 'navigation-settings': JSON.stringify(user) } });
    assert.deepEqual(JSON.parse(h.store.get('navigation-settings')),
      { ...user, notifications: { messageSound: false, callSound: false } });
    assert.equal(h.store.get('notifications:soundEnabled'), 'false');
    const broken = await setup({ settings: { ...DEFAULTS, notificationSound: true }, storage: { 'navigation-settings': '{broken' } });
    assert.deepEqual(JSON.parse(broken.store.get('navigation-settings')), { notifications: { messageSound: true } });
    const untouched = await setup({ settings: DEFAULTS });
    assert.equal(untouched.store.has('navigation-settings'), false);
  }],
  ['applyDraft leaves a message being edited alone', async () => {
    const h = await setup();
    await h.window.navigateChat(chat('Telegram', '1')); await h.flush();
    const draft = { provider: 'Telegram', accountId: 'acc', chatId: '1', text: 'x' };
    h.elements.add('message-save-edit');
    assert.equal(await h.window.easybusyHostApi.applyDraft(draft), 'not_open');
  }],
  ['Chromium 109: the page and the plugin\'s worker script get the missing methods', async () => {
    const start = source.indexOf('(function () {\n                function install(scope)') >= 0
      ? source.indexOf('(function () {\n                function install(scope)')
      : source.indexOf('(function () {\r\n                function install(scope)');
    const polyfill = source.slice(start, source.indexOf('})();', start) + 5);
    const run = async old => {
      const blobs = [];
      const context = vm.createContext({ Blob, blobs });
      vm.runInContext(`var window = globalThis; globalThis.URL = class { constructor(u) { if (!u.includes(':')) throw new TypeError('bad'); this.href = u; } };
        URL.createObjectURL = b => { blobs.push(b); return 'blob:x'; };
        ${old ? 'delete Promise.withResolvers; delete ArrayBuffer.prototype.transferToFixedLength;'
          : 'URL.parse = u => u; ArrayBuffer.prototype.transferToFixedLength ??= function () {}; Promise.withResolvers ??= function () {};'}
        var before = URL.createObjectURL; ${polyfill}`, context);
      return { context, blobs, js: code => vm.runInContext(code, context) };
    };
    const old = await run(true);
    assert.equal(old.js(`URL.parse('nope')`), null);
    assert.equal(old.js(`URL.parse('https://a/').href`), 'https://a/');
    assert.equal(old.js(`new Uint8Array(new Uint8Array([1,2,3]).buffer.transferToFixedLength(2)).join()`), '1,2');
    assert.equal(await old.js(`(() => { const r = Promise.withResolvers(); r.resolve(5); return r.promise; })()`), 5);
    old.js(`URL.createObjectURL(new Blob(['self.ok = typeof Promise.withResolvers;'], { type: 'text/javascript' }));
      URL.createObjectURL(new Blob(['image'], { type: 'image/png' }))`);
    const worker = vm.createContext({});
    vm.runInContext('var self = globalThis; globalThis.URL = class {}; delete Promise.withResolvers;' + await old.blobs[0].text(), worker);
    assert.equal(vm.runInContext('self.ok', worker), 'function');
    assert.equal(await old.blobs[1].text(), 'image');
    const current = await run(false);
    assert.equal(current.js('URL.createObjectURL === before'), true, 'a current runtime is left alone');
  }],
];

(async () => {
  let failed = 0;
  for (const [name, test] of tests) {
    try { await test(); console.log(`PASS ${name}`); }
    catch (error) { failed++; console.log(`FAIL ${name}\n${error.stack}`); }
  }
  console.log(`${tests.length - failed} passed; ${failed} failed`);
  if (failed) process.exitCode = 1;
})();
