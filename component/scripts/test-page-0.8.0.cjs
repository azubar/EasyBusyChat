// Runs the real inline script of ui/frontend/index.html against a fake plugin and checks the
// 0.8.0 page behaviour: the notificationSound setting (the plugin's own localStorage switch,
// separate from muted) and chat metadata in chatOpened / chat_action.
// No network, no remote plugin, no message is ever sent.
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const assert = require('node:assert/strict');
const html = fs.readFileSync(path.join(__dirname, '../ui/frontend/index.html'), 'utf8');
const source = [...html.matchAll(/<script\b[^>]*>([\s\S]*?)<\/script>/g)].map(m => m[1]).join('\n');

const DEFAULTS = { lang: 'uk-UA', muted: false, theme: { colors: {} } };
const SOUND_KEY = 'notifications:soundEnabled';
const PREFS_EVENT = 'notifications:prefs-changed';
const chatWith = (metadata, id = '77') => ({ chat: { id, metadata }, contact: null, provider: 'telegram', accountId: 'account-1' });

async function setup({ settings, storage: initialStorage = {}, throwingStorage = false } = {}) {
  let now = 1000000, nextTimer = 0, hash = '#provider=Telegram&accountid=account-1&chatid=77';
  const timers = new Map(), nodes = {}, events = [], renders = [], log = [], dispatched = [];
  let unmounts = 0;
  const listeners = {};
  const store = new Map(Object.entries(initialStorage));
  const config = { companyId: 'company', accessToken: 'synthetic-token', generation: 4 };
  if (settings) config.webPluginSettings = settings;
  const location = { href: 'https://tauri.localhost/' + hash };
  Object.defineProperty(location, 'hash', { get: () => hash, set(v) { hash = v.startsWith('#') ? v : '#' + v; } });
  const schedule = (fn, delay, repeat) => { const id = ++nextTimer; timers.set(id, { fn, at: now + delay, delay, repeat }); return id; };
  function Notification() {}
  Notification.permission = 'granted';
  class Event { constructor(type, init) { this.type = type; Object.assign(this, init || {}); } }
  class KeyboardEvent extends Event {}
  class CustomEvent extends Event {}
  const localStorage = {
    getItem: key => (store.has(key) ? store.get(key) : null),
    setItem(key, value) {
      if (throwingStorage) throw new Error('QuotaExceededError');
      log.push(['setItem', key, String(value)]);
      store.set(key, String(value));
    },
    removeItem: key => { store.delete(key); },
  };
  const window = {
    location,
    addEventListener(type, fn) { (listeners[type] ||= []).push(fn); },
    removeEventListener(type, fn) { listeners[type] = (listeners[type] || []).filter(f => f !== fn); },
    dispatchEvent(event) { dispatched.push(event.type); log.push(['dispatch', event.type]); (listeners[event.type] || []).forEach(fn => fn(event)); return true; },
    localStorage,
    __TAURI__: { core: { async invoke(command, args) {
      if (command === 'get_config') return config;
      if (command === 'on_webview_message') events.push(JSON.parse(args.payload));
    } } },
    unmountChatsApp() { unmounts++; },
    renderChatsApp(id, props) { log.push(['render']); renders.push(props); },
  };
  window.chatsPluginApi = { apiVersion: 1, views: ['workspace', 'conversation'] };
  window.chatsPluginReady = Promise.resolve(window.chatsPluginApi);
  const document = {
    readyState: 'complete', documentElement: { lang: 'uk' },
    querySelector() { return { textContent: '', style: {} }; },
    getElementById(id) { return id === 'chat_container' ? { querySelector: () => null } : nodes[id]; },
    createElement() { return {}; },
    head: { appendChild(node) { nodes[node.id] = node; queueMicrotask(() => node.onload?.()); } },
    addEventListener() {},
    dispatchEvent() { return true; },
  };
  const context = vm.createContext({ window, document, URLSearchParams, URL, Map, Promise, JSON, Object, Array, Math, String, Number,
    Notification, Event, KeyboardEvent, CustomEvent, Date: { now: () => now },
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
  const h = {
    window, renders, events, log, dispatched, store, flush, advance, listeners, timers,
    unmounts: () => unmounts,
    last: () => renders[renders.length - 1],
    named: name => events.filter(e => e.event === name),
    open: payload => h.last().callbacks.onOpenChat(payload),
    // What the plugin does before playing a sound (isNotificationSoundEnabled in the bundle).
    pluginSoundEnabled: () => { const v = store.has(SOUND_KEY) ? store.get(SOUND_KEY) : null; return v === null ? true : v === 'true'; },
  };
  return h;
}
const plain = value => JSON.parse(JSON.stringify(value));
const soundWrites = h => h.log.filter(e => e[0] === 'setItem' && e[1] === SOUND_KEY).map(e => e[2]);

const cases = [
  // ── 1. notificationSound ──
  ['notificationSound absent: the plugin key is never written and it is never a prop', async () => {
    const h = await setup({ settings: { ...DEFAULTS }, storage: { [SOUND_KEY]: 'false' } });
    assert.equal(h.renders.length, 1);
    assert.deepEqual(soundWrites(h), []);
    assert.equal(h.store.get(SOUND_KEY), 'false', 'the user choice in the plugin is kept');
    h.window.setWebPluginSettings({ ...DEFAULTS, lang: 'en-US' });
    assert.deepEqual(soundWrites(h), []);
    assert.equal(h.dispatched.length, 0);
    for (const props of h.renders) assert.equal('notificationSound' in props, false);
    assert.equal(h.pluginSoundEnabled(), false);
  }],
  ['notificationSound is written before the first render', async () => {
    const h = await setup({ settings: { ...DEFAULTS, notificationSound: false } });
    const writeAt = h.log.findIndex(e => e[0] === 'setItem' && e[1] === SOUND_KEY);
    const renderAt = h.log.findIndex(e => e[0] === 'render');
    assert.ok(writeAt !== -1 && renderAt !== -1 && writeAt < renderAt, JSON.stringify(h.log));
    assert.equal(h.store.get(SOUND_KEY), 'false');
    assert.equal(h.pluginSoundEnabled(), false);
    assert.equal('notificationSound' in h.last(), false);
    assert.equal(h.last().disableBrowserNotifications, false, 'muted is untouched');
  }],
  ['a change after render writes the key and notifies the plugin, without render or remount', async () => {
    const h = await setup({ settings: { ...DEFAULTS, notificationSound: true } });
    let prefsEvents = 0;
    h.window.addEventListener(PREFS_EVENT, () => prefsEvents++);
    const renders = h.renders.length;
    const result = h.window.setWebPluginSettings({ ...DEFAULTS, notificationSound: false });
    assert.equal(result.rendered, true);
    assert.equal(result.changed, true);
    assert.equal(result.remounted, false);
    assert.equal(h.store.get(SOUND_KEY), 'false');
    assert.equal(h.pluginSoundEnabled(), false);
    assert.equal(prefsEvents, 1, 'the plugin settings switch re-reads the key');
    assert.equal(h.renders.length, renders, 'no render needed: the plugin reads the key on each play');
    assert.equal(h.unmounts(), 0);
    h.window.setWebPluginSettings({ ...DEFAULTS, notificationSound: true });
    assert.equal(h.pluginSoundEnabled(), true);
    assert.deepEqual(soundWrites(h), ['true', 'false', 'true']);
  }],
  ['an unrelated update or MuteNotifications does not undo a switch the user flipped in the plugin', async () => {
    const h = await setup({ settings: { ...DEFAULTS, notificationSound: false } });
    h.store.set(SOUND_KEY, 'true'); // the user enabled the sound in the plugin settings
    let result = h.window.setWebPluginSettings({ ...DEFAULTS, lang: 'ru-RU', notificationSound: false });
    assert.equal(h.store.get(SOUND_KEY), 'true');
    assert.equal(result.changed, true, 'lang changed');
    result = h.window.setMutedState(true);
    assert.equal(h.store.get(SOUND_KEY), 'true');
    assert.equal(h.last().disableBrowserNotifications, true);
    result = h.window.setMutedState(false);
    assert.deepEqual(soundWrites(h), ['false']);
    // 1C changes the value: written again.
    h.window.setWebPluginSettings({ ...DEFAULTS, notificationSound: true });
    h.window.setWebPluginSettings({ ...DEFAULTS, notificationSound: false });
    assert.equal(h.store.get(SOUND_KEY), 'false');
  }],
  ['muted and notificationSound are independent', async () => {
    const h = await setup({ settings: { ...DEFAULTS, muted: true, notificationSound: true } });
    assert.equal(h.last().disableBrowserNotifications, true);
    assert.equal(h.store.get(SOUND_KEY), 'true');
    h.window.setWebPluginSettings({ ...DEFAULTS, muted: false, notificationSound: true });
    assert.equal(h.last().disableBrowserNotifications, false);
    assert.deepEqual(soundWrites(h), ['true']);
  }],
  ['invalid notificationSound values are rejected and change nothing', async () => {
    const h = await setup({ settings: { ...DEFAULTS, notificationSound: true } });
    for (const bad of ['true', 'false', 1, 0, null, {}, []]) {
      assert.throws(() => h.window.setWebPluginSettings({ ...DEFAULTS, notificationSound: bad }), /notificationSound/, String(bad));
    }
    assert.equal(h.store.get(SOUND_KEY), 'true');
    assert.deepEqual(soundWrites(h), ['true']);
  }],
  ['a blocked localStorage never breaks the settings call or the render', async () => {
    const h = await setup({ settings: { ...DEFAULTS, notificationSound: false }, throwingStorage: true });
    assert.equal(h.renders.length, 1);
    const result = h.window.setWebPluginSettings({ ...DEFAULTS, lang: 'en-US', notificationSound: true });
    assert.equal(result.rendered, true);
    assert.equal(h.last().lang, 'en-US');
  }],
  // ── 2. metadata in chatOpened / chat_action ──
  ['chatOpened and chat_action carry the string values of chat.metadata', async () => {
    const h = await setup();
    h.window.setChatMenuActions([{ id: 'crm_lead', label: 'Лід', serverState: { s: 1 } }]);
    const actions = await h.open(chatWith({ crmId: 'L-1', note: 'Привіт', n: 5, flag: true, nested: { a: 'b' }, nil: null }));
    const opened = h.named('chatOpened');
    assert.equal(opened.length, 1);
    assert.deepEqual(plain(opened[0].payload.metadata), { crmId: 'L-1', note: 'Привіт' });
    assert.deepEqual(plain([opened[0].payload.provider, opened[0].payload.accountId, opened[0].payload.chatId, opened[0].payload.generation]),
      ['telegram', 'account-1', '77', 4]);
    actions[0].callback({ onComplete() {} });
    await h.flush();
    const sent = h.named('chat_action');
    assert.equal(sent.length, 1);
    assert.deepEqual(plain(sent[0].payload.metadata), { crmId: 'L-1', note: 'Привіт' });
    assert.equal(sent[0].payload.actionId, 'crm_lead');
    assert.deepEqual(plain(sent[0].payload.serverState), { s: 1 });
    // navigateChat to the chat already open repeats chatOpened with the same metadata.
    h.window.location.hash = '#provider=telegram&accountid=account-1&chatid=77';
    await h.window.navigateChat('#provider=telegram&accountid=account-1&chatid=77');
    const repeated = h.named('chatOpened');
    assert.equal(repeated.length, 2);
    assert.deepEqual(plain(repeated[1].payload.metadata), { crmId: 'L-1', note: 'Привіт' });
  }],
  ['no metadata field when the chat has none, null, an empty map, only non-strings or a non-object', async () => {
    const h = await setup();
    h.window.setChatMenuActions(['view_contact']);
    const variants = [undefined, null, {}, { a: 1, b: false }, ['x'], 'text'];
    for (let i = 0; i < variants.length; i++) {
      const payload = chatWith(variants[i], String(100 + i));
      if (variants[i] === undefined) delete payload.chat.metadata;
      const actions = await h.open(payload);
      actions[0].callback({ onComplete() {} });
      await h.flush();
    }
    // A top-level metadata from the plugin payload is never passed through unvalidated.
    const actions = await h.open({ ...chatWith(undefined, '200'), metadata: { injected: 'x' } });
    actions[0].callback({ onComplete() {} });
    await h.flush();
    for (const e of h.named('chatOpened')) assert.equal('metadata' in e.payload, false, JSON.stringify(e.payload));
    for (const e of h.named('chat_action')) assert.equal('metadata' in e.payload, false, JSON.stringify(e.payload));
    assert.equal(h.named('chat_action').length, variants.length + 1);
  }],
  ['metadata at the limits is kept; over any limit the field is dropped, never an error', async () => {
    const h = await setup();
    const keys100 = Object.fromEntries(Array.from({ length: 100 }, (_, i) => ['k' + i, 'v']));
    const keys101 = { ...keys100, k100: 'v' };
    const longKey = { ['k'.repeat(64)]: 'v' };
    const tooLongKey = { ['k'.repeat(65)]: 'v' };
    const longValue = { v: 'я'.repeat(1024) };
    const tooLongValue = { v: 'я'.repeat(1025) };
    const under16k = Object.fromEntries(Array.from({ length: 15 }, (_, i) => ['k' + i, 'x'.repeat(1024)]));
    const over16k = Object.fromEntries(Array.from({ length: 16 }, (_, i) => ['k' + i, 'я'.repeat(1000)]));
    const emptyKey = { '': 'v' };
    const cases = [[keys100, true], [keys101, false], [longKey, true], [tooLongKey, false], [longValue, true],
      [tooLongValue, false], [under16k, true], [over16k, false], [emptyKey, false],
      [{ ...keys100, extra: 5 }, true]]; // non-strings are skipped before counting
    for (let i = 0; i < cases.length; i++) {
      await h.open(chatWith(cases[i][0], String(300 + i)));
      const event = h.named('chatOpened')[i];
      assert.equal('metadata' in event.payload, cases[i][1], 'case ' + i);
      if (cases[i][1]) {
        const expected = Object.fromEntries(Object.entries(cases[i][0]).filter(([, v]) => typeof v === 'string'));
        assert.deepEqual(plain(event.payload.metadata), expected, 'case ' + i);
      }
    }
  }],
  ['dynamic chat_actions_request and 0.7.1 events are unchanged by metadata', async () => {
    const h = await setup({ settings: { ...DEFAULTS, dynamicChatActions: true, unreadChangedDebounceMs: 500 } });
    const pending = h.open(chatWith({ crmId: 'L-1' }));
    await h.flush();
    const request = h.named('chat_actions_request')[0];
    assert.deepEqual(plain(request.payload.chat), { id: '77', metadata: { crmId: 'L-1' } });
    assert.equal('metadata' in request.payload, false);
    await h.advance(3000);
    await pending;
    const second = h.open(chatWith({ crmId: 'L-2' }, '88'));
    await h.advance(3000);
    await second;
    const closed = h.named('chat_closed');
    assert.equal(closed.length, 1);
    assert.deepEqual(Object.keys(closed[0]).sort(), ['accountId', 'chatId', 'event', 'generation', 'provider']);
    const hints = h.named('unread_changed');
    assert.deepEqual(plain(hints.map(e => [e.reason, e.chatId])), [['chat_opened', '77'], ['chat_opened', '88']]);
    for (const hint of hints) assert.equal('metadata' in hint, false);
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
